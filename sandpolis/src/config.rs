use crate::secrets::{Unsealed, passphrase};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use roniker::Secret;
use sandpolis_instance::realm::RealmName;
use sandpolis_instance::realm::config::{
    CaConfig, CertSource, KeySource, RealmBootstrap, ron_options,
};
use sandpolis_instance::realm::url::ServerUrl;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use tracing::{debug, warn};

/// The filename suffix of a realm config, whose stem is the realm's name.
pub const REALM_CONFIG_SUFFIX: &str = ".realm.ron";

/// The realm a config file's name declares it to be for.
///
/// This doubles as the test for whether a file in the data directory is a realm
/// config at all, so the suffix is checked in exactly one place.
pub(crate) fn realm_name(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(REALM_CONFIG_SUFFIX))
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} is not named `<realm>{REALM_CONFIG_SUFFIX}`",
                path.display()
            )
        })
}

/// The realm the config file at `path` declares, which its name has to be a
/// valid realm name to do.
pub(crate) fn realm_of(path: &Path) -> Result<RealmName> {
    realm_name(path)?.parse::<RealmName>().with_context(|| {
        format!(
            "{} is not a valid realm name (lowercase letters and digits, 4-32 characters)",
            path.display()
        )
    })
}

/// What the server last read from or wrote to a realm config, or the fact that
/// the file changed underneath it and must never be written again.
///
/// This is how manual edits are told apart from the server's own write-backs:
/// every read and write records the exact bytes involved, so any other bytes on
/// disk mean someone edited the file. Contents are compared raw rather than
/// re-serialized, since reading and writing don't share RON extension flags.
enum ConfigDisposition {
    /// The exact bytes last read from or written to the file at `path`.
    Synced {
        contents: String,
        // The path only matters to the server's config watcher.
        #[cfg_attr(not(feature = "server"), allow(dead_code))]
        path: PathBuf,
    },
    /// The file was edited outside the server; leave it alone until restart.
    ReadOnly,
}

static CONFIG_REGISTRY: LazyLock<Mutex<HashMap<RealmName, ConfigDisposition>>> =
    LazyLock::new(Default::default);

/// Remember the contents the server itself just read or wrote, so a later
/// change on disk is recognizable as a manual edit.
fn record_synced(name: &RealmName, path: &Path, contents: &str) {
    let mut registry = CONFIG_REGISTRY.lock().unwrap();
    if !matches!(registry.get(name), Some(ConfigDisposition::ReadOnly)) {
        registry.insert(
            name.clone(),
            ConfigDisposition::Synced {
                contents: contents.to_string(),
                path: path.to_path_buf(),
            },
        );
    }
}

/// Stop ever writing this realm's config again. Returns whether this call made
/// the transition, so callers can warn exactly once.
pub(crate) fn mark_read_only(name: &RealmName) -> bool {
    !matches!(
        CONFIG_REGISTRY
            .lock()
            .unwrap()
            .insert(name.clone(), ConfigDisposition::ReadOnly),
        Some(ConfigDisposition::ReadOnly)
    )
}

pub(crate) fn is_read_only(name: &RealmName) -> bool {
    matches!(
        CONFIG_REGISTRY.lock().unwrap().get(name),
        Some(ConfigDisposition::ReadOnly)
    )
}

/// The bytes the server last synced for this realm: `None` if the realm was
/// never loaded, `Some(None)` if it's read-only, `Some(Some(_))` otherwise.
pub(crate) fn synced_contents(name: &RealmName) -> Option<Option<String>> {
    CONFIG_REGISTRY
        .lock()
        .unwrap()
        .get(name)
        .map(|disposition| match disposition {
            ConfigDisposition::Synced { contents, .. } => Some(contents.clone()),
            ConfigDisposition::ReadOnly => None,
        })
}

/// Every synced realm whose config file lives in `dir`, so the watcher can
/// notice deletions without claiming realms loaded from elsewhere.
#[cfg(feature = "server")]
pub(crate) fn synced_realms_in(dir: &Path) -> Vec<RealmName> {
    CONFIG_REGISTRY
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(name, disposition)| match disposition {
            ConfigDisposition::Synced { path, .. } if path.parent() == Some(dir) => {
                Some(name.clone())
            }
            _ => None,
        })
        .collect()
}

