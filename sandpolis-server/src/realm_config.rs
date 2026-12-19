//! The realm config stream: fetch the config of the realm a client is attached
//! to from its global stratum server, and put a changed one in its place.
//!
//! This is what `sandpolis edit` runs on when it isn't given a file. The
//! document crosses the wire as text, so comments and layout survive the round
//! trip, and it is whole: a realm config holds the realm CA's private key and
//! whatever credentials the subsystems keep, which is why the stream is held
//! to more than the usual permission check.
//!
//! - The realm is the connection's, never the request's. A request names no
//!   realm at all, so a user of one realm can't reach the config of another
//!   that the same server happens to serve.
//! - It answers logged-in users only. The permission gate a server puts on a
//!   connection covers clients of a realm that has users, and nothing else:
//!   an agent, another server, or anyone at all in a realm without users would
//!   pass it. Here those are refused outright, so the first user of a realm is
//!   always made on the server itself.
//! - That user needs [`PERMISSION`].
//!
//! The server only stores what it is given. A realm is fixed when the server
//! starts, so a replaced config takes effect at the next start, the same as
//! one edited on the server's disk.

use sandpolis_instance::realm::RealmName;
use serde::{Deserialize, Serialize};

/// What a user must be granted to read or replace a realm config.
pub const PERMISSION: &str = "server:config";

/// Requests from a client to the server holding its realm's config.
#[derive(Serialize, Deserialize)]
pub enum RealmConfigStreamRequest {
    /// Send the realm config as it is on disk.
    Read,

    /// Replace the realm config with `contents`, provided it still reads
    /// `base`. Whoever sends this read `base` first, so a config that changed
    /// in the meantime is never overwritten by accident.
    Write { base: String, contents: String },
}

/// Responses from the server holding the realm's config.
#[derive(Serialize, Deserialize)]
pub enum RealmConfigStreamResponse {
    /// The config of `realm`, in answer to a read.
    Contents { realm: RealmName, contents: String },

    /// The config was replaced. The server applies it at its next start.
    Written,

    /// Nothing was written: the config no longer reads what the write was
    /// based on.
    Conflict,

    /// Nothing was written: the server could not start on the new contents.
    Invalid(String),

    /// The request was not carried out at all, and why.
    Refused(String),
}

// Hand-written so that a message that gets logged can't spill the document,
// which holds the realm CA's private key.
impl std::fmt::Debug for RealmConfigStreamRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read => f.write_str("Read"),
            Self::Write { .. } => f.write_str("Write(<redacted>)"),
        }
    }
}

impl std::fmt::Debug for RealmConfigStreamResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Contents { realm, .. } => write!(f, "Contents({realm}, <redacted>)"),
            Self::Written => f.write_str("Written"),
            Self::Conflict => f.write_str("Conflict"),
            Self::Invalid(reason) => write!(f, "Invalid({reason:?})"),
            Self::Refused(reason) => write!(f, "Refused({reason:?})"),
        }
    }
}

// What a client must be granted to open the stream at all. The responder asks
// for more than this (see the module docs).
inventory::submit! {
    sandpolis_instance::network::stream::StreamPermission::require(
        sandpolis_macros::stream_tag!(RealmConfigStream), PERMISSION)
}

#[cfg(feature = "server")]
pub mod server {
    use super::*;
    use crate::user::UserName;
    use anyhow::Result;
    use sandpolis_instance::network::{RegisterResponders, StreamRegistry, StreamResponder};
    use sandpolis_macros::Stream;
    use std::sync::OnceLock;
    use tokio::sync::mpsc::Sender;

    /// Where realm configs are kept. The server binary supplies it, since the
    /// config's type is assembled from every subsystem and is only known there.
    pub trait RealmConfigStore: Send + Sync + 'static {
        /// The config of `realm` as it is on disk.
        fn read(&self, realm: &RealmName) -> Result<String>;

