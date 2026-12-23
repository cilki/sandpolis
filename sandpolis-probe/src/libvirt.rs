//! libvirt probe: reaches a device's libvirt daemon so the health subsystem can
//! list and control its virtual machines via [`crate::service`].
//!
//! This links the libvirt C library, which speaks every libvirt transport,
//! including remote `qemu+ssh://` URIs (it runs the `ssh` binary for those).

#![cfg(feature = "server")]

use crate::config::LibvirtProbeConfig;
use crate::service::{DomainInfo, ServiceState};
use anyhow::{Context, Result};
use virt::connect::Connect;
use virt::domain::Domain;
use virt::sys;

/// The connection URI to hand libvirt: the configured URI with the configured
/// username and private key folded in, and interactive prompts disabled.
pub fn effective_uri(config: &LibvirtProbeConfig) -> Result<String> {
    let mut uri = url::Url::parse(&config.uri)
        .with_context(|| format!("invalid libvirt URI '{}'", config.uri))?;

    if uri.scheme().contains("+ssh") {
        if let Some(username) = &config.username
            && uri.username().is_empty()
        {
            uri.set_username(username)
                .map_err(|_| anyhow::anyhow!("cannot set username on '{}'", config.uri))?;
        }
        let mut query = uri.query_pairs_mut();
        if let Some(key) = &config.private_key_path {
            query.append_pair("keyfile", key);
        }
        // Fail instead of prompting; nobody is at the server's terminal.
        query.append_pair("no_tty", "1");
        drop(query);
    }

    Ok(uri.to_string())
}

/// Run `f` against a connection of its own.
///
/// libvirt's calls block, for minutes if the host doesn't answer. They get a
/// plain thread rather than `spawn_blocking` because the runtime waits for the
/// latter before the server can exit.
async fn with_connection<T: Send + 'static>(
    config: &LibvirtProbeConfig,
    f: impl FnOnce(&Connect) -> Result<T> + Send + 'static,
) -> Result<T> {
    let uri = effective_uri(config)?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("libvirt".into())
        .spawn(move || {
            // Errors are returned; by default they're printed to stderr as well.
            virt::error::clear_error_callback();
            let result = Connect::open(Some(&uri))
                .context("failed to connect to libvirt")
                .and_then(|mut conn| {
                    let result = f(&conn);
                    // Dropping a `Connect` leaves it open.
                    let _ = conn.close();
                    result
                });
            let _ = tx.send(result);
        })?;
    rx.await.context("libvirt request panicked")?
}

/// The state of a domain, and what libvirt's own tools call it.
fn describe_state(state: sys::virDomainState) -> (ServiceState, &'static str) {
    match state {
        sys::VIR_DOMAIN_RUNNING => (ServiceState::Running, "running"),
        sys::VIR_DOMAIN_BLOCKED => (ServiceState::Other, "idle"),
        sys::VIR_DOMAIN_PAUSED => (ServiceState::Paused, "paused"),
        sys::VIR_DOMAIN_SHUTDOWN => (ServiceState::Other, "in shutdown"),
        sys::VIR_DOMAIN_SHUTOFF => (ServiceState::Stopped, "shut off"),
        sys::VIR_DOMAIN_CRASHED => (ServiceState::Other, "crashed"),
        sys::VIR_DOMAIN_PMSUSPENDED => (ServiceState::Other, "pmsuspended"),
        _ => (ServiceState::Other, "no state"),
    }
}

/// All domains the daemon knows, running or not.
pub async fn list(config: &LibvirtProbeConfig) -> Result<Vec<DomainInfo>> {
    with_connection(config, |conn| {
        conn.list_all_domains(0)
            .context("failed to list domains")?
            .iter()
            .map(|domain| {
                // Best-effort; the domain may have gone away since it was listed.
                let state = domain.get_state().ok().map(|(s, _)| describe_state(s));
                Ok(DomainInfo {
                    name: domain.get_name()?,
                    uuid: domain.get_uuid_string()?,
                    state: state.map_or(ServiceState::Other, |(state, _)| state),
                    status: state.map(|(_, status)| status.to_string()),
                })
            })
            .collect()
    })
    .await
}

/// Run `f` on the domain with the UUID or name `id`.
async fn with_domain<T>(
    config: &LibvirtProbeConfig,
    id: &str,
    f: impl FnOnce(&Domain) -> Result<T, virt::error::Error> + Send + 'static,
) -> Result<()> {
    // The bindings panic on these.
    anyhow::ensure!(!id.contains('\0'), "invalid domain name");
    let id = id.to_string();
    with_connection(config, move |conn| {
        let domain = Domain::lookup_by_uuid_string(conn, &id)
            .or_else(|_| Domain::lookup_by_name(conn, &id))?;
        f(&domain)?;
        Ok(())
    })
    .await
}