fn manual_edit_error(name: &RealmName) -> anyhow::Error {
    anyhow::anyhow!(
        "Realm config {name} was edited on disk while the server was running; \
         refusing to overwrite it — restart the server to apply the manual changes"
    )
}

/// Refuse to write when the on-disk contents no longer match what the server
/// last synced, which means someone edited the file manually. Must be called
/// with the file's advisory lock held, so the comparison can't race a write.
fn ensure_still_synced(name: &RealmName, on_disk: &str) -> Result<()> {
    match synced_contents(name) {
        // Never loaded, so there's nothing to compare against.
        None => Ok(()),
        Some(Some(expected)) if on_disk == expected => Ok(()),
        _ => {
            mark_read_only(name);
            Err(manual_edit_error(name))
        }
    }
}

/// The [`RealmConfig`] sections of the subsystems this build was made without.
const OMITTED_SECTIONS: &[&str] = &[
    #[cfg(not(feature = "account"))]
    "account",
    #[cfg(not(feature = "inventory"))]
    "inventory",
    #[cfg(not(feature = "probe"))]
    "probe",
    #[cfg(not(feature = "tunnel"))]
    "tunnel",
];

/// A realm as declared in a realm config, which the global stratum server reads
/// at startup.
///
/// The file *is* the realm: its name comes from the filename, and realms are
/// never created any other way. Everything here is scoped to the one realm —
/// instance-wide settings (where to listen, where the database lives) are CLI
/// flags, because they describe this process rather than the estate.
#[cfg_attr(feature = "client", derive(bevy::prelude::Resource))]
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(default)]
pub struct RealmConfig {
    /// Path this was loaded from, so write-back knows where to go.
    #[serde(skip)]
    path: Option<PathBuf>,

    /// Decrypts the secrets in the file, and encrypts them on write-back.
    #[serde(skip)]
    passphrase: Option<Secret>,

    /// The realm's name, taken from the filename rather than the contents so a
    /// file can't claim to be a realm it isn't.
    #[serde(skip)]
    pub name: RealmName,

    /// Address clients and agents use to reach this realm, as `host` or
    /// `host:port`. Certificates minted for the realm name it in their common
    /// name, so it must be how the server is actually reachable from outside.
    ///
    /// Absent means loopback, which is enough for instances started on the same
    /// host but not for anything else.
    pub address: Option<String>,

    /// The realm's root certificate authority.
    ///
    /// Absent — as in a blank file — means "generate one for me": the server
    /// mints a CA on first start and writes it back here inline, after which
    /// this file is the durable copy.
    pub ca: Option<CaConfig>,

    #[cfg(feature = "account")]
    pub account: sandpolis_account::config::AccountManagerConfig,

    #[cfg(feature = "inventory")]
    pub inventory: sandpolis_inventory::config::InventoryManagerConfig,

    #[cfg(feature = "probe")]
    pub probe: sandpolis_probe::config::ProbeManagerConfig,

    pub server: sandpolis_server::config::ServerManagerConfig,

    #[cfg(feature = "tunnel")]
    pub tunnel: sandpolis_tunnel::config::TunnelManagerConfig,

    /// User accounts that clients (not agents) login to, and what each is
    /// allowed to do. Editing this section is the only way accounts are ever
    /// created, changed, or removed.
    pub user: sandpolis_server::user::config::UsersConfig,
}

impl RealmConfig {
    /// Load a realm config.
    ///
    /// A blank file (empty or whitespace) is the "generate everything for me"
    /// case and yields defaults. Malformed RON is an error rather than a blank
    /// file, so a typo never causes the CA to be silently regenerated over
    /// working configuration.
    ///
    /// Encrypted secrets are decrypted with the passphrase in
    /// [`PASSPHRASE_VAR`](crate::secrets::PASSPHRASE_VAR).
    pub fn load<P>(path: P) -> Result<Self>
    where
        P: AsRef<Path>,
    {
        Self::load_with(path, passphrase()?)
    }

