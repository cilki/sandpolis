//! The device-management stream: register/delete/list managed devices.
//!
//! A client opens one [`DeviceMgmtRequester`] to the server and `Subscribe`s; the
//! server's [`DeviceMgmtResponder`] answers with the current device list and then
//! streams the full list again whenever it changes. `Register`/`Delete` requests
//! (sent on short-lived streams) mutate the server's [`REGISTERED_DEVICES`],
//! persist them to the realm config, and broadcast the new list to all subscribers.
//!
//! The list is kept by the global stratum server. A local stratum server follows
//! the part of it that is on its own network ([`follow_gateway_devices`]), which
//! is what lets it answer the requests clients address to a device's gateway. The
//! devices come with their credentials, so it holds them in memory only.

use crate::RegisteredDevice;
use crate::config::DeviceConfig;
use sandpolis_instance::InstanceId;
use sandpolis_server::ServerUrl;
use serde::{Deserialize, Serialize};

/// Requests from a client to the server's device manager.
#[derive(Serialize, Deserialize, Debug)]
pub enum DeviceMgmtRequest {
    /// Begin receiving the device list (snapshot + updates).
    Subscribe,
    /// Begin receiving the devices that `gateway` reaches (snapshot + updates).
    /// Sent by a local stratum server for itself.
    SubscribeGateway { gateway: InstanceId },
    /// Register a new device associated with the server at `server`.
    Register {
        server: ServerUrl,
        device: DeviceConfig,
    },
    /// Delete the device with this id.
    Delete { id: crate::ProbeId },
}

/// Responses from the server's device manager.
#[derive(Serialize, Deserialize, Debug)]
pub enum DeviceMgmtResponse {
    /// The current full device list.
    List(Vec<RegisteredDevice>),
    /// An operation failed.
    Error(String),
}

#[cfg(feature = "server")]
mod server {
    use super::*;
    use crate::REGISTERED_DEVICES;
    use anyhow::Result;
    use sandpolis_instance::network::{
        NetworkManager, RegisterResponders, ResponderRegistration, StreamRegistry, StreamRequester,
        StreamResponder,
    };
    use sandpolis_macros::Stream;
    use std::collections::HashSet;
    use std::sync::{LazyLock, RwLock, Weak};
    use tokio::sync::broadcast;
    use tokio::sync::mpsc::Sender;

    /// Broadcasts the full device list to every active subscriber whenever it
    /// changes.
    static DEVICE_BROADCAST: LazyLock<broadcast::Sender<Vec<RegisteredDevice>>> =
        LazyLock::new(|| broadcast::channel(16).0);

    /// Snapshot the current device list.
    fn snapshot() -> Vec<RegisteredDevice> {
        REGISTERED_DEVICES.read().unwrap().clone()
    }

    /// Persist the current list and notify subscribers.
    fn commit() {
        let devices = snapshot();
        crate::persist_devices(&devices);
        let _ = DEVICE_BROADCAST.send(devices);
    }

    /// The local stratum servers devices can be reached through, by the address
    /// their devices carry in the realm config.
    static LOCAL_GATEWAYS: RwLock<Vec<(ServerUrl, InstanceId)>> = RwLock::new(Vec::new());

    /// The server that reaches a device registered under `server`: a local
    /// stratum server if one goes by that address, else this one. `None` before
    /// this server's own id is known.
    fn gateway_of(server: &ServerUrl) -> Option<InstanceId> {
        LOCAL_GATEWAYS
            .read()
            .unwrap()
            .iter()
            .find(|(url, _)| url == server)
            .map(|(_, instance)| *instance)
            .or_else(crate::gateway)
    }

