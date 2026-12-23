//! The realm configs this server was started on, as the realm config stream
//! reads and replaces them (`sandpolis edit` with no file).
//!
//! A config replaced through here is a manual edit that happened to arrive
//! over the network, and is treated as one: the server stops writing the file
//! back, so the next persist can't clobber the change, and applies it at its
//! next start. See [`config_watch`](super::config_watch) for the same thing
//! happening on disk.

use crate::config::{self, RealmConfig};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use roniker::Secret;
use sandpolis_instance::realm::RealmName;
use sandpolis_server::realm_config::server::{RealmConfigStore, Replaced};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

struct RealmConfigFile {
    path: PathBuf,
    /// What this server decrypts the file with, now and at its next start.
    passphrase: Option<Secret>,
}

/// The file behind each realm this server serves.
pub struct RealmConfigFiles {
    files: HashMap<RealmName, RealmConfigFile>,

    /// Why a realm this server serves has no file here, for the error.
    missing: &'static str,
}

impl RealmConfigFiles {
    /// The files `realms` were loaded from. `missing` says why a realm isn't
    /// among them.
    pub fn new(realms: &[RealmConfig], missing: &'static str) -> Self {
        Self {
            files: realms
                .iter()
                .filter_map(|realm| {
                    let file = RealmConfigFile {
                        path: realm.path()?.to_path_buf(),
                        passphrase: realm.passphrase().cloned(),
                    };
                    Some((realm.name.clone(), file))
                })
                .collect(),
            missing,
        }
    }

    fn file(&self, realm: &RealmName) -> Result<&RealmConfigFile> {
        match self.files.get(realm) {
            Some(file) => Ok(file),
            None => bail!(
                "realm {realm} has no config file on this server: {}",
                self.missing
            ),
        }
    }
}

impl RealmConfigStore for RealmConfigFiles {
    fn read(&self, realm: &RealmName) -> Result<String> {
        let path = &self.file(realm)?.path;
        let mut file =
            std::fs::File::open(path).with_context(|| format!("Reading {}", path.display()))?;
        // Shared, so the read can't land in the middle of a write-back.
        FileExt::lock_shared(&file)?;

        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        Ok(contents)
    }

    fn replace(&self, realm: &RealmName, base: &str, contents: &str) -> Result<Replaced> {
        let RealmConfigFile { path, passphrase } = self.file(realm)?;

        // Before the file is touched: a config the server can't start on must
        // never get there, since whoever sent it has no way back in afterwards.
        if let Err(e) = RealmConfig::check(path, contents, passphrase.as_ref()) {
            return Ok(Replaced::Invalid(format!("{e:#}")));
        }

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("Opening {}", path.display()))?;
        FileExt::lock_exclusive(&file)?;

        let mut on_disk = String::new();
        file.read_to_string(&mut on_disk)?;
        if on_disk != base {
            return Ok(Replaced::Conflict);
        }
        if on_disk == contents {
            return Ok(Replaced::Written);
        }

        // From here on the file is the user's, like one edited on disk: the
        // running server keeps the realm it started with and must not write
        // its own state over the change.
        config::mark_read_only(realm);

        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        Ok(Replaced::Written)
    }
}

#[cfg(test)]
mod test_config_store {
    use super::*;

    // Realm names in these tests are unique across the whole test binary: the
    // sync registry is process-global and tests run in parallel.

    /// A realm config loaded the way the server loads it, and the store over
    /// it.
    fn loaded(
        dir: &std::path::Path,
        name: &str,
        contents: &str,
    ) -> Result<(PathBuf, RealmConfigFiles)> {
        let path = dir.join(format!("{name}.realm.ron"));
        std::fs::write(&path, contents)?;
        let realm = RealmConfig::load(&path)?;
        Ok((
            path,
            RealmConfigFiles::new(&[realm], "not served from a file"),
        ))
    }

    /// What is sent is the file as it is on disk, comments and all.
    #[test]
    fn read_returns_the_file_verbatim() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let contents = "// reachable from outside\n(address: \"gs.example.com:9000\")\n";
        let (_, store) = loaded(dir.path(), "storeread", contents)?;