    pub(crate) fn load_with<P>(path: P, passphrase: Option<Secret>) -> Result<Self>
    where
        P: AsRef<Path>,
    {
        let path = path.as_ref();
        debug!(path = %path.display(), "Loading realm config");

        let name = realm_of(path)?;

        let contents =
            std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;

        let (mut config, omitted) = Self::parse_sections(&contents, passphrase.as_ref())
            .with_context(|| format!("Parsing {}", path.display()))?;
        for section in omitted {
            warn!(
                path = %path.display(),
                "The realm config has a `{section}` section, but this build has no {section} \
                 subsystem; ignoring it"
            );
        }

        config.passphrase = passphrase;
        config.path = Some(path.to_path_buf());
        config.name = name;
        record_synced(&config.name, path, &contents);
        Ok(config)
    }

    /// Read a realm config out of the text of one. A blank document (empty or
    /// whitespace) is the defaults.
    ///
    /// The result has no path or name, which come from the file rather than
    /// its contents, and doesn't remember the passphrase.
    ///
    /// A field the config doesn't have is an error, like malformed RON: serde
    /// would otherwise skip it, so a misspelled or misplaced setting
    /// (`user: (topt: true)`) would leave the default in force without a word,
    /// and the next write-back would erase it from the file.
    pub fn parse(contents: &str, passphrase: Option<&Secret>) -> Result<Self> {
        Ok(Self::parse_sections(contents, passphrase)?.0)
    }