        /// Put `contents` in place of the config of `realm`.
        fn replace(&self, realm: &RealmName, base: &str, contents: &str) -> Result<Replaced>;
    }

    /// What became of a [`RealmConfigStore::replace`].
    pub enum Replaced {
        /// `contents` is on disk.
        Written,
        /// The config no longer reads `base`, so it was left alone.
        Conflict,
        /// The server could not start on `contents`, so the config was left
        /// alone.
        Invalid(String),
    }

    static STORE: OnceLock<Box<dyn RealmConfigStore>> = OnceLock::new();

    /// Install the store the stream reads and writes. The first caller wins.
    pub fn set_realm_config_store(store: impl RealmConfigStore) {
        let _ = STORE.set(Box::new(store));
    }

    /// Server side of the realm config stream, for one connection.
    #[derive(Stream)]
    pub struct RealmConfigStreamResponder {
        /// The realm the connection's certificate authenticated it into.
        realm: RealmName,

        /// The user the connection logged in as. `None` for every connection
        /// the permission gate doesn't cover, which are all refused.
        user: Option<UserName>,
    }

    impl RealmConfigStreamResponder {
        fn answer(&self, request: RealmConfigStreamRequest) -> RealmConfigStreamResponse {
            let Some(user) = &self.user else {
                return RealmConfigStreamResponse::Refused(format!(
                    "a realm config is only sent to, or taken from, a logged-in user \
                     holding the `{PERMISSION}` permission, and this connection has \
                     none: realm {} has no users, or the peer isn't a client. Edit the \
                     file on the server instead, with `sandpolis edit <PATH>`",
                    self.realm
                ));
            };
            let Some(store) = STORE.get() else {
                return RealmConfigStreamResponse::Refused(
                    "this server keeps no realm configs".into(),
                );
            };

            match request {
                RealmConfigStreamRequest::Read => match store.read(&self.realm) {
                    Ok(contents) => {
                        tracing::info!(realm = %self.realm, %user, "Sent the realm config to a client");
                        RealmConfigStreamResponse::Contents {
                            realm: self.realm.clone(),
                            contents,
                        }
                    }
                    Err(e) => RealmConfigStreamResponse::Refused(format!("{e:#}")),
                },
                RealmConfigStreamRequest::Write { base, contents } => {
                    match store.replace(&self.realm, &base, &contents) {
                        Ok(Replaced::Written) => {
                            tracing::warn!(
                                realm = %self.realm,
                                %user,
                                "Realm config was replaced by a client; restart to apply the changes"
                            );
                            RealmConfigStreamResponse::Written
                        }
                        Ok(Replaced::Conflict) => RealmConfigStreamResponse::Conflict,
                        Ok(Replaced::Invalid(reason)) => RealmConfigStreamResponse::Invalid(reason),
                        Err(e) => RealmConfigStreamResponse::Refused(format!("{e:#}")),
                    }
                }
            }
        }
    }

    impl StreamResponder for RealmConfigStreamResponder {
        type In = RealmConfigStreamRequest;
        type Out = RealmConfigStreamResponse;

        async fn on_message(&self, request: Self::In, sender: Sender<Self::Out>) -> Result<()> {
            sender.send(self.answer(request)).await?;
            Ok(())
        }
    }

    /// Registers [`RealmConfigStreamResponder`] on one connection. Made per
    /// connection rather than collected like the other responders, because
    /// what it answers depends on who is at the other end.
    pub struct RealmConfigResponderRegistration {
        pub realm: RealmName,
        pub user: Option<UserName>,
    }

    impl RegisterResponders for RealmConfigResponderRegistration {
        fn register_responders(&self, registry: &StreamRegistry) {
            let realm = self.realm.clone();
            let user = self.user.clone();
            registry.register_responder(move || RealmConfigStreamResponder {
                realm: realm.clone(),
                user: user.clone(),
            });
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::Mutex;

        /// A store holding one document per realm, in memory.
        struct MemoryStore(Mutex<std::collections::HashMap<RealmName, String>>);

        impl RealmConfigStore for &'static MemoryStore {
            fn read(&self, realm: &RealmName) -> Result<String> {
                self.0
                    .lock()
                    .unwrap()
                    .get(realm)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("realm {realm} has no config file"))
            }

            fn replace(&self, realm: &RealmName, base: &str, contents: &str) -> Result<Replaced> {
                let mut configs = self.0.lock().unwrap();
                let Some(current) = configs.get_mut(realm) else {
                    anyhow::bail!("realm {realm} has no config file");
                };
                if current != base {
                    return Ok(Replaced::Conflict);
                }
                if contents.contains("invalid") {
                    return Ok(Replaced::Invalid("it says invalid".into()));
                }
                *current = contents.to_string();
                Ok(Replaced::Written)
            }
        }

        /// The process-wide store, shared by every test here: each uses a
        /// realm of its own.
        fn store() -> &'static MemoryStore {
            static MEMORY: OnceLock<MemoryStore> = OnceLock::new();
            let store = MEMORY.get_or_init(|| MemoryStore(Default::default()));
            set_realm_config_store(store);
            store
        }

        fn responder(realm: &str, user: Option<&str>) -> RealmConfigStreamResponder {
            RealmConfigStreamResponder {
                realm: realm.parse().unwrap(),
                user: user.map(|user| user.parse().unwrap()),
            }
        }

        fn put(realm: &str, contents: &str) {
            store()
                .0
                .lock()
                .unwrap()
                .insert(realm.parse().unwrap(), contents.to_string());
        }

        fn get(realm: &str) -> String {
            store().0.lock().unwrap()[&realm.parse::<RealmName>().unwrap()].clone()
        }

        /// A connection with no logged-in user gets neither the config nor a
        /// way to replace it: that is every agent, and every client of a realm
        /// without users, which the permission gate lets through.
        #[test]
        fn a_connection_without_a_user_is_refused() {
            put("nouser", "(address: \"a\")");
            let responder = responder("nouser", None);

            let RealmConfigStreamResponse::Refused(reason) =
                responder.answer(RealmConfigStreamRequest::Read)
            else {
                panic!("a read without a user must be refused");
            };
            assert!(reason.contains(PERMISSION), "{reason}");

            assert!(matches!(
                responder.answer(RealmConfigStreamRequest::Write {
                    base: "(address: \"a\")".into(),
                    contents: "(address: \"b\")".into(),
                }),
                RealmConfigStreamResponse::Refused(_)
            ));
            assert_eq!(get("nouser"), "(address: \"a\")");
        }

        /// The config sent is the one of the connection's realm, and a write
        /// lands there too.
        #[test]
        fn a_user_reads_and_replaces_the_config_of_their_realm() {
            put("mine", "(address: \"a\")");
            put("theirs", "(address: \"z\")");
            let responder = responder("mine", Some("admin"));

            let RealmConfigStreamResponse::Contents { realm, contents } =
                responder.answer(RealmConfigStreamRequest::Read)
            else {
                panic!("a user's read is answered");
            };
            assert_eq!(realm, "mine".parse().unwrap());
            assert_eq!(contents, "(address: \"a\")");

            assert!(matches!(
                responder.answer(RealmConfigStreamRequest::Write {
                    base: contents,
                    contents: "(address: \"b\")".into(),
                }),
                RealmConfigStreamResponse::Written
            ));
            assert_eq!(get("mine"), "(address: \"b\")");
            assert_eq!(get("theirs"), "(address: \"z\")");
        }

        /// A write based on contents the config no longer has is a conflict,
        /// and one the server couldn't start on is invalid; neither is written.
        #[test]
        fn a_stale_or_invalid_write_changes_nothing() {
            put("stale", "(address: \"a\")");
            let responder = responder("stale", Some("admin"));

            assert!(matches!(
                responder.answer(RealmConfigStreamRequest::Write {
                    base: "(address: \"earlier\")".into(),
                    contents: "(address: \"b\")".into(),
                }),
                RealmConfigStreamResponse::Conflict
            ));
            assert!(matches!(
                responder.answer(RealmConfigStreamRequest::Write {
                    base: "(address: \"a\")".into(),
                    contents: "invalid".into(),
                }),
                RealmConfigStreamResponse::Invalid(_)
            ));
            assert_eq!(get("stale"), "(address: \"a\")");
        }

        /// A realm the store has no file for is refused with the store's
        /// reason, not answered with an empty document.
        #[test]
        fn a_realm_without_a_file_is_refused() {
            store();
            let RealmConfigStreamResponse::Refused(reason) =
                responder("nofile", Some("admin")).answer(RealmConfigStreamRequest::Read)
            else {
                panic!("there is nothing to send");
            };
            assert!(reason.contains("no config file"), "{reason}");
        }

        /// A logged message never carries the document.
        #[test]
        fn debug_output_leaves_the_document_out() {
            let request = RealmConfigStreamRequest::Write {
                base: "PRIVATE KEY".into(),
                contents: "PRIVATE KEY".into(),
            };
            assert!(!format!("{request:?}").contains("PRIVATE KEY"));

            let response = RealmConfigStreamResponse::Contents {
                realm: "default".parse().unwrap(),
                contents: "PRIVATE KEY".into(),
            };
            assert!(!format!("{response:?}").contains("PRIVATE KEY"));
        }
    }
}