        assert_eq!(store.read(&"storeread".parse()?)?, contents);
        Ok(())
    }

    /// A replaced config is on disk as it was sent, and the server stops
    /// writing the file back so the change survives until the restart that
    /// applies it.
    #[test]
    fn replace_writes_the_file_and_stops_write_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (path, store) = loaded(dir.path(), "storewrite", "")?;
        let name: RealmName = "storewrite".parse()?;
        let edit = "// mine\n(address: \"gs.example.com:9000\")\n";

        assert!(matches!(store.replace(&name, "", edit)?, Replaced::Written));
        assert_eq!(std::fs::read_to_string(&path)?, edit);
        assert!(config::is_read_only(&name));

        // The server's own write-back is refused, and the edit is still there.
        assert!(
            RealmConfig::load(&path)?
                .store_ca("AAAA".into(), "BBBB".into())
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path)?, edit);

        // A second edit goes through all the same, based on the first.
        let second = "(address: \"gs.example.com:9001\")\n";
        assert!(matches!(
            store.replace(&name, edit, second)?,
            Replaced::Written
        ));
        assert_eq!(std::fs::read_to_string(&path)?, second);
        Ok(())
    }

    /// A write based on contents the file no longer has leaves it alone, and
    /// leaves the server writing it back.
    #[test]
    fn replace_refuses_a_stale_base() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let current = "(address: \"gs.example.com:9000\")";
        let (path, store) = loaded(dir.path(), "storestale", current)?;
        let name: RealmName = "storestale".parse()?;

        assert!(matches!(
            store.replace(&name, "", "(address: \"other.example.com\")")?,
            Replaced::Conflict
        ));
        assert_eq!(std::fs::read_to_string(&path)?, current);
        assert!(!config::is_read_only(&name));
        Ok(())
    }

    /// A config the server couldn't start on never reaches the disk: malformed
    /// RON, an unknown permission, a username no login could name, or a CA
    /// that has lost its private key.
    #[test]
    fn replace_refuses_what_the_server_could_not_start_on() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (path, store) = loaded(dir.path(), "storebad", "")?;
        let name: RealmName = "storebad".parse()?;

        for bad in [
            "(address: ",
            "(user: (users: [(username: \"admin\", permissions: [\"nonsense\"])]))",
            "(user: (users: [(username: \"bob\", permissions: [\"*\"])]))",
            "(ca: (cert: Inline(\"-----BEGIN CERTIFICATE-----\\nAAAA\\n-----END CERTIFICATE-----\\n\")))",
        ] {
            assert!(
                matches!(store.replace(&name, "", bad)?, Replaced::Invalid(_)),
                "{bad}"
            );
        }
        assert_eq!(std::fs::read_to_string(&path)?, "");
        assert!(!config::is_read_only(&name));
        Ok(())
    }

    /// A realm that didn't come from a file has nothing to read or replace,
    /// and the error says why.
    #[test]
    fn a_realm_without_a_file_is_an_error() -> Result<()> {
        let store = RealmConfigFiles::new(&[], "it was started without --data");
        let name: RealmName = "storenone".parse()?;

        let error = store.read(&name).unwrap_err().to_string();
        assert!(error.contains("started without --data"), "{error}");
        assert!(store.replace(&name, "", "").is_err());
        Ok(())
    }

    /// Secrets are sent and stored encrypted, and a config this server couldn't
    /// decrypt at its next start is refused.
    #[test]
    fn replace_takes_only_secrets_it_can_decrypt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("storesecret.realm.ron");
        std::fs::write(&path, "")?;
        let passphrase = Secret::new("correct horse".to_string());
        let realm = RealmConfig::load_with(&path, Some(passphrase.clone()))?;
        let store = RealmConfigFiles::new(&[realm], "not served from a file");
        let name: RealmName = "storesecret".parse()?;

        let document = "(server: (location: (key: Plaintext(\"ap1k3y\"))))";
        let foreign = roniker::secret::encrypt(document, "battery staple")?;
        assert!(matches!(
            store.replace(&name, "", &foreign)?,
            Replaced::Invalid(_)
        ));
        assert_eq!(std::fs::read_to_string(&path)?, "");

        let sealed = roniker::secret::encrypt(document, passphrase.expose())?;
        assert!(matches!(
            store.replace(&name, "", &sealed)?,
            Replaced::Written
        ));
        assert_eq!(store.read(&name)?, sealed);
        Ok(())
    }
}
