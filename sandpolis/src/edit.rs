//! `sandpolis edit`: change a realm config in the user's editor, and save only
//! what a server could start on.
//!
//! The document is copied into a private directory and the editor is run on
//! the copy, with `sandpolis lsp --realm` attached where the editor can be told
//! about a language server (see [`roniker::editor`]). What comes back is held
//! to the checks the server itself makes before it replaces the original, so a
//! typo is caught here rather than at the server's next start.
//!
//! There are two places the original can be:
//!
//! - A file, named on the command line ([`edit_file`]). This is how a config
//!   is edited on the server's own host, and how the first user of a realm is
//!   made.
//! - The global stratum server this client is attached to ([`edit_remote`]),
//!   over the realm config stream. That takes a logged-in user holding
//!   `server:config`.
//!
//! The copy has every secret in plaintext, and what is saved has every secret
//! encrypted, given the passphrase in `$S7S_REALM_PASSPHRASE`. The server's
//! copy is decrypted and encrypted on this side: the passphrase is never sent.
//!
//! Either way the running server keeps the realm it started with: a realm is
//! fixed at startup, so the change applies at the next start.

use crate::config::{REALM_CONFIG_SUFFIX, RealmConfig};
use crate::secrets::{PASSPHRASE_VAR, Unsealed, passphrase};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use roniker::editor::{Editor, LanguageServer};
use roniker::{Secret, secret};
use std::fs::OpenOptions;
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The person an edit is for: someone to run an editor for, and to ask.
///
/// A trait so the tests can stand in for both.
trait Operator {
    /// Run the editor on `file` until the user is done with it.
    fn edit(&mut self, file: &Path) -> Result<()>;

    /// Ask a yes/no question. `default` is the answer to just pressing enter.
    fn confirm(&mut self, question: &str, default: bool) -> bool;
}

/// The user's own editor, and the terminal the command was run from.
struct Console {
    editor: Editor,
    server: LanguageServer,
}

impl Console {
    fn new() -> Result<Self> {
        Ok(Self {
            editor: Editor::from_env(),
            // What an editor would be configured to run for a realm config.
            server: LanguageServer::current_exe("sandpolis", ["lsp", "--realm"])?,
        })
    }
}

impl Operator for Console {
    fn edit(&mut self, file: &Path) -> Result<()> {
        let status = self
            .editor
            .command(file, &self.server)?
            .status()
            .with_context(|| format!("failed to run {}", self.editor))?;
        if !status.success() {
            bail!("{} failed: {status}", self.editor);
        }
        Ok(())
    }

    fn confirm(&mut self, question: &str, default: bool) -> bool {
        // Nobody to ask means no: never loop on an editor, and never overwrite
        // something, on behalf of a script.
        if !std::io::stdin().is_terminal() {
            eprintln!("{question}");
            return false;
        }

        eprint!("{question} {} ", if default { "[Y/n]" } else { "[y/N]" });
        let _ = std::io::stderr().flush();

        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return false;
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "" => default,
            "y" | "yes" => true,
            _ => false,
        }
    }
}

/// A private copy of a document for the editor to work on.
///
/// It gets a directory of its own, readable by this user only: the document
/// holds the realm CA's private key, and Helix is given its configuration for
/// the session in a `.helix` directory next to the file. The copy keeps the
/// realm config's name, which is what an editor that isn't told picks the
/// language server by. Everything goes when this is dropped.
struct Draft {
    dir: tempfile::TempDir,
    file: PathBuf,
}

impl Draft {
    /// A copy of `contents` called `name`.
    fn new(name: &str, contents: &str) -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("sandpolis-edit-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }

        // The runtime directory is this user's alone and usually in memory.
        // It is only named by the environment, so it may not be there.
        let parent = dirs::runtime_dir()
            .filter(|dir| dir.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let dir = builder
            .tempdir_in(&parent)
            .with_context(|| format!("Creating a directory in {}", parent.display()))?;

        let file = dir.path().join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&file)
            .and_then(|mut file| file.write_all(contents.as_bytes()))
            .with_context(|| format!("Writing {}", file.display()))?;

        Ok(Self { dir, file })
    }

    fn read(&self) -> Result<String> {
        std::fs::read_to_string(&self.file)
            .with_context(|| format!("Reading {}", self.file.display()))
    }

    /// Leave the copy where it is instead of removing it, for an edit that
    /// could not be saved.
    fn keep(self) -> PathBuf {
        let _ = self.dir.keep();
        self.file
    }
}

