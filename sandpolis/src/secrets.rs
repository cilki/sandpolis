//! The secrets in a realm config: decrypting them on the way in, and encrypting
//! them on the way back out.
//!
//! Not in `config.rs`, because `build.rs` indexes every type in there as one
//! that a realm config can be written with.

use anyhow::{Result, bail};
use roniker::{Secret, secret};

/// The environment variable holding the passphrase that the secrets in realm
/// configs are encrypted with.
///
/// Not a command line flag, since those are visible to every user of the host.
pub const PASSPHRASE_VAR: &str = "S7S_REALM_PASSPHRASE";

/// The passphrase out of [`PASSPHRASE_VAR`], if it's set.
pub(crate) fn passphrase() -> Result<Option<Secret>> {
    match std::env::var(PASSPHRASE_VAR) {
        // Someone who sets it expects their secrets to be encrypted, so don't
        // go on to write them in plaintext.
        Ok(value) if value.is_empty() => bail!("${PASSPHRASE_VAR} is set, but empty"),
        Ok(value) => Ok(Some(Secret::new(value))),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => bail!("${PASSPHRASE_VAR} is not valid UTF-8"),
    }
}

/// The text of a realm config with its secrets decrypted, and what it takes to
/// encrypt them again.
pub(crate) struct Unsealed {
    document: String,
    passphrase: Option<Secret>,
    /// Present when the text held encrypted secrets.
    decrypted: Option<secret::Decrypted>,
}

impl Unsealed {
    /// Decrypt `contents`, which takes a passphrase only if it holds encrypted
    /// secrets.
    pub(crate) fn new(contents: &str, passphrase: Option<&Secret>) -> Result<Self> {
        let decrypted = if secret::has_encrypted(contents) {
            let Some(passphrase) = passphrase else {
                bail!(
                    "The realm config holds encrypted secrets: set ${PASSPHRASE_VAR} to the \
                     passphrase they were encrypted with"
                );
            };
            Some(secret::decrypt(contents, passphrase.expose())?)
        } else {
            None
        };

        Ok(Self {
            document: match &decrypted {
                Some(decrypted) => decrypted.document().to_string(),
                None => contents.to_string(),
            },
            passphrase: passphrase.cloned(),
            decrypted,
        })
    }

    /// The text, with every secret in plaintext.
    pub(crate) fn document(&self) -> &str {
        &self.document
    }

    /// `document`, a changed copy of [`Self::document`], with its secrets
    /// encrypted. Those that weren't changed keep their ciphertext.
    ///
    /// Without a passphrase the secrets stay in plaintext, which is how they
    /// were found.
    pub(crate) fn seal(&self, document: &str) -> Result<String> {
        match (&self.decrypted, &self.passphrase) {
            (Some(decrypted), _) => decrypted.reencrypt(document),
            (None, Some(passphrase)) => secret::encrypt(document, passphrase.expose()),
            (None, None) => Ok(document.to_string()),
        }
    }
}
