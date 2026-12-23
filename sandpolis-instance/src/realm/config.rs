use anyhow::{Context, Result, bail};
use pem::{Pem, encode};
use roniker::Secret;
use serde::{Deserialize, Serialize, Serializer};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Realms have unique names and are shared across the entire cluster. Realm
/// names cannot be changed after they are created.
///
/// A newtype rather than a string as far as serde is concerned, but realm
/// configs unwrap newtypes (see [`ron_options`]), so one spells it `"default"`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RealmName(pub(super) String);

/// Locates a server instance over the network. These have a format like:
///
/// ```text
/// https://example.com:8768/default
/// ```
///
/// With default information omitted, the URL can be as simple as:
///
/// ```text
/// https://example.com
/// ```
///
/// That's its string form; serde writes it as a struct, which is how a realm
/// config spells it (`(host: "example.com", port: 8768, realm: "default")`).
#[derive(Serialize, Deserialize, PartialEq, Clone, Debug)]
pub struct ServerUrl {
    pub host: String,
    pub port: u16,
    pub realm: RealmName,
}

/// PEM tag for an X.509 certificate.
pub const CERTIFICATE_TAG: &str = "CERTIFICATE";

/// PEM tag for a PKCS#8 private key.
pub const PRIVATE_KEY_TAG: &str = "PRIVATE KEY";

/// A certificate as it appears in a realm config.
///
/// Both forms hold PEM: either written out in the file itself, or in a separate
/// file next to it. Inline is what the server writes back when it generates a
/// realm CA; a path is convenient when the material is managed elsewhere (a
/// secret manager, an ACME client, etc).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum CertSource {
    Inline(String),
    Path(PathBuf),
}

impl CertSource {
    /// Wrap DER bytes as inline PEM with `tag`.
    pub fn inline_der(der: &[u8], tag: &str) -> Self {
        Self::Inline(encode(&Pem::new(tag, der.to_vec())))
    }

    /// Decode this source into DER bytes, requiring the PEM block to carry
    /// `tag`.
    ///
    /// A relative [`Path`](Self::Path) resolves against `base_dir`, which is the
    /// directory holding the file this source was read from.
    pub fn load_der(&self, base_dir: Option<&Path>, tag: &str) -> Result<Vec<u8>> {
        match self {
            Self::Inline(contents) => decode_pem(contents, tag),
            Self::Path(path) => decode_pem(&read_pem(path, base_dir)?, tag),
        }
    }
}

/// A private key as it appears in a realm config: a [`CertSource`] whose
/// inline form is a secret, so the file can hold it encrypted.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// The PEM, written `Inline(Plaintext(".."))` or `Inline(Encrypted(".."))`.
    Inline(#[serde(serialize_with = "serialize_secret")] Secret),
    Path(PathBuf),
}

impl KeySource {
    /// Decode this source into DER bytes, as [`CertSource::load_der`] does.
    pub fn load_der(&self, base_dir: Option<&Path>) -> Result<Vec<u8>> {
        match self {
            Self::Inline(contents) => decode_pem(contents.expose(), PRIVATE_KEY_TAG),
            Self::Path(path) => decode_pem(&read_pem(path, base_dir)?, PRIVATE_KEY_TAG),
        }
    }
}

fn read_pem(path: &Path, base_dir: Option<&Path>) -> Result<String> {
    let path = match base_dir {
        Some(base) if path.is_relative() => base.join(path),
        _ => path.to_path_buf(),
    };
    std::fs::read_to_string(&path).with_context(|| format!("Reading {}", path.display()))
}

/// The DER inside a PEM block, which has to carry `tag`.
fn decode_pem(contents: &str, tag: &str) -> Result<Vec<u8>> {
    let parsed = pem::parse(contents.as_bytes()).context("Parsing PEM")?;
    if parsed.tag() != tag {
        bail!("Expected a {tag} PEM block but found {}", parsed.tag());
    }
    Ok(parsed.into_contents())
}

/// Serialize a secret as the `Plaintext("..")` it is read from.
///
/// A [`Secret`] serializes as a placeholder on its own, which would destroy
/// the value when the server writes a realm config back. Every secret in a
/// realm config is serialized with this instead, and the document is encrypted
/// as a whole before it reaches the disk.
pub fn serialize_secret<S: Serializer>(secret: &Secret, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_newtype_variant("Secret", 0, "Plaintext", secret.expose())
}