    /// Record that `instance` is the local stratum server at `server`, which
    /// makes it the gateway of every device registered under that address. A
    /// realm config names servers by address only, so devices loaded from one
    /// are this server's until this says otherwise.
    pub fn set_gateway(server: ServerUrl, instance: InstanceId) {
        let mut moved = false;
        for registered in REGISTERED_DEVICES.write().unwrap().iter_mut() {
            if registered.device.server.as_ref() == Some(&server) && registered.gateway != instance
            {
                registered.gateway = instance;
                moved = true;
            }
        }

        {
            let mut gateways = LOCAL_GATEWAYS.write().unwrap();
            gateways.retain(|(url, _)| *url != server);
            gateways.push((server, instance));
        }

        // Gateways aren't persisted, so there is nothing to write.
        if moved {
            let _ = DEVICE_BROADCAST.send(snapshot());
        }
    }

    /// Register devices discovered on the network of the server `gateway`,
    /// skipping any address already registered there (whether hand-authored or
    /// previously discovered). Two servers' networks may well use the same
    /// addresses, so a device elsewhere with the same one is another device.
    /// Returns how many were newly added. Persists and broadcasts exactly like a
    /// manual [`Register`](DeviceMgmtRequest::Register).
    pub fn add_discovered(gateway: InstanceId, discovered: Vec<DeviceConfig>) -> usize {
        let mut added = 0;
        {
            let mut devices = REGISTERED_DEVICES.write().unwrap();
            for device in discovered {
                if devices
                    .iter()
                    .any(|d| d.gateway == gateway && d.device.ip == device.ip)
                {
                    continue;
                }
                devices.push(RegisteredDevice {
                    id: crate::ProbeId::random(),
                    gateway,
                    device,
                });
                added += 1;
            }
        }

        if added > 0 {
            commit();
        }
        added
    }

    /// Drop the connections kept open to devices that are no longer registered.
    async fn release_unregistered() {
        let registered: HashSet<u64> = snapshot().iter().map(|d| d.id.body()).collect();
        crate::filesystem::retain(|id| registered.contains(&id)).await;
        crate::service::retain(|id| registered.contains(&id)).await;
    }

    /// Send the device list to `sender`, now and whenever it changes, for as long
    /// as somebody is listening. With a `gateway`, only the devices it reaches.
    async fn follow(sender: Sender<DeviceMgmtResponse>, gateway: Option<InstanceId>) {
        // Before the snapshot, so a change made in between isn't missed.
        let mut changes = DEVICE_BROADCAST.subscribe();
        let mut devices = snapshot();
        loop {
            devices.retain(|d| gateway.is_none_or(|gateway| d.gateway == gateway));
            if sender
                .send(DeviceMgmtResponse::List(devices))
                .await
                .is_err()
            {
                return;
            }
            devices = match changes.recv().await {
                Ok(devices) => devices,
                // Dropped messages: resend the current snapshot.
                Err(broadcast::error::RecvError::Lagged(_)) => snapshot(),
                Err(broadcast::error::RecvError::Closed) => return,
            };
        }
    }

    /// A local stratum server's end of the management stream: what the global
    /// stratum server sends is everything this server has to serve. (Named after
    /// the stream, because the name is the wire tag.)
    #[derive(Stream)]
    struct DeviceMgmtRequester;

    impl StreamRequester for DeviceMgmtRequester {
        type In = DeviceMgmtResponse;
        type Out = DeviceMgmtRequest;

        async fn on_message(&self, response: Self::In, _: Sender<Self::Out>) -> Result<()> {
            match response {
                DeviceMgmtResponse::List(devices) => {
                    tracing::debug!(count = devices.len(), "Received this server's devices");
                    *REGISTERED_DEVICES.write().unwrap() = devices.clone();
                    let _ = DEVICE_BROADCAST.send(devices);
                    release_unregistered().await;
                }
                DeviceMgmtResponse::Error(e) => {
                    tracing::warn!(error = %e, "Device management error");
                }
            }
            Ok(())
        }
    }