/// Run the editor on `draft` until it holds something `check` accepts, or the
/// user gives up, which is an error.
///
/// Returns what to save, or `None` when the draft was left as `original`.
fn revise(
    draft: &Draft,
    original: &str,
    operator: &mut dyn Operator,
    check: &dyn Fn(&str) -> Result<()>,
) -> Result<Option<String>> {
    loop {
        operator.edit(&draft.file)?;

        let edited = draft.read()?;
        if edited == original {
            return Ok(None);
        }
        match check(&edited) {
            Ok(()) => return Ok(Some(edited)),
            // The draft still holds what the user wrote, so going around again
            // picks up where they left off.
            Err(e) => {
                if !operator.confirm(
                    &format!("The config is not valid: {e:#}\nEdit it again?"),
                    true,
                ) {
                    bail!("the config was left invalid, so it was not saved");
                }
            }
        }
    }
}

/// Whether to save a config that was left as it was, to encrypt the secrets
/// it holds in plaintext: `original` has some, there is a passphrase to encrypt
/// them with, and the user wants to.
fn encrypt_unchanged(
    original: &str,
    passphrase: Option<&Secret>,
    operator: &mut dyn Operator,
) -> bool {
    passphrase.is_some()
        && secret::has_plaintext(original)
        && operator.confirm(
            "The config was not changed, but it holds secrets in plaintext. Encrypt them?",
            true,
        )
}

/// Point out secrets in `saved` that were left in plaintext for want of a
/// passphrase.
fn warn_plaintext(saved: &str) {
    if secret::has_plaintext(saved) {
        eprintln!(
            "Its secrets are in plaintext. To encrypt them, set ${PASSPHRASE_VAR} here and \
             where the server runs, and edit it again."
        );
    }
}

/// An edit that could not be saved: keep the draft, and say where it is.
fn unsaved(draft: Draft, reason: anyhow::Error) -> anyhow::Error {
    let kept = draft.keep();
    reason.context(format!(
        "the edit was not saved. It was kept at {}, which holds the realm's \
         secrets: delete it once you are done with it",
        kept.display()
    ))
}

/// Put `contents` in place of the file at `path`, under the lock the server
/// writes it with.
///
/// With `expected`, nothing is written unless the file still reads that, and
/// the return value says whether it did.
fn write_file(path: &Path, expected: Option<&str>, contents: &str) -> Result<bool> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("Opening {}", path.display()))?;
    FileExt::lock_exclusive(&file)?;

    if let Some(expected) = expected {
        let mut on_disk = String::new();
        file.read_to_string(&mut on_disk)?;
        if on_disk != expected {
            return Ok(false);
        }
    }

    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    Ok(true)
}

/// Edit the realm config at `path`, which is created if it isn't there.
pub fn edit_file(path: &Path) -> Result<ExitCode> {
    edit_file_as(path, passphrase()?.as_ref(), &mut Console::new()?)
}

fn edit_file_as(
    path: &Path,
    passphrase: Option<&Secret>,
    operator: &mut dyn Operator,
) -> Result<ExitCode> {
    // The name is the realm, and a file named any other way is one no server
    // reads, so say so before the editor comes up rather than after.
    let realm = crate::config::realm_of(path)?;

    let original = match std::fs::read_to_string(path) {
        Ok(contents) => {
            // Likewise for a file this user can read but not write, which is
            // what a config installed by a package usually is.
            OpenOptions::new()
                .write(true)
                .open(path)
                .with_context(|| format!("{} can't be written to", path.display()))?;
            contents
        }
        // A realm exists because a file declares it, so this is how one is
        // made.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("Reading {}", path.display())),
    };

    let unsealed = Unsealed::new(&original, passphrase)?;
    let draft = Draft::new(
        &format!("{realm}{REALM_CONFIG_SUFFIX}"),
        unsealed.document(),
    )?;
    let check = |contents: &str| RealmConfig::check(path, contents, passphrase);
    let edited = match revise(&draft, unsealed.document(), operator, &check)? {
        Some(edited) => edited,
        None if encrypt_unchanged(&original, passphrase, operator) => {
            unsealed.document().to_string()
        }
        None => {
            println!("No changes.");
            return Ok(ExitCode::SUCCESS);
        }
    };
    let sealed = match unsealed.seal(&edited) {
        Ok(sealed) => sealed,
        Err(e) => return Err(unsaved(draft, e)),
    };

    let saved = match write_file(path, Some(&original), &sealed) {
        Ok(true) => Ok(()),
        // The server writes its own state back into this file, so it can move
        // while the editor is open.
        Ok(false) => {
            if operator.confirm(
                &format!(
                    "{} changed on disk while it was open. Overwrite it with your version?",
                    path.display()
                ),
                false,
            ) {
                write_file(path, None, &sealed).map(|_| ())
            } else {
                Err(anyhow::anyhow!(
                    "{} changed on disk while it was open",
                    path.display()
                ))
            }
        }
        Err(e) => Err(e),
    };
    if let Err(e) = saved {
        return Err(unsaved(draft, e));
    }

    println!(
        "Saved {}. A server already running on it applies the change at its next start.",
        path.display()
    );
    warn_plaintext(&sealed);
    Ok(ExitCode::SUCCESS)
}