/// [`serialize_secret`], for a secret that may be absent.
pub fn serialize_secret_option<S: Serializer>(
    secret: &Option<Secret>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Plain<'a>(#[serde(serialize_with = "serialize_secret")] &'a Secret);

    secret.as_ref().map(Plain).serialize(serializer)
}

/// Names a capability a user can be granted, written as `"layer:action"`.
///
/// Permissions are granted layer-by-layer: `"shell:session"` allows opening
/// shell sessions, `"shell:*"` allows everything the shell layer offers, and
/// the bare wildcard `"*"` grants everything (there is no separate admin flag).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Permission {
    layer: String,
    action: String,
}

impl Permission {
    /// Whether this grant covers the given required permission.
    pub fn grants(&self, required: &Permission) -> bool {
        if self.layer == "*" {
            return true;
        }
        self.layer == required.layer && (self.action == "*" || self.action == required.action)
    }

    pub fn layer(&self) -> &str {
        &self.layer
    }

    pub fn action(&self) -> &str {
        &self.action
    }
}

impl FromStr for Permission {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        if s == "*" {
            return Ok(Self {
                layer: "*".to_string(),
                action: "*".to_string(),
            });
        }

        let Some((layer, action)) = s.split_once(':') else {
            bail!("invalid permission {s:?}: expected \"layer:action\" or \"*\"");
        };

        if layer.is_empty() || !layer.chars().all(|c| c.is_ascii_lowercase()) {
            bail!("invalid permission layer in {s:?}");
        }
        if action.is_empty()
            || !(action == "*"
                || action
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_'))
        {
            bail!("invalid permission action in {s:?}");
        }

        Ok(Self {
            layer: layer.to_string(),
            action: action.to_string(),
        })
    }
}

impl TryFrom<String> for Permission {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self> {
        value.parse()
    }
}

impl From<Permission> for String {
    fn from(value: Permission) -> Self {
        value.to_string()
    }
}

impl Display for Permission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.layer == "*" {
            f.write_str("*")
        } else {
            write!(f, "{}:{}", self.layer, self.action)
        }
    }
}

#[cfg(test)]
mod test_permission {
    use super::*;

    #[test]
    fn test_parse() {
        assert!("shell:session".parse::<Permission>().is_ok());
        assert!("shell:*".parse::<Permission>().is_ok());
        assert!("*".parse::<Permission>().is_ok());
        assert!("agent:power_off".parse::<Permission>().is_ok());

        assert!("".parse::<Permission>().is_err());
        assert!("shell".parse::<Permission>().is_err());
        assert!("shell:".parse::<Permission>().is_err());
        assert!(":session".parse::<Permission>().is_err());
        assert!("Shell:session".parse::<Permission>().is_err());
        assert!("shell:Session".parse::<Permission>().is_err());
        assert!("shell:session:extra".parse::<Permission>().is_err());
        assert!("*:session".parse::<Permission>().is_err());
    }

    #[test]
    fn test_grants() {
        let session: Permission = "shell:session".parse().unwrap();
        let execute: Permission = "shell:execute".parse().unwrap();

        assert!(session.grants(&session));
        assert!(!session.grants(&execute));

        let layer: Permission = "shell:*".parse().unwrap();
        assert!(layer.grants(&session));
        assert!(layer.grants(&execute));
        assert!(!layer.grants(&"desktop:session".parse().unwrap()));

        let all: Permission = "*".parse().unwrap();
        assert!(all.grants(&session));
        assert!(all.grants(&"desktop:session".parse().unwrap()));
    }

    #[test]
    fn test_round_trip() {
        for s in ["shell:session", "shell:*", "*"] {
            assert_eq!(s.parse::<Permission>().unwrap().to_string(), s);
        }
    }
}

/// A realm's root certificate authority, as declared in a realm config.
///
/// The global stratum server needs the key to issue certificates; a CA without
/// one can only verify.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CaConfig {
    pub cert: CertSource,
    pub key: Option<KeySource>,
}

impl CaConfig {
    /// Decode the CA certificate and (if present) its private key into DER.
    pub fn load_der(&self, base_dir: Option<&Path>) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
        let cert = self.load_cert_der(base_dir)?;
        let key = match &self.key {
            Some(key) => Some(key.load_der(base_dir)?),
            None => None,
        };
        Ok((cert, key))
    }

    /// Decode just the CA certificate into DER.
    fn load_cert_der(&self, base_dir: Option<&Path>) -> Result<Vec<u8>> {
        self.cert.load_der(base_dir, CERTIFICATE_TAG)
    }
}