/// Client side of the realm config stream.
#[cfg(feature = "client")]
pub mod client {
    use super::*;
    use anyhow::{Result, bail};
    use sandpolis_instance::network::{InstanceConnection, StreamRequester};
    use sandpolis_macros::Stream;
    use tokio::sync::mpsc::{Sender, UnboundedSender, unbounded_channel};

    /// Hands each response to whoever sent the request.
    #[derive(Stream)]
    pub struct RealmConfigStreamRequester {
        responses: UnboundedSender<RealmConfigStreamResponse>,
    }

    impl StreamRequester for RealmConfigStreamRequester {
        type In = RealmConfigStreamResponse;
        type Out = RealmConfigStreamRequest;

        async fn on_message(&self, response: Self::In, _: Sender<Self::Out>) -> Result<()> {
            let _ = self.responses.send(response);
            Ok(())
        }
    }

    /// How long the server gets to answer. Reading and writing one file is
    /// quick; this only has to outlast a slow link.
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

    /// Send one request to the server at the other end of `connection` and
    /// wait for its answer.
    pub async fn request(
        connection: &InstanceConnection,
        request: RealmConfigStreamRequest,
    ) -> Result<RealmConfigStreamResponse> {
        let (responses, mut answers) = unbounded_channel();
        let (id, _tx) = connection
            .open_stream(RealmConfigStreamRequester { responses }, request)
            .await?;
        let answer = tokio::time::timeout(TIMEOUT, answers.recv()).await;
        connection.close_stream(id);

        match answer {
            Ok(Some(response)) => Ok(response),
            // A server finishes a stream it won't answer, which is how both of
            // these look from here.
            Ok(None) => bail!(
                "the server closed the stream without answering: the logged-in user \
                 lacks the `{PERMISSION}` permission, or the server is too old to \
                 know this command"
            ),
            Err(_) => bail!("timed out waiting for the server"),
        }
    }
}