/// What a client can tell about a config before the server has seen it: that
/// it parses, that the address in it is one, and that its usernames are.
///
/// The server checks again, and further: it knows every subsystem it was built
/// with, and where the certificates a config names would be read from.
fn check_remote(contents: &str, passphrase: Option<&Secret>) -> Result<()> {
    let config = RealmConfig::parse(contents, passphrase)?;
    config.server_url()?;
    config.user.check()?;
    Ok(())
}

/// Fetch the realm config from the server at the other end of `connection`,
/// which is called `server` in errors.
async fn read_remote(
    connection: &sandpolis_instance::network::InstanceConnection,
    server: &str,
) -> Result<(sandpolis_instance::realm::RealmName, String)> {
    use sandpolis_server::realm_config::client::request;
    use sandpolis_server::realm_config::{
        RealmConfigStreamRequest as Request, RealmConfigStreamResponse as Response,
    };

    match request(connection, Request::Read).await? {
        Response::Contents { realm, contents } => Ok((realm, contents)),
        Response::Refused(reason) => bail!("{server} did not send its realm config: {reason}"),
        other => bail!("{server} answered a read with {other:?}"),
    }
}

/// Edit the config of the realm this client is attached to, on the server
/// that holds it.
pub async fn edit_remote() -> Result<ExitCode> {
    use sandpolis_server::realm_config::client::request;
    use sandpolis_server::realm_config::{
        RealmConfigStreamRequest as Request, RealmConfigStreamResponse as Response,
    };
    use std::time::Duration;

    let passphrase = passphrase()?;
    let passphrase = passphrase.as_ref();

    let connection = sandpolis_client::sync::require_connection(Duration::from_secs(30)).await?;
    let server = sandpolis_client::sync::primary_server_url()
        .map(|url| url.to_string())
        .unwrap_or_else(|| "the server".into());

    let (realm, mut base) = read_remote(&connection, &server).await?;
    // Decrypting and encrypting take about a second a secret, by design.
    let unseal =
        |contents: &str| tokio::task::block_in_place(|| Unsealed::new(contents, passphrase));
    let mut unsealed = unseal(&base)?;
    let draft = Draft::new(
        &format!("{realm}{REALM_CONFIG_SUFFIX}"),
        unsealed.document(),
    )?;
    let mut console = Console::new()?;

    // The editor and the prompts hold this thread for as long as the user
    // takes, while the connection is kept up on the others.
    let ask = |console: &mut Console, question: String, default: bool| {
        tokio::task::block_in_place(|| console.confirm(&question, default))
    };

    loop {
        let revised = tokio::task::block_in_place(|| {
            let check = |contents: &str| check_remote(contents, passphrase);
            anyhow::Ok(
                match revise(&draft, unsealed.document(), &mut console, &check)? {
                    None if encrypt_unchanged(&base, passphrase, &mut console) => {
                        Some(unsealed.document().to_string())
                    }
                    revised => revised,
                },
            )
        })?;
        let Some(edited) = revised else {
            println!("No changes.");
            return Ok(ExitCode::SUCCESS);
        };

        // Send it, more than once if the config moved underneath the edit.
        // What comes out is why it wasn't saved, or nothing when the answer is
        // to go back to the editor.
        let failure = loop {
            let sealed = match tokio::task::block_in_place(|| unsealed.seal(&edited)) {
                Ok(sealed) => sealed,
                Err(e) => break Some(e),
            };
            let write = Request::Write {
                base: base.clone(),
                contents: sealed.clone(),
            };
            match request(&connection, write).await {
                Ok(Response::Written) => {
                    println!(
                        "Saved the config of realm {realm} on {server}. The server \
                         applies it at its next start."
                    );
                    warn_plaintext(&sealed);
                    return Ok(ExitCode::SUCCESS);
                }
                // The server knows more than `check_remote` does, so this is
                // an invalid draft found out later.
                Ok(Response::Invalid(reason)) => {
                    let question =
                        format!("{server} can't start on this config: {reason}\nEdit it again?");
                    if ask(&mut console, question, true) {
                        break None;
                    }
                    // Given up on, like a draft that never got valid.
                    bail!("the config was left invalid, so it was not saved");
                }
                // The server writes its own state back into the file, and
                // someone else may be editing it too.
                Ok(Response::Conflict) => {
                    let question = format!(
                        "The config changed on {server} while it was open. \
                         Overwrite it with your version?"
                    );
                    if !ask(&mut console, question, false) {
                        break Some(anyhow::anyhow!(
                            "the config changed on {server} while it was open"
                        ));
                    }
                    // Whatever it reads now is what gets replaced.
                    match read_remote(&connection, &server).await {
                        Ok((_, current)) => match unseal(&current) {
                            Ok(current_unsealed) => {
                                base = current;
                                unsealed = current_unsealed;
                            }
                            Err(e) => break Some(e),
                        },
                        Err(e) => break Some(e),
                    }
                }
                Ok(Response::Refused(reason)) => {
                    break Some(anyhow::anyhow!(
                        "{server} did not take the config: {reason}"
                    ));
                }
                Ok(other) => {
                    break Some(anyhow::anyhow!("{server} answered a write with {other:?}"));
                }
                Err(e) => break Some(e),
            }
        };

        if let Some(failure) = failure {
            return Err(unsaved(draft, failure));
        }
    }
}