/// Everything a server needs to bring one realm up: what it's called, the trust
/// root it serves under, and the address the certificates it mints will name.
///
/// A realm only ever comes from a realm config (or the implicit default of a
/// zero-flag run), so this is the complete set of realms for a process.
#[derive(Debug, Clone, Default)]
pub struct RealmBootstrap {
    pub name: RealmName,

    /// The realm CA as `(certificate, key)` DER. Absent when the file declared
    /// no CA, in which case the server reuses the copy in the realm database or
    /// mints a fresh one and writes it back to the file.
    pub ca: Option<(Vec<u8>, Vec<u8>)>,

    /// Address clients and agents will use to reach this realm. Certificates
    /// minted for the realm carry it in their common name, so it must be how the
    /// server is actually reachable.
    pub address: Option<ServerUrl>,
}

/// RON options for reading and writing the realm config.
///
/// These are roniker's, which is what `sandpolis lsp` checks a realm config
/// against, so the file the server reads, the file it writes back, and the one
/// the editor validates all agree: optional fields without an explicit `Some`,
/// newtypes without their parentheses (`realm: "default"`), and a variant's
/// struct without a second pair of them.
pub fn ron_options() -> ron::Options {
    roniker::ron_options()
}

/// Filename suffix of a realm cert, which is also how a directory full of them
/// is recognized.
pub const REALM_CERT_SUFFIX: &str = ".realm.pem";

/// Render an endpoint certificate as a realm cert.
///
/// Three PEM blocks: the endpoint certificate, the realm CA that signed it, and
/// the endpoint's private key. Leaf first, as a TLS chain is conventionally
/// written.
pub fn to_pem(cert: &super::RealmCert) -> String {
    let mut out = encode(&Pem::new(CERTIFICATE_TAG, cert.cert.clone()));
    out.push_str(&encode(&Pem::new(CERTIFICATE_TAG, cert.ca.clone())));
    if let Some(key) = cert.key.as_ref() {
        out.push_str(&encode(&Pem::new(PRIVATE_KEY_TAG, key.clone())));
    }
    out
}

/// Decode a realm cert into the endpoint certificate it holds.
///
/// The realm it authenticates against comes from the certificate's common name,
/// so the file never has to name it separately. `source` only names the file in
/// error messages.
pub fn from_pem(contents: &str, source: &Path) -> Result<super::RealmCert> {
    use validator::Validate;

    let blocks =
        pem::parse_many(contents).with_context(|| format!("Parsing {}", source.display()))?;

    let mut certs = Vec::new();
    let mut keys = Vec::new();
    for block in blocks {
        match block.tag() {
            CERTIFICATE_TAG => certs.push(block.into_contents()),
            PRIVATE_KEY_TAG => keys.push(block.into_contents()),
            tag => bail!("{} holds an unexpected {tag} block", source.display()),
        }
    }

    if certs.len() != 2 {
        bail!(
            "{} holds {} certificates; a realm cert holds exactly two, the \
             endpoint's and the realm CA's",
            source.display(),
            certs.len()
        );
    }
    if keys.len() > 1 {
        bail!("{} holds more than one private key", source.display());
    }

    // Written leaf first, but the two are told apart by which one signed
    // itself, so a hand-assembled file in either order still loads.
    let ca_first = is_self_signed(&certs[0])?;
    if ca_first == is_self_signed(&certs[1])? {
        bail!(
            "{} holds two {} certificates; a realm cert pairs one endpoint \
             certificate with the realm CA that signed it",
            source.display(),
            if ca_first { "self-signed" } else { "signed" }
        );
    }
    let (ca, cert) = if ca_first {
        (certs[0].clone(), certs[1].clone())
    } else {
        (certs[1].clone(), certs[0].clone())
    };

    let mut endpoint = super::RealmCert {
        cert_type: super::RealmCertType::Endpoint,
        ca,
        cert,
        key: keys.pop(),
        ..Default::default()
    };
    endpoint
        .validate()
        .with_context(|| format!("{} is not an endpoint realm certificate", source.display()))?;
    endpoint.name = endpoint.url()?.realm;

    Ok(endpoint)
}

/// Whether a certificate issued itself, which is what makes it the CA of the
/// pair.
fn is_self_signed(der: &[u8]) -> Result<bool> {
    use x509_parser::prelude::FromDer;

    let (_, cert) =
        x509_parser::prelude::X509Certificate::from_der(der).context("Parsing certificate")?;
    Ok(cert.issuer() == cert.subject())
}
