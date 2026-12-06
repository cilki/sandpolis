use crate::gui::node::node_id;
use crate::gui::queries;
use bevy::prelude::*;
use gesso::link::Link;
use sandpolis_instance::InstanceId;
use sandpolis_instance::LayerName;

/// Component representing an edge between two nodes
///
/// This is the half of an edge that knows about instances and subsystems. gesso
/// draws the [`Link`] spawned alongside it, so always spawn one with [`edge`].
#[derive(Component)]
pub struct Edge {
    pub from: InstanceId,
    pub to: InstanceId,
    /// The subsystem that drew the edge, which decides its color.
    pub subsystem: LayerName,
}

/// Component for edge labels (network stats, etc.)
#[derive(Component)]
pub struct EdgeLabel {
    pub edge_entity: Entity,
    pub text: String,
}

/// Everything an edge needs: the [`Edge`] itself and the [`Link`] gesso draws.
pub fn edge(from: InstanceId, to: InstanceId, subsystem: LayerName) -> impl Bundle {
    (
        Link {
            from: node_id(from),
            to: node_id(to),
            color: edge_color(&subsystem),
        },
        Edge {
            from,
            to,
            subsystem,
        },
    )
}

/// Color based on the subsystem that drew the edge
fn edge_color(subsystem: &LayerName) -> Color {
    match subsystem.name() {
        "Network" => Color::srgb(0.3, 0.8, 1.0),    // Cyan
        "Filesystem" => Color::srgb(0.3, 1.0, 0.3), // Green
        "Desktop" => Color::srgb(1.0, 0.5, 0.3),    // Orange
        "Snapshot" => Color::srgb(0.3, 0.9, 0.8),   // Teal
        _ => Color::srgb(0.6, 0.6, 0.6),            // Gray
    }
}

/// Whether the network edges need rebuilding from the topology. Starts set, so
/// the first pass draws them.
#[derive(Resource)]
pub struct NetworkEdgesDirty(pub bool);

impl Default for NetworkEdgesDirty {
    fn default() -> Self {
        Self(true)
    }
}

/// Rebuild the network edges from the topology in the database whenever it
/// changes. Edges other subsystems draw are left alone.
pub fn update_network_edges(
    mut commands: Commands,
    mut dirty: ResMut<NetworkEdgesDirty>,
    edge_query: Query<(Entity, &Edge)>,
    network_manager: Res<sandpolis_instance::network::NetworkManager>,
) {
    if !dirty.0 {
        return;
    }
    dirty.0 = false;

    for (entity, edge) in edge_query.iter() {
        if edge.subsystem.name() == "Network" {
            commands.entity(entity).despawn();
        }
    }

    if let Ok(network_edges) = queries::query_network_topology(&network_manager) {
        for net_edge in network_edges {
            commands.spawn(edge(net_edge.from, net_edge.to, LayerName::from("Network")));
        }
    }
}