    /// Keep [`REGISTERED_DEVICES`] on the local stratum server `instance` equal to
    /// the devices it is the gateway of, for as long as the server runs. While
    /// the global stratum server is away, it keeps the ones it has.
    pub async fn follow_gateway_devices(network: NetworkManager, instance: InstanceId) {
        let mut upstream = network.relay.upstream();
        loop {
            let link = upstream
                .borrow_and_update()
                .as_ref()
                .and_then(Weak::upgrade);
            if let Some(link) = link
                && let Err(e) = link
                    .open_stream(
                        DeviceMgmtRequester,
                        DeviceMgmtRequest::SubscribeGateway { gateway: instance },
                    )
                    .await
            {
                tracing::warn!(error = %e, "Failed to ask for this server's devices");
            }

            // The subscription lasts as long as the link, and each new link is
            // announced here.
            if upstream.changed().await.is_err() {
                return;
            }
        }
    }

    /// Server side of the management stream.
    #[derive(Stream, Default)]
    pub struct DeviceMgmtResponder;

    impl StreamResponder for DeviceMgmtResponder {
        type In = DeviceMgmtRequest;
        type Out = DeviceMgmtResponse;

        async fn on_message(&self, request: Self::In, sender: Sender<Self::Out>) -> Result<()> {
            match request {
                DeviceMgmtRequest::Subscribe => {
                    tokio::spawn(follow(sender, None));
                }
                DeviceMgmtRequest::SubscribeGateway { gateway } => {
                    tokio::spawn(follow(sender, Some(gateway)));
                }
                DeviceMgmtRequest::Register { server, mut device } => {
                    // Record which server this probe is associated with so the
                    // global-stratum config persists the ownership.
                    let gateway = gateway_of(&server);
                    device.server = Some(server);
                    if let Some(gateway) = gateway {
                        REGISTERED_DEVICES.write().unwrap().push(RegisteredDevice {
                            id: crate::ProbeId::random(),
                            gateway,
                            device,
                        });
                        commit();
                    } else {
                        tracing::warn!(
                            "Ignoring a device registration before this server's id is known"
                        );
                    }
                }
                DeviceMgmtRequest::Delete { id } => {
                    {
                        let mut devices = REGISTERED_DEVICES.write().unwrap();
                        devices.retain(|d| d.id != id);
                    }
                    commit();
                    release_unregistered().await;
                }
            }
            Ok(())
        }
    }

    /// Registers [`DeviceMgmtResponder`] on each connection.
    pub struct DeviceMgmtResponderRegistration;

    impl RegisterResponders for DeviceMgmtResponderRegistration {
        fn register_responders(&self, registry: &StreamRegistry) {
            registry.register_responder(DeviceMgmtResponder::default);
        }
    }

    inventory::submit!(ResponderRegistration(&DeviceMgmtResponderRegistration));

    #[cfg(test)]
    mod tests {
        use super::*;
        use sandpolis_instance::InstanceType;

        /// The gateways of the registered devices with address `ip`, in the
        /// order they were registered. The list is process-wide, so each test
        /// uses addresses of its own.
        fn gateways(ip: &str) -> Vec<InstanceId> {
            let ip: std::net::IpAddr = ip.parse().unwrap();
            snapshot()
                .iter()
                .filter(|d| d.device.ip == ip)
                .map(|d| d.gateway)
                .collect()
        }

        fn device(ip: &str, server: &str) -> DeviceConfig {
            DeviceConfig {
                ip: ip.parse().unwrap(),
                server: Some(server.parse().unwrap()),
                ..Default::default()
            }
        }

        /// The same address on two servers' networks is two devices, and on one
        /// server's network it is one however often it is found.
        #[test]
        fn an_address_is_registered_once_per_network() {
            let site = "site-a.example.com:8768/default";
            let (gs, ls) = (
                InstanceId::random(InstanceType::Server),
                InstanceId::random(InstanceType::Server),
            );
            let found = || vec![device("192.0.2.1", site)];

            assert_eq!(add_discovered(gs, found()), 1);
            assert_eq!(add_discovered(ls, found()), 1);
            assert_eq!(add_discovered(ls, found()), 0);
            assert_eq!(gateways("192.0.2.1"), [gs, ls]);
        }

