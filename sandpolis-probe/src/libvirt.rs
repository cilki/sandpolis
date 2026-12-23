//! libvirt probe: reaches a device's libvirt daemon so the health subsystem can
//! list and control its virtual machines via [`crate::service`].
//!
//! Everything shells out to `virsh` (precedent: the snapshot store and
//! `qemu-img`), which speaks every libvirt transport — including remote
//! `qemu+ssh://` URIs — without linking the libvirt C library.

#![cfg(feature = "server")]

use crate::config::LibvirtProbeConfig;
use crate::service::{DomainInfo, ServiceState};
use anyhow::{Context, Result, bail};
use tokio::process::Command;

/// The connection URI to hand virsh: the configured URI with the configured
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

async fn run_virsh(config: &LibvirtProbeConfig, args: &[&str]) -> Result<String> {
    let uri = effective_uri(config)?;
    let output = Command::new("virsh")
        .arg("-c")
        .arg(&uri)
        .arg("--quiet")
        .args(args)
        // Domain states are translated otherwise.
        .env("LC_ALL", "C")
        .output()
        .await
        .context("failed to execute virsh (is libvirt installed?)")?;

    if !output.status.success() {
        bail!(
            "virsh {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Parse `virsh list --uuid --name` output into `(uuid, name)` pairs.
///
/// Each line is the UUID followed by the name, which is everything up to the
/// end of the line because a domain name may contain spaces.
fn parse_list(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| line.trim().split_once(' '))
        .map(|(uuid, name)| (uuid.to_string(), name.trim().to_string()))
        .collect()
}

/// All domains the daemon knows, running or not.
pub async fn list(config: &LibvirtProbeConfig) -> Result<Vec<DomainInfo>> {
    // The default table can't be told apart into columns once a name has spaces
    // in it, so the states are asked for separately.
    let output = run_virsh(config, &["list", "--all", "--uuid", "--name"]).await?;
    let mut domains = Vec::new();
    for (uuid, name) in parse_list(&output) {
        // Best-effort; the domain may have gone away since it was listed.
        let status = run_virsh(config, &["domstate", "--domain", &uuid])
            .await
            .ok()
            .map(|state| state.trim().to_string());
        domains.push(DomainInfo {
            name,
            uuid,
            state: match status.as_deref() {
                Some("running") => ServiceState::Running,
                Some("paused") => ServiceState::Paused,
                Some("shut off") => ServiceState::Stopped,
                _ => ServiceState::Other,
            },
            status,
        });
    }
    Ok(domains)
}

// `domain` below is a UUID or a name. It comes from a client, so it's always
// passed as the value of `--domain`, where virsh won't read it as an option.

pub async fn start(config: &LibvirtProbeConfig, domain: &str) -> Result<()> {
    run_virsh(config, &["start", "--domain", domain])
        .await
        .map(|_| ())
}

/// Request a graceful shutdown. The domain may take a while to comply; callers
/// re-list to observe progress.
pub async fn shutdown(config: &LibvirtProbeConfig, domain: &str) -> Result<()> {
    run_virsh(config, &["shutdown", "--domain", domain])
        .await
        .map(|_| ())
}

/// Pull the plug.
pub async fn destroy(config: &LibvirtProbeConfig, domain: &str) -> Result<()> {
    run_virsh(config, &["destroy", "--domain", domain])
        .await
        .map(|_| ())
}

pub async fn reboot(config: &LibvirtProbeConfig, domain: &str) -> Result<()> {
    run_virsh(config, &["reboot", "--domain", domain])
        .await
        .map(|_| ())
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

    #[test]
    fn domain_names_keep_their_spaces() {
        let domains = parse_list(
            "11111111-1111-1111-1111-111111111111 web                           \n\
             22222222-2222-2222-2222-222222222222 Windows 11 Pro\n\n",
        );
        assert_eq!(
            domains,
            [
                ("11111111-1111-1111-1111-111111111111", "web"),
                ("22222222-2222-2222-2222-222222222222", "Windows 11 Pro"),
            ]
            .map(|(uuid, name)| (uuid.to_string(), name.to_string()))
        );
    }
}