#[cfg(test)]
mod test_edit {
    use super::*;
    use std::collections::VecDeque;

    /// An operator that writes each of `edits` over the draft in turn, and
    /// answers every question with the next of `answers`.
    #[derive(Default)]
    struct Script {
        edits: VecDeque<&'static str>,
        answers: VecDeque<bool>,
        /// What was asked, in order.
        asked: Vec<String>,
        /// Run while the "editor" is open, for what happens behind its back.
        meanwhile: Option<Box<dyn FnMut()>>,
    }

    impl Script {
        fn new(edits: &[&'static str], answers: &[bool]) -> Self {
            Self {
                edits: edits.iter().copied().collect(),
                answers: answers.iter().copied().collect(),
                ..Default::default()
            }
        }
    }

    impl Operator for Script {
        fn edit(&mut self, file: &Path) -> Result<()> {
            let edit = self
                .edits
                .pop_front()
                .expect("the editor was run once too often");
            std::fs::write(file, edit)?;
            if let Some(meanwhile) = self.meanwhile.as_mut() {
                meanwhile();
            }
            Ok(())
        }

        fn confirm(&mut self, question: &str, _default: bool) -> bool {
            self.asked.push(question.to_string());
            self.answers.pop_front().expect("an unexpected question")
        }
    }

    /// The draft is private to the user, keeps the config's name, and is gone
    /// afterwards.
    #[test]
    fn the_draft_is_private_and_removed() -> Result<()> {
        let draft = Draft::new("prod.realm.ron", "(address: \"a\")")?;
        let dir = draft.file.parent().unwrap().to_path_buf();

        assert_eq!(draft.file.file_name().unwrap(), "prod.realm.ron");
        assert_eq!(draft.read()?, "(address: \"a\")");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
            assert_eq!(
                std::fs::metadata(&draft.file)?.permissions().mode() & 0o777,
                0o600
            );
        }

        drop(draft);
        assert!(!dir.exists());
        Ok(())
    }

    /// An edit that can't be saved leaves the draft behind, and the error says
    /// where.
    #[test]
    fn an_unsaved_draft_is_kept() -> Result<()> {
        let draft = Draft::new("prod.realm.ron", "(address: \"a\")")?;
        let file = draft.file.clone();

        let error = format!("{:#}", unsaved(draft, anyhow::anyhow!("no route")));
        assert!(error.contains(&file.display().to_string()), "{error}");
        assert!(error.contains("no route"), "{error}");
        assert_eq!(std::fs::read_to_string(&file)?, "(address: \"a\")");

        std::fs::remove_dir_all(file.parent().unwrap())?;
        Ok(())
    }