    /// [`parse`](Self::parse), also returning the top-level sections that were
    /// skipped because they belong to a subsystem this build doesn't have.
    /// Those are expected of a config written for a fuller build, so they're
    /// passed over rather than refused.
    fn parse_sections(contents: &str, passphrase: Option<&Secret>) -> Result<(Self, Vec<String>)> {
        if contents.trim().is_empty() {
            return Ok((Self::default(), Vec::new()));
        }

        struct Tracked<'a>(&'a mut Vec<String>);
        impl<'de> serde::de::DeserializeSeed<'de> for Tracked<'_> {
            type Value = RealmConfig;
            fn deserialize<D>(self, deserializer: D) -> Result<RealmConfig, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                serde_ignored::deserialize(deserializer, |path| self.0.push(path.to_string()))
            }
        }

        let mut ignored = Vec::new();
        let unsealed = Unsealed::new(contents, passphrase)?;
        let config = ron_options().from_str_seed(unsealed.document(), Tracked(&mut ignored))?;

        let (omitted, unknown): (Vec<_>, Vec<_>) = ignored
            .into_iter()
            .partition(|path| OMITTED_SECTIONS.contains(&path.as_str()));
        match unknown.as_slice() {
            [] => Ok((config, omitted)),
            [field] => bail!("Unknown field `{field}`"),
            fields => bail!(
                "Unknown fields {}",
                fields
                    .iter()
                    .map(|f| format!("`{f}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Whether a server would come up serving `contents` as the realm config
    /// at `path`, without loading it: nothing is recorded, so the file at
    /// `path` is not taken to have been read.
    ///
    /// This is what an edit is held to before it replaces a config. It goes as
    /// far as [`bootstrap`](Self::bootstrap), so a CA that names a certificate
    /// file that isn't there is caught here rather than at the next start.
    pub fn check(path: &Path, contents: &str, passphrase: Option<&Secret>) -> Result<()> {
        let name = realm_of(path)?;

        let mut config = Self::parse(contents, passphrase)?;
        config.path = Some(path.to_path_buf());
        config.name = name;
        config.bootstrap()?;
        // Reconciled into the realm database at startup, which a username no
        // login could name stops cold.
        config.user.check()?;
        Ok(())
    }

    /// Every realm declared in `dir`, one per `*.realm.ron` file.
    ///
    /// This is how the global stratum server finds the realms it serves: the
    /// directory holding its database is also where its realm configs live, so
    /// nothing outside has to enumerate them. An empty directory gets a blank
    /// `default.realm.ron`, since a server that serves nothing is never what was
    /// wanted; its CA is minted on this same start and written back.
    pub fn load_dir<P>(dir: P) -> Result<Vec<Self>>
    where
        P: AsRef<Path>,
    {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir).with_context(|| format!("Creating {}", dir.display()))?;

        let entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .with_context(|| format!("Reading {}", dir.display()))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;

        // TODO remove legacy detection
        let legacy: Vec<String> = entries
            .iter()
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext == "realm" || ext == "server")
            })
            .filter_map(|path| path.file_name()?.to_str().map(String::from))
            .collect();
        if !legacy.is_empty() {
            bail!(
                "{} holds files named the old way ({}). Realm configs are now \
                 `<realm>{REALM_CONFIG_SUFFIX}` and realm certs are \
                 `<realm>{}`; rename them and start again.",
                dir.display(),
                legacy.join(", "),
                sandpolis_instance::realm::config::REALM_CERT_SUFFIX,
            );
        }

        let mut paths: Vec<PathBuf> = entries
            .into_iter()
            .filter(|path| realm_name(path).is_ok())
            .collect();

        // Sorted so the set doesn't depend on directory iteration order, which
        // decides which realm's `account.scrape` section wins.
        paths.sort();

        if paths.is_empty() {
            let path = dir.join(format!("default{REALM_CONFIG_SUFFIX}"));
            debug!(path = %path.display(), "Creating the initial realm config");
            std::fs::write(&path, "").with_context(|| format!("Creating {}", path.display()))?;
            paths.push(path);
        }

        paths.into_iter().map(Self::load).collect()
    }

    /// The directory this was loaded from, which relative certificate paths
    /// resolve against.
    pub fn base_dir(&self) -> Option<&Path> {
        self.path.as_deref().and_then(|path| path.parent())
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The passphrase this was loaded with.
    #[cfg(feature = "server")]
    pub(crate) fn passphrase(&self) -> Option<&Secret> {
        self.passphrase.as_ref()
    }

    /// The address certificates minted for this realm will name.
    pub fn server_url(&self) -> Result<Option<ServerUrl>> {
        let Some(address) = self.address.as_ref() else {
            return Ok(None);
        };
        let mut url: ServerUrl = address
            .parse()
            .with_context(|| format!("Parsing address {address:?}"))?;
        url.realm = self.name.clone();
        Ok(Some(url))
    }

    /// Turn this into what [`RealmManager::new`] needs to bring the realm up.
    ///
    /// [`RealmManager::new`]: sandpolis_instance::realm::RealmManager::new
    pub fn bootstrap(&self) -> Result<RealmBootstrap> {
        let ca = match self.ca.as_ref() {
            Some(ca) => {
                let (cert, key) = ca.load_der(self.base_dir())?;
                let key = key.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Realm {} declares a CA certificate without its private key; \
                         the global stratum server must be able to issue from it",
                        self.name
                    )
                })?;
                Some((cert, key))
            }
            None => None,
        };

        Ok(RealmBootstrap {
            name: self.name.clone(),
            ca,
            address: self.server_url()?,
        })
    }

    /// Read-modify-write the on-disk realm config under an exclusive lock.
    ///
    /// Re-reads the file from disk after acquiring the lock so the closure
    /// always sees the latest committed state, then writes the mutated value
    /// back before releasing the lock. Use this whenever multiple processes may
    /// be racing to update the same realm.
    pub fn modify<F>(&mut self, f: F) -> Result<()>
    where
        F: FnOnce(&mut RealmConfig) -> Result<()>,
    {
        let Some(path) = self.path.clone() else {
            bail!("Realm config has no associated file path");
        };
        let name = self.name.clone();
        let passphrase = self.passphrase.clone();
        if is_read_only(&name) {
            return Err(manual_edit_error(&name));
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;

        FileExt::lock_exclusive(&file)?;

        let mut buf = String::new();
        file.read_to_string(&mut buf)?;
        ensure_still_synced(&name, &buf)?;
        let unsealed = Unsealed::new(&buf, passphrase.as_ref())
            .with_context(|| format!("Decrypting {}", path.display()))?;
        if !buf.trim().is_empty() {
            *self = ron_options()
                .from_str(unsealed.document())
                .with_context(|| format!("Parsing {}", path.display()))?;
        }
        // These aren't serialized, so restore them after the reload.
        self.path = Some(path);
        self.name = name;
        self.passphrase = passphrase;

        f(self)?;

        let contents = unsealed
            .seal(&ron_options().to_string_pretty(self, ron::ser::PrettyConfig::default())?)?;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        if let Some(path) = self.path.as_deref() {
            record_synced(&self.name, path, &contents);
        }

        Ok(())
    }

    /// Record a realm CA the server generated, so the file becomes the durable
    /// copy of it.
    pub fn store_ca(&mut self, cert_pem: String, key_pem: String) -> Result<()> {
        self.modify(|config| {
            config.ca = Some(CaConfig {
                cert: CertSource::Inline(cert_pem.clone()),
                key: Some(KeySource::Inline(Secret::new(key_pem.clone()))),
            });
            Ok(())
        })
    }
}