pub async fn start(config: &LibvirtProbeConfig, id: &str) -> Result<()> {
    with_domain(config, id, |domain| domain.create())
        .await
        .context("failed to start domain")
}

/// Request a graceful shutdown. The domain may take a while to comply; callers
/// re-list to observe progress.
pub async fn shutdown(config: &LibvirtProbeConfig, id: &str) -> Result<()> {
    with_domain(config, id, |domain| domain.shutdown())
        .await
        .context("failed to shut down domain")
}

/// Pull the plug.
pub async fn destroy(config: &LibvirtProbeConfig, id: &str) -> Result<()> {
    with_domain(config, id, |domain| domain.destroy())
        .await
        .context("failed to power off domain")
}

pub async fn reboot(config: &LibvirtProbeConfig, id: &str) -> Result<()> {
    with_domain(config, id, |domain| domain.reboot(0))
        .await
        .context("failed to reboot domain")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(uri: &str, username: Option<&str>, key: Option<&str>) -> LibvirtProbeConfig {
        LibvirtProbeConfig {
            uri: uri.to_string(),
            username: username.map(String::from),
            private_key_path: key.map(String::from),
        }
    }

    #[test]
    fn effective_uri_passes_local_through() {
        assert_eq!(
            effective_uri(&config("test:///default", None, None)).unwrap(),
            "test:///default"
        );
        assert_eq!(
            effective_uri(&config("qemu:///system", Some("admin"), None)).unwrap(),
            "qemu:///system"
        );
    }

    #[test]
    fn effective_uri_decorates_ssh() {
        let uri = effective_uri(&config(
            "qemu+ssh://host/system",
            Some("admin"),
            Some("/keys/id_ed25519"),
        ))
        .unwrap();
        assert!(uri.starts_with("qemu+ssh://admin@host/system?"));
        assert!(uri.contains("keyfile=%2Fkeys%2Fid_ed25519"));
        assert!(uri.contains("no_tty=1"));
    }

    #[test]
    fn effective_uri_keeps_existing_username() {
        let uri =
            effective_uri(&config("qemu+ssh://root@host/system", Some("admin"), None)).unwrap();
        assert!(uri.starts_with("qemu+ssh://root@host/system"));
    }

    /// libvirt's mock hypervisor, holding three running domains. It runs inside
    /// the library, and starts over with every connection.
    fn mock_hypervisor() -> (tempfile::TempDir, LibvirtProbeConfig) {
        let domains: String = [("web", 1), ("Windows 11 Pro", 2), ("1", 3)]
            .map(|(name, n)| {
                format!(
                    "<domain type='test'><name>{name}</name><uuid>{}</uuid>\
                     <memory>1024</memory><os><type>hvm</type></os></domain>",
                    uuid(n)
                )
            })
            .concat();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.xml");
        std::fs::write(&path, format!("<node>{domains}</node>")).unwrap();
        let config = config(&format!("test://{}", path.display()), None, None);
        (dir, config)
    }

    fn uuid(n: u8) -> String {
        "11111111-1111-1111-1111-111111111111".replace('1', &n.to_string())
    }

    #[tokio::test]
    async fn lists_domains() {
        let (_dir, config) = mock_hypervisor();
        let mut domains = list(&config).await.unwrap();
        domains.sort_by(|a, b| a.uuid.cmp(&b.uuid));

        let found: Vec<_> = domains
            .iter()
            .map(|d| (d.name.as_str(), d.uuid.clone()))
            .collect();
        assert_eq!(
            found,
            [
                ("web", uuid(1)),
                ("Windows 11 Pro", uuid(2)),
                ("1", uuid(3))
            ]
        );
        for domain in domains {
            assert_eq!(domain.state, ServiceState::Running);
            assert_eq!(domain.status.as_deref(), Some("running"));
        }
    }

    #[tokio::test]
    async fn domains_are_addressed_by_uuid_or_name() {
        let (_dir, config) = mock_hypervisor();
        for (id, name) in [
            (uuid(2).as_str(), "Windows 11 Pro"),
            ("Windows 11 Pro", "Windows 11 Pro"),
            // A name, not the domain whose id is 1.
            ("1", "1"),
        ] {
            with_domain(&config, id, move |domain| {
                assert_eq!(domain.get_name()?, name);
                domain.destroy()?;
                assert_eq!(domain.get_state()?.0, sys::VIR_DOMAIN_SHUTOFF);
                domain.create()
            })
            .await
            .unwrap();
        }

        for id in ["Windows", "", "web\0"] {
            assert!(destroy(&config, id).await.is_err(), "{id:?}");
        }
    }
}