    /// A valid edit is saved over the file.
    #[test]
    fn a_valid_edit_is_saved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("editsave.realm.ron");
        std::fs::write(&path, "(address: \"a.example.com\")")?;

        let mut script = Script::new(&["// moved\n(address: \"b.example.com\")\n"], &[]);
        edit_file_as(&path, None, &mut script)?;

        assert_eq!(
            std::fs::read_to_string(&path)?,
            "// moved\n(address: \"b.example.com\")\n"
        );
        assert!(script.asked.is_empty());
        Ok(())
    }

    /// Leaving the editor without a change writes nothing, not even a file
    /// that wasn't there.
    #[test]
    fn no_change_writes_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("editnone.realm.ron");

        edit_file_as(&path, None, &mut Script::new(&[""], &[]))?;
        assert!(!path.exists());
        Ok(())
    }

    /// A realm is made by editing a config that isn't there yet.
    #[test]
    fn a_missing_file_is_created() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("editnew.realm.ron");

        edit_file_as(
            &path,
            None,
            &mut Script::new(&["(address: \"a.example.com\")"], &[]),
        )?;
        assert_eq!(
            std::fs::read_to_string(&path)?,
            "(address: \"a.example.com\")"
        );
        Ok(())
    }

    /// An invalid edit goes back to the editor with what the user wrote, and
    /// the question says what was wrong with it.
    #[test]
    fn an_invalid_edit_is_edited_again() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("editagain.realm.ron");
        std::fs::write(&path, "")?;

        let mut script = Script::new(&["(address: ", "(address: \"a.example.com\")"], &[true]);
        edit_file_as(&path, None, &mut script)?;

        assert_eq!(
            std::fs::read_to_string(&path)?,
            "(address: \"a.example.com\")"
        );
        assert_eq!(script.asked.len(), 1);
        assert!(script.asked[0].starts_with("The config is not valid: "));
        Ok(())
    }

    /// Giving up on an invalid edit is an error, and the file is as it was.
    #[test]
    fn an_invalid_edit_is_never_saved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("editbad.realm.ron");
        std::fs::write(&path, "(address: \"a.example.com\")")?;

        for bad in [
            // Not RON
            "(address: ",
            // Not a permission
            "(user: (users: [(username: \"admin\", permissions: [\"nonsense\"])]))",
            // Not a username: the server would refuse to start on it
            "(user: (users: [(username: \"Admin\", permissions: [\"*\"])]))",
            // A CA the server couldn't issue from
            "(ca: (cert: Path(\"missing.pem\"), key: Path(\"missing.key\")))",
        ] {
            assert!(
                edit_file_as(&path, None, &mut Script::new(&[bad], &[false])).is_err(),
                "{bad}"
            );
            assert_eq!(
                std::fs::read_to_string(&path)?,
                "(address: \"a.example.com\")"
            );
        }
        Ok(())
    }

    /// A file that moved while the editor was open is only overwritten when
    /// the user says so; otherwise the edit is kept aside.
    #[test]
    fn a_file_changed_meanwhile_is_not_overwritten_unasked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("editrace.realm.ron");
        std::fs::write(&path, "")?;
        let theirs = "(address: \"theirs.example.com\")";
        let mine = "(address: \"mine.example.com\")";
        let write_theirs = {
            let path = path.clone();
            move || std::fs::write(&path, theirs).unwrap()
        };

        // Declined: the file keeps the other change, and the draft is kept.
        let mut script = Script::new(&[mine], &[false]);
        script.meanwhile = Some(Box::new(write_theirs.clone()));
        let error = format!("{:#}", edit_file_as(&path, None, &mut script).unwrap_err());
        assert_eq!(std::fs::read_to_string(&path)?, theirs);
        assert!(error.contains("changed on disk"), "{error}");

        let kept = error
            .split("kept at ")
            .nth(1)
            .and_then(|rest| rest.split(", which").next())
            .expect("the error names the kept draft");
        assert_eq!(std::fs::read_to_string(kept)?, mine);
        std::fs::remove_dir_all(Path::new(kept).parent().unwrap())?;

        // Accepted: the user's version wins.
        std::fs::write(&path, "")?;
        let mut script = Script::new(&[mine], &[true]);
        script.meanwhile = Some(Box::new(write_theirs));
        edit_file_as(&path, None, &mut script)?;
        assert_eq!(std::fs::read_to_string(&path)?, mine);
        Ok(())
    }

    /// A file no server would read as a realm config is refused before the
    /// editor is run.
    #[test]
    fn a_file_not_named_like_a_realm_config_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        // The script has no edits, so running the editor at all would panic.
        let error = edit_file_as(&dir.path().join("prod.ron"), None, &mut Script::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("<realm>.realm.ron"), "{error}");
    }

    /// The client's own check lets through what only the server can judge, and
    /// stops what is wrong anywhere.
    #[test]
    fn the_remote_check_is_the_part_a_client_can_make() {
        assert!(check_remote("", None).is_ok());
        assert!(check_remote("(address: \"gs.example.com:9000\")", None).is_ok());
        // Where this file would be read from is the server's to know.
        assert!(
            check_remote(
                "(ca: (cert: Path(\"ca.pem\"), key: Path(\"ca.key\")))",
                None
            )
            .is_ok()
        );

        assert!(check_remote("(address: ", None).is_err());
        assert!(check_remote("(address: \"not a host\")", None).is_err());
        assert!(check_remote("(user: (users: [(username: \"bob.smith\")]))", None).is_err());
    }

    /// The editor gets the secrets in plaintext, and the file gets them
    /// encrypted. One that wasn't changed keeps its ciphertext, so the file
    /// only differs where it was edited.
    #[test]
    fn secrets_are_plaintext_in_the_editor_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("editsecret.realm.ron");
        let passphrase = Secret::new("correct horse".to_string());
        let original = "(server: (location: (key: Plaintext(\"0ld\"))))";
        std::fs::write(&path, secret::encrypt(original, passphrase.expose())?)?;
        let before = std::fs::read_to_string(&path)?;

        // Left alone, it isn't written, and nothing is asked.
        let mut script = Script::new(&[original], &[]);
        edit_file_as(&path, Some(&passphrase), &mut script)?;
        assert_eq!(std::fs::read_to_string(&path)?, before);

        let edit = "// moved\n(server: (location: (key: Plaintext(\"0ld\"))))";
        edit_file_as(&path, Some(&passphrase), &mut Script::new(&[edit], &[]))?;
        assert_eq!(
            std::fs::read_to_string(&path)?,
            format!("// moved\n{before}")
        );

        let edit = "(server: (location: (key: Plaintext(\"n3w\"))))";
        edit_file_as(&path, Some(&passphrase), &mut Script::new(&[edit], &[]))?;
        let after = std::fs::read_to_string(&path)?;
        assert!(!after.contains("n3w"), "{after}");
        assert_eq!(
            secret::decrypt(&after, passphrase.expose())?.document(),
            edit
        );
        Ok(())
    }

    /// Without the passphrase, or with another one, an encrypted config is
    /// refused before the editor is run.
    #[test]
    fn an_encrypted_config_needs_its_passphrase() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("editlocked.realm.ron");
        let sealed = secret::encrypt(
            "(server: (location: (key: Plaintext(\"0ld\"))))",
            "correct horse",
        )?;
        std::fs::write(&path, &sealed)?;

        // The scripts have no edits, so running the editor would panic.
        let error = edit_file_as(&path, None, &mut Script::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("$S7S_REALM_PASSPHRASE"), "{error}");
        let wrong = Secret::new("battery staple".to_string());
        assert!(edit_file_as(&path, Some(&wrong), &mut Script::default()).is_err());
        assert_eq!(std::fs::read_to_string(&path)?, sealed);
        Ok(())
    }

    /// A config whose secrets are still in plaintext can be encrypted without
    /// changing anything else in it, if the user says so.
    #[test]
    fn an_unchanged_plaintext_config_can_be_encrypted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("editencrypt.realm.ron");
        let passphrase = Secret::new("correct horse".to_string());
        let original = "// mine\n(server: (location: (key: Plaintext(\"0ld\"))))";
        std::fs::write(&path, original)?;

        let mut script = Script::new(&[original], &[false]);
        edit_file_as(&path, Some(&passphrase), &mut script)?;
        assert_eq!(std::fs::read_to_string(&path)?, original);

        let mut script = Script::new(&[original], &[true]);
        edit_file_as(&path, Some(&passphrase), &mut script)?;
        let after = std::fs::read_to_string(&path)?;
        assert!(!secret::has_plaintext(&after), "{after}");
        assert_eq!(
            secret::decrypt(&after, passphrase.expose())?.document(),
            original
        );
        Ok(())
    }
}