        /// After a restart every device from the realm config starts out as
        /// this server's. Learning who goes by its address puts it back, so the
        /// next report of it isn't taken for a new device.
        #[test]
        fn a_device_finds_its_gateway_by_address() {
            let (site, other) = (
                "site-b.example.com:8768/default",
                "gs-b.example.com:8768/default",
            );
            let (gs, ls) = (
                InstanceId::random(InstanceType::Server),
                InstanceId::random(InstanceType::Server),
            );
            add_discovered(gs, vec![device("192.0.2.2", site), device("192.0.2.3", other)]);

            set_gateway(site.parse().unwrap(), ls);
            assert_eq!(gateways("192.0.2.2"), [ls]);
            assert_eq!(gateways("192.0.2.3"), [gs]);
            assert_eq!(gateway_of(&site.parse().unwrap()), Some(ls));
            assert_eq!(add_discovered(ls, vec![device("192.0.2.2", site)]), 0);
        }

        /// A local stratum server is sent the devices it is the gateway of, with
        /// their credentials, and nobody else's. One that turns out to be on its
        /// network later follows.
        #[tokio::test]
        async fn a_gateway_receives_only_its_own_devices() {
            let (site, other) = (
                "site-c.example.com:8768/default",
                "gs-c.example.com:8768/default",
            );
            let (gs, ls) = (
                InstanceId::random(InstanceType::Server),
                InstanceId::random(InstanceType::Server),
            );
            let mut camera = device("192.0.2.4", site);
            camera.vnc = Some(crate::config::VncProbeConfig {
                password: Some(roniker::Secret::new("hunter2".into())),
                ..Default::default()
            });
            add_discovered(ls, vec![camera.clone()]);
            add_discovered(gs, vec![device("192.0.2.5", other)]);

            let (tx, mut rx) = tokio::sync::mpsc::channel(32);
            DeviceMgmtResponder
                .on_message(DeviceMgmtRequest::SubscribeGateway { gateway: ls }, tx)
                .await
                .unwrap();
            // Through the encoding they travel in, which has to keep secrets.
            let mut next = async || {
                let response = rx.recv().await.expect("the subscription is open");
                let bytes = serde_cbor::to_vec(&response).unwrap();
                match serde_cbor::from_slice(&bytes).unwrap() {
                    DeviceMgmtResponse::List(devices) => {
                        devices.into_iter().map(|d| d.device).collect::<Vec<_>>()
                    }
                    DeviceMgmtResponse::Error(e) => panic!("{e}"),
                }
            };
            assert_eq!(next().await, [camera.clone()]);

            // The other tests change the list too, so skip what they cause.
            set_gateway(other.parse().unwrap(), ls);
            let moved = device("192.0.2.5", other);
            loop {
                let devices = next().await;
                if devices.len() > 1 {
                    assert_eq!(devices, [camera, moved]);
                    break;
                }
            }
        }
    }
}

#[cfg(feature = "client")]
mod client {
    use super::*;
    use crate::REGISTERED_DEVICES;
    use anyhow::Result;
    use sandpolis_instance::network::InstanceConnection;
    use sandpolis_instance::network::StreamRequester;
    use sandpolis_instance::network::stream::StreamMessage;
    use sandpolis_macros::Stream;
    use std::sync::Arc;
    use tokio::sync::mpsc::Sender;

    /// Client side of the management stream: applies received device lists into
    /// the local [`REGISTERED_DEVICES`].
    #[derive(Stream, Default)]
    pub struct DeviceMgmtRequester;

    impl StreamRequester for DeviceMgmtRequester {
        type In = DeviceMgmtResponse;
        type Out = DeviceMgmtRequest;