#[cfg(test)]
mod test_realm_config {
    use super::*;

    /// A blank file means "generate everything for me", and the realm's name
    /// comes from the filename rather than the contents.
    #[test]
    fn blank_file_loads_as_defaults() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("prod.realm.ron");
        std::fs::write(&path, "  \n ")?;

        let config = RealmConfig::load(&path)?;
        assert_eq!(config.name, "prod".parse()?);
        assert!(config.ca.is_none());
        assert!(config.address.is_none());
        Ok(())
    }

    /// Malformed RON is an error, never a blank file — otherwise a typo would
    /// silently discard a working CA on the next write-back.
    #[test]
    fn malformed_file_is_an_error() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("prod.realm.ron");
        std::fs::write(&path, "(address: ")?;

        assert!(RealmConfig::load(&path).is_err());
        Ok(())
    }

    /// A setting the config doesn't have is refused with its full path, rather
    /// than skipped so that the default silently stays in force.
    #[test]
    fn unknown_field_is_an_error() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("prod.realm.ron");

        std::fs::write(&path, "(user: (topt: true))")?;
        let error = format!("{:#}", RealmConfig::load(&path).unwrap_err());
        assert!(error.contains("Unknown field `user.topt`"), "{error}");

        std::fs::write(
            &path,
            "(adress: \"gs.example.com\", server: (scan: (enabled: false)))",
        )?;
        let error = format!("{:#}", RealmConfig::load(&path).unwrap_err());
        assert!(
            error.contains("Unknown fields `adress`, `server.scan`"),
            "{error}"
        );
        Ok(())
    }

    /// A config holding encrypted secrets is held to the same: the fields are
    /// checked once it's decrypted.
    #[test]
    fn unknown_field_beside_encrypted_secrets_is_an_error() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sealedtypo.realm.ron");
        std::fs::write(&path, "")?;
        let passphrase = Some(Secret::new("correct horse".to_string()));

        RealmConfig::load_with(&path, passphrase.clone())?
            .store_ca("AAAA".into(), "BBBB".into())?;
        let written = std::fs::read_to_string(&path)?;
        assert!(written.contains("Encrypted("), "{written}");

        std::fs::write(
            &path,
            written.replacen('(', "(adress: \"gs.example.com\",", 1),
        )?;
        let error = format!(
            "{:#}",
            RealmConfig::load_with(&path, passphrase).unwrap_err()
        );
        assert!(error.contains("Unknown field `adress`"), "{error}");
        Ok(())
    }

    /// A filename that isn't a valid realm name is rejected up front rather
    /// than producing a realm nothing can address.
    #[test]
    fn invalid_filename_is_rejected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Prod!.realm.ron");
        std::fs::write(&path, "")?;

        assert!(RealmConfig::load(&path).is_err());
        Ok(())
    }

    /// A generated CA is written back inline and survives a reload, so the
    /// second run reuses it instead of minting another.
    #[test]
    fn stored_ca_round_trips() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // Realm names are unique per test: the sync registry is process-global,
        // so two tests writing the same name would race each other.
        let path = dir.path().join("storedca.realm.ron");
        std::fs::write(&path, "")?;

        let mut config = RealmConfig::load(&path)?;
        config.store_ca(
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n".into(),
            "-----BEGIN PRIVATE KEY-----\nBBBB\n-----END PRIVATE KEY-----\n".into(),
        )?;

        let reloaded = RealmConfig::load(&path)?;
        assert_eq!(reloaded.name, "storedca".parse()?);
        let ca = reloaded.ca.expect("the generated CA is written back");
        assert!(matches!(ca.cert, CertSource::Inline(_)));
        assert!(ca.key.is_some());
        Ok(())
    }

    /// A data directory with no realm config gets one, so a fresh install comes
    /// up serving something.
    #[test]
    fn empty_dir_gets_a_default_realm() -> Result<()> {
        let dir = tempfile::tempdir()?;

        let realms = RealmConfig::load_dir(dir.path())?;
        assert_eq!(realms.len(), 1);
        assert_eq!(realms[0].name, "default".parse()?);
        assert!(dir.path().join("default.realm.ron").exists());

        // A second start finds the file rather than making another one.
        let realms = RealmConfig::load_dir(dir.path())?;
        assert_eq!(realms.len(), 1);
        assert_eq!(
            realms[0].path(),
            Some(dir.path().join("default.realm.ron")).as_deref()
        );
        Ok(())
    }

    /// Every realm config is loaded, in a fixed order, and nothing else in the
    /// directory is mistaken for one — the database and the realm certs live
    /// here too.
    #[test]
    fn every_realm_file_is_loaded_in_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("prod.realm.ron"), "")?;
        std::fs::write(dir.path().join("beta.realm.ron"), "")?;
        std::fs::write(dir.path().join("prod.realm.pem"), "")?;
        std::fs::write(dir.path().join("default.db"), "")?;
        std::fs::write(dir.path().join("notes.txt"), "")?;

        let realms = RealmConfig::load_dir(dir.path())?;
        let names: Vec<_> = realms.iter().map(|realm| realm.name.to_string()).collect();
        assert_eq!(names, vec!["beta", "prod"]);
        Ok(())
    }

    /// A directory holding files from before the rename would otherwise match
    /// nothing, and the server would mint a second CA over a realm that already
    /// has one.
    #[test]
    fn legacy_filenames_are_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("prod.realm"), "")?;

        let error = RealmConfig::load_dir(dir.path())
            .expect_err("the old naming is not silently ignored")
            .to_string();
        assert!(error.contains("prod.realm"), "{error}");
        assert!(!dir.path().join("default.realm.ron").exists());
        Ok(())
    }

    /// The address is realm-qualified, since that's what a certificate's common
    /// name has to encode.
    #[test]
    fn address_carries_the_realm() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("prod.realm.ron");
        std::fs::write(&path, r#"(address: "gs.example.com:9000")"#)?;

        let url = RealmConfig::load(&path)?
            .server_url()?
            .expect("an address was declared");
        assert_eq!(url.canonical(), "gs.example.com:9000/prod");
        Ok(())
    }

    /// A file edited on disk after loading is never overwritten: the write is
    /// refused, the realm becomes read-only, and the manual edit survives.
    #[test]
    fn manual_edit_makes_config_read_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("edited.realm.ron");
        std::fs::write(&path, "")?;

        let mut config = RealmConfig::load(&path)?;
        let edit = r#"(address: "gs.example.com:9000")"#;
        std::fs::write(&path, edit)?;

        assert!(config.modify(|_| Ok(())).is_err());
        assert!(is_read_only(&"edited".parse()?));

        // Later writes are refused up front, without touching the file.
        assert!(config.store_ca("AAAA".into(), "BBBB".into()).is_err());
        assert_eq!(std::fs::read_to_string(&path)?, edit);
        Ok(())
    }

    /// The server's own write-backs don't count as manual edits, so repeated
    /// writes keep working.
    #[test]
    fn own_writes_stay_writable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("ownwrites.realm.ron");
        std::fs::write(&path, "")?;

        let mut config = RealmConfig::load(&path)?;
        config.store_ca("AAAA".into(), "BBBB".into())?;
        config.modify(|c| {
            c.address = Some("gs.example.com:9000".into());
            Ok(())
        })?;

        assert!(!is_read_only(&"ownwrites".parse()?));
        Ok(())
    }

    /// Write-back uses the same RON options as `sandpolis lsp`, so the file
    /// the server writes is one the editor accepts: no `Some(..)` around
    /// optional values and no parentheses around newtypes.
    #[test]
    fn write_back_matches_the_lsp_format() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("lspformat.realm.ron");
        std::fs::write(
            &path,
            r#"(user: (users: [(username: "admin", permissions: ["*"])]))"#,
        )?;

        let mut config = RealmConfig::load(&path)?;
        config.store_ca("AAAA".into(), "BBBB".into())?;

        let written = std::fs::read_to_string(&path)?;
        assert!(!written.contains("Some("), "{written}");
        assert!(written.contains(r#"username: "admin""#), "{written}");
        assert!(written.contains(r#"cert: Inline("AAAA")"#), "{written}");

        let reloaded = RealmConfig::load(&path)?;
        let ca = reloaded.ca.expect("the CA was written back");
        assert_eq!(ca.key, Some(KeySource::Inline(Secret::new("BBBB".into()))));
        assert_eq!(reloaded.user.users[0].username, "admin".parse()?);
        Ok(())
    }

    /// Configs in the old format, with explicit `Some(..)` and wrapped
    /// newtypes, are refused rather than migrated.
    #[test]
    fn old_format_is_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("oldformat.realm.ron");
        std::fs::write(&path, r#"(ca: Some((cert: Inline("AAAA"), key: None)))"#)?;
        assert!(RealmConfig::load(&path).is_err());

        std::fs::write(&path, r#"(user: (users: [(username: ("admin"))]))"#)?;
        assert!(RealmConfig::load(&path).is_err());
        Ok(())
    }

    /// With a passphrase, the CA key and every other secret is encrypted on
    /// write-back, and loads again. A later write leaves the ciphertext of the
    /// secrets it didn't touch alone.
    #[test]
    fn write_back_encrypts_secrets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("encrypted.realm.ron");
        std::fs::write(&path, r#"(server: (location: (key: Plaintext("ap1k3y"))))"#)?;
        let passphrase = Secret::new("correct horse".to_string());

        let mut config = RealmConfig::load_with(&path, Some(passphrase.clone()))?;
        config.store_ca("AAAA".into(), "BBBB".into())?;

        let written = std::fs::read_to_string(&path)?;
        assert!(!written.contains("BBBB"), "{written}");
        assert!(!written.contains("ap1k3y"), "{written}");
        assert!(written.contains(r#"cert: Inline("AAAA")"#), "{written}");
        assert!(written.contains("key: Inline(Encrypted("), "{written}");

        let mut reloaded = RealmConfig::load_with(&path, Some(passphrase.clone()))?;
        let expected = Some(KeySource::Inline(Secret::new("BBBB".into())));
        assert_eq!(reloaded.ca.as_ref().expect("a CA").key, expected);
        assert_eq!(
            reloaded.server.location.key,
            Some(Secret::new("ap1k3y".into()))
        );

        reloaded.modify(|c| {
            c.address = Some("gs.example.com".into());
            Ok(())
        })?;
        let rewritten = std::fs::read_to_string(&path)?;
        let encrypted = |document: &str| -> Vec<String> {
            document
                .lines()
                .filter(|line| line.contains("Encrypted("))
                .map(String::from)
                .collect()
        };
        assert_eq!(encrypted(&rewritten).len(), 2, "{rewritten}");
        assert_eq!(encrypted(&rewritten), encrypted(&written));

        // It takes the passphrase to load, and the error says how to give it.
        let error = format!("{:#}", RealmConfig::load_with(&path, None).unwrap_err());
        assert!(error.contains("$S7S_REALM_PASSPHRASE"), "{error}");
        let wrong = Some(Secret::new("battery staple".to_string()));
        assert!(RealmConfig::load_with(&path, wrong).is_err());
        Ok(())
    }

    /// Without a passphrase, secrets are written back as the plaintext they
    /// are, not as the placeholder a secret serializes as on its own.
    #[test]
    fn write_back_without_a_passphrase_keeps_plaintext() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("plaintext.realm.ron");
        std::fs::write(&path, r#"(server: (location: (key: Plaintext("ap1k3y"))))"#)?;

        RealmConfig::load_with(&path, None)?.store_ca("AAAA".into(), "BBBB".into())?;

        let written = std::fs::read_to_string(&path)?;
        assert!(
            written.contains(r#"key: Inline(Plaintext("BBBB"))"#),
            "{written}"
        );
        assert!(written.contains(r#"key: Plaintext("ap1k3y")"#), "{written}");
        Ok(())
    }

    /// The CA key a config from before it was a secret holds is refused, with
    /// an error that says how to write it.
    #[test]
    fn a_bare_ca_key_is_refused() {
        let error =
            RealmConfig::parse(r#"(ca: (cert: Inline("AAAA"), key: Inline("BBBB")))"#, None)
                .unwrap_err()
                .to_string();
        assert!(error.contains("Plaintext(\"...\")"), "{error}");
        assert!(!error.contains("BBBB"), "{error}");
    }
}
