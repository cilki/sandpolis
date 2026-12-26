//! Core subsystem registration.
//!
//! The Network, Server and Client subsystems have no crate of their own, so
//! they're registered here. Network's panel says how this client reaches a node;
//! Server contributes the action that opens the login dialog.
//!
//! The Agent subsystem is registered by
//! `sandpolis_agent::client::gui::AgentClientPlugin`, which owns the deploy
//! dialog and the stream behind it — neither of which this crate can reach,
//! since `sandpolis-agent` depends on it rather than the other way around.

use crate::gui::input::LoginDialogState;
use crate::gui::node_panel::PanelTargetExt;
use crate::gui::queries::query_attachments;
use crate::gui::ui::subsystem::{RegisterSubsystemClient, SubsystemClientInfo};
use bevy::prelude::*;
use gesso::ui::bind::bind_text;
use gesso::ui::node_panel::{NodePanel, PanelCtx};
use gesso::ui::theme::Role;
use gesso::ui::widgets::{heading, text};
use sandpolis_instance::network::NetworkManager;
use sandpolis_instance::{InstanceId, InstanceType};

/// The Network subsystem's node panel: how this client reaches the node.
pub struct NetworkPanel {
    pub network: NetworkManager,
}

impl NodePanel for NetworkPanel {
    fn build_summary(&self, ctx: &mut PanelCtx) {
        let Some(instance) = ctx.target.instance() else {
            return;
        };
        // A probe borrows its gateway server's id, so the link described here is
        // the route to the device rather than the device's own connection.
        let via_gateway = ctx.target.sub.is_some();
        let network = self.network.clone();
        let theme = ctx.theme;

        ctx.children(|p| {
            p.spawn((
                text(theme, "", theme.metrics.font_sm, Role::TextMuted),
                bind_text(move || describe_route(&network, instance, via_gateway)),
            ));
        });
    }

    fn build_detail(&self, ctx: &mut PanelCtx) {
        let Some(instance) = ctx.target.instance() else {
            return;
        };
        let via_gateway = ctx.target.sub.is_some();
        let network = self.network.clone();
        let theme = ctx.theme;

        ctx.children(|p| {
            p.spawn(heading(theme, "Connectivity"));
            p.spawn((
                text(theme, "", theme.metrics.font_md, Role::Text),
                bind_text(move || describe_route(&network, instance, via_gateway)),
            ));
            p.spawn(text(
                theme,
                if via_gateway {
                    format!("Gateway: {instance}")
                } else {
                    format!("Instance: {instance}")
                },
                theme.metrics.font_sm,
                Role::TextMuted,
            ));
        });
    }
}

/// [`describe_link`], labelled for whichever kind of node is being shown.
fn describe_route(network: &NetworkManager, instance: InstanceId, via_gateway: bool) -> String {
    let link = describe_link(network, instance);
    if via_gateway {
        format!("Via gateway — {link}")
    } else {
        link
    }
}

/// One line on how `instance` is reached: over a connection of this client's
/// own, or through the server it's attached to.
fn describe_link(network: &NetworkManager, instance: InstanceId) -> String {
    let mut connections = 0usize;
    let mut latency: Option<u32> = None;
    for connection in network.connections.iter() {
        let data = connection.read();
        if data._instance_id == instance || data.remote_instance == Some(instance) {
            connections += 1;
            latency = latency.into_iter().chain(data.latency).min();
        }
    }
    if connections > 0 {
        let mut line = format!(
            "{connections} connection{}",
            if connections == 1 { "" } else { "s" }
        );
        // Unknown until the first keepalive is answered
        if let Some(micros) = latency {
            line.push_str(&format!(", {:.1} ms away", micros as f64 / 1000.0));
        }
        return line;
    }

    // Agents (and servers this client didn't dial) hold no connection to it
    match query_attachments(network)
        .into_iter()
        .find(|(_, attached)| *attached == instance)
    {
        Some((server, _)) => format!("Attached to {server}"),
        None => "Not connected".to_string(),
    }
}

/// Registers the Network and Server subsystems' clients.
pub struct CoreSubsystemsPlugin {
    pub network: NetworkManager,
}

impl Plugin for CoreSubsystemsPlugin {
    fn build(&self, app: &mut App) {
        app.register_subsystem_client(
            SubsystemClientInfo::new("Network", "How instances reach each other")
                .with_panel(NetworkPanel {
                    network: self.network.clone(),
                })
                .with_instance_types(&[
                    InstanceType::Server,
                    InstanceType::Agent,
                    InstanceType::Client,
                ])
                .on_probe_nodes(),
        );
        app.register_subsystem_client(
            SubsystemClientInfo::new("Server", "Server instances in the cluster")
                .with_server_action("Login to server", "toolbar/login.svg", |commands| {
                    commands.queue(|world: &mut World| {
                        if let Some(mut state) = world.get_resource_mut::<LoginDialogState>() {
                            state.show = true;
                        }
                    });
                }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use sandpolis_instance::network::liveness::LivenessData;
    use sandpolis_instance::network::{ConnectionData, NetworkManagerData};
    use sandpolis_instance::{AgentId, ClientId, ServerId, test_db};

    /// A client only ever connects to servers, so what it says about an agent
    /// has to come from the server the agent is attached to.
    #[tokio::test]
    async fn an_agent_is_reached_through_its_server() -> Result<()> {
        let client = InstanceId::from(ClientId::random());
        let server = InstanceId::from(ServerId::random());
        let agent = InstanceId::from(AgentId::random());
        let network =
            NetworkManager::new(test_db!(ConnectionData, LivenessData, NetworkManagerData)).await?;

        network.liveness.push(LivenessData {
            online: true,
            ..LivenessData::observation(server, agent)
        })?;
        // Nobody to vouch for the agent until the server is reached
        assert_eq!(describe_link(&network, agent), "Not connected");

        let mut connection = ConnectionData::scoped(client);
        connection.remote_instance = Some(server);
        connection.latency = Some(1500);
        network.connections.push(connection)?;

        assert_eq!(describe_link(&network, server), "1 connection, 1.5 ms away");
        assert_eq!(
            describe_link(&network, agent),
            format!("Attached to {server}")
        );
        let edges: Vec<_> = crate::gui::queries::query_network_topology(&network)?
            .into_iter()
            .map(|edge| (edge.from, edge.to))
            .collect();
        assert_eq!(edges, vec![(client, server), (server, agent)]);
        Ok(())
    }
}