        async fn on_message(&self, response: Self::In, _: Sender<Self::Out>) -> Result<()> {
            match response {
                DeviceMgmtResponse::List(list) => {
                    *REGISTERED_DEVICES.write().unwrap() = list;
                }
                DeviceMgmtResponse::Error(e) => {
                    tracing::warn!(error = %e, "Device management error");
                }
            }
            Ok(())
        }
    }

    /// Open a long-lived subscription so [`REGISTERED_DEVICES`] tracks the server.
    /// The returned stream stays registered (and receiving updates) even after the
    /// outbound sender is dropped, so we only need to send the initial request.
    pub fn subscribe(conn: Arc<InstanceConnection>) {
        sandpolis_client::sync::spawn(async move {
            let (id, tx) = conn.register_stream(DeviceMgmtRequester);
            let payload = match serde_cbor::to_vec(&DeviceMgmtRequest::Subscribe) {
                Ok(p) => p,
                Err(_) => return,
            };
            let _ = tx.send(StreamMessage::local(id, payload)).await;
        });
    }

    /// Send a one-shot management request (Register/Delete) to the server.
    fn send_request(conn: Arc<InstanceConnection>, request: DeviceMgmtRequest) {
        sandpolis_client::sync::spawn(async move {
            let (id, tx) = conn.register_stream(DeviceMgmtRequester);
            let payload = match serde_cbor::to_vec(&request) {
                Ok(p) => p,
                Err(_) => return,
            };
            let _ = tx.send(StreamMessage::local(id, payload)).await;
            conn.close_stream(id);
        });
    }

    /// Register a new device associated with the server at `server`.
    pub fn register_device(conn: Arc<InstanceConnection>, server: ServerUrl, device: DeviceConfig) {
        send_request(conn, DeviceMgmtRequest::Register { server, device });
    }

    /// Delete the device with `id`.
    pub fn delete_device(conn: Arc<InstanceConnection>, id: crate::ProbeId) {
        send_request(conn, DeviceMgmtRequest::Delete { id });
    }

    /// A requester that hands each response to a caller-owned channel instead
    /// of [`REGISTERED_DEVICES`]; this is what the CLI waits on. In its own
    /// module because it must be named after the stream (the name is the wire
    /// tag) and the list-folding requester already claims that name here.
    mod once {
        use super::*;

        #[derive(Stream)]
        pub struct DeviceMgmtRequester {
            pub tx: tokio::sync::mpsc::UnboundedSender<DeviceMgmtResponse>,
        }

        impl StreamRequester for DeviceMgmtRequester {
            type In = DeviceMgmtResponse;
            type Out = DeviceMgmtRequest;

            async fn on_message(&self, response: Self::In, _: Sender<Self::Out>) -> Result<()> {
                let _ = self.tx.send(response);
                Ok(())
            }
        }
    }

    /// Fetch the server's current device list once: subscribe, take the
    /// snapshot the server answers with, and close the subscription.
    pub async fn list_once(
        conn: Arc<InstanceConnection>,
        timeout: std::time::Duration,
    ) -> Result<Vec<RegisteredDevice>> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (id, stream_tx) = conn.register_stream(once::DeviceMgmtRequester { tx });
        let payload = serde_cbor::to_vec(&DeviceMgmtRequest::Subscribe)?;
        stream_tx.send(StreamMessage::local(id, payload)).await?;
        let response = tokio::time::timeout(timeout, rx.recv()).await;
        conn.close_stream(id);
        match response
            .map_err(|_| anyhow::anyhow!("timed out waiting for the server"))?
            .ok_or_else(|| anyhow::anyhow!("stream closed without a response"))?
        {
            DeviceMgmtResponse::List(devices) => Ok(devices),
            DeviceMgmtResponse::Error(e) => Err(anyhow::anyhow!(e)),
        }
    }
}

#[cfg(feature = "server")]
pub use server::{add_discovered, follow_gateway_devices, set_gateway};

#[cfg(feature = "client")]
pub use client::{DeviceMgmtRequester, delete_device, list_once, register_device, subscribe};
