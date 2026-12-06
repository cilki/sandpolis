//! What the client knows about each subsystem.
//!
//! Subsystems register themselves with
//! [`RegisterSubsystemClient::register_subsystem_client`] from their client
//! plugin. The [`SubsystemRegistry`] resource then drives the node panels: every
//! node's panel has one tab per subsystem whose panel [applies](applies) to it,
//! and server nodes carry the actions every subsystem registered.

use bevy::prelude::*;
use gesso::ui::node_panel::{NodePanel, PanelTarget};
use sandpolis_instance::{InstanceType, LayerName};
use std::sync::Arc;

/// The order tabs appear in a node's panel. A collapsed panel shows the first
/// tab's summary, so the subsystems that say the most about a node at a glance
/// come first. The server actions tab ([`SERVER_TAB`]) leads on server nodes.
pub const TAB_ORDER: &[&str] = &[
    SERVER_TAB,
    "Probe",
    "Account",
    "Inventory",
    "Health",
    "Shell",
    "Desktop",
    "Filesystem",
    "Snapshot",
    "Tunnel",
    "Network",
    "Instance",
];

/// The tab on server nodes holding every subsystem's [`ServerAction`]s.
pub const SERVER_TAB: &str = "Server";

/// A subsystem's position in [`TAB_ORDER`]. Subsystems missing from it sort
/// last, in registration order.
pub fn tab_rank(name: &LayerName) -> usize {
    TAB_ORDER
        .iter()
        .position(|tab| *tab == name.name())
        .unwrap_or(TAB_ORDER.len())
}

/// SVG asset path (relative to the asset root) for a subsystem's icon.
pub fn subsystem_icon_path(name: &LayerName) -> &'static str {
    match name.name() {
        "Account" => "layer/Account.svg",
        "Audit" => "layer/Audit.svg",
        "Desktop" => "layer/Desktop.svg",
        "Filesystem" => "layer/Filesystem.svg",
        "Health" => "layer/Health.svg",
        "Inventory" => "layer/Inventory.svg",
        "Probe" => "layer/Probe.svg",
        "Shell" => "layer/Shell.svg",
        "Snapshot" => "layer/Snapshot.svg",
        "Tunnel" => "layer/Tunnel.svg",
        // Network and the instance-type subsystems share the network icon.
        _ => "layer/Network.svg",
    }
}

/// Callback run when a server action is clicked. It receives `Commands` so it
/// can queue work (e.g. open a dialog) without the registry needing to know any
/// subsystem-specific resource types.
pub type ActionCallback = Arc<dyn Fn(&mut Commands) + Send + Sync>;

/// Predicate deciding whether an action is currently enabled. It reads the
/// `World` (e.g. a subsystem-specific resource) so the registry needs no
/// knowledge of subsystem-specific types. Evaluated every frame while shown.
pub type ActionEnabledFn = Arc<dyn Fn(&World) -> bool + Send + Sync>;

/// A button on the server nodes' actions tab.
#[derive(Clone)]
pub struct ServerAction {
    /// The button's label.
    pub label: &'static str,
    /// SVG icon path under the icon asset root (e.g. `"toolbar/login.svg"`).
    pub icon: &'static str,
    /// Invoked when the button is clicked.
    pub on_click: ActionCallback,
    /// Whether the button is currently enabled. Disabled buttons are dimmed and
    /// ignore clicks. Defaults to always-enabled.
    pub enabled: ActionEnabledFn,
}

/// Everything the client needs to know about a subsystem, registered by its
/// client plugin.
#[derive(Clone)]
pub struct SubsystemClientInfo {
    /// The subsystem this describes.
    pub name: LayerName,
    /// One-line description, shown as the tab's tooltip.
    pub description: &'static str,
    /// Which instance types the subsystem's tab appears on.
    pub instance_types: &'static [InstanceType],
    /// Which probe nodes the subsystem's tab appears on, named by
    /// `ProbeType::display_name()` (e.g. `"SSH"`, `"VNC"`). `None` means none,
    /// and an empty list means every probe. Kept as strings so this crate
    /// needn't depend on the probe subsystem.
    pub probe_protocols: Option<&'static [&'static str]>,
    /// Whether the subsystem's tab appears on account nodes.
    pub account_nodes: bool,
    /// The subsystem's node panel, which becomes its tab. Subsystems without
    /// one get no tab.
    pub panel: Option<Arc<dyn NodePanel>>,
    /// Buttons added to the server nodes' actions tab.
    pub server_actions: Vec<ServerAction>,
}

impl SubsystemClientInfo {
    /// Create an info for `name` with sensible defaults (a tab on servers and
    /// agents once given a panel, none on probes or accounts).
    pub fn new(name: impl Into<LayerName>, description: &'static str) -> Self {
        Self {
            name: name.into(),
            description,
            instance_types: &[InstanceType::Server, InstanceType::Agent],
            probe_protocols: None,
            account_nodes: false,
            panel: None,
            server_actions: Vec::new(),
        }
    }

    /// Attach a node panel.
    pub fn with_panel(mut self, panel: impl NodePanel) -> Self {
        self.panel = Some(Arc::new(panel));
        self
    }

    /// Add a button to the server nodes' actions tab.
    pub fn with_server_action(
        mut self,
        label: &'static str,
        icon: &'static str,
        on_click: impl Fn(&mut Commands) + Send + Sync + 'static,
    ) -> Self {
        self.server_actions.push(ServerAction {
            label,
            icon,
            on_click: Arc::new(on_click),
            enabled: Arc::new(|_| true),
        });
        self
    }

    /// Add a "Services" action opening the shared services panel for this
    /// subsystem.
    ///
    /// Gated on the subsystem actually having services, so it dims until some
    /// instance reports one — a subsystem whose services are all switched off
    /// in config never lights it up at all.
    pub fn with_services(mut self) -> Self {
        let open = self.name.clone();
        let gate = self.name.clone();
        // The actions tab lists every subsystem's buttons together, so this one
        // has to say whose services it opens.
        let label: &'static str = format!("{} services", self.name).leak();
        self.server_actions.push(ServerAction {
            label,
            icon: "toolbar/services.svg",
            on_click: Arc::new(move |commands: &mut Commands| {
                crate::gui::services_panel::open(open.clone(), commands)
            }),
            enabled: Arc::new(move |_| crate::gui::services_panel::has_services(&gate)),
        });
        self
    }

    /// Override which instance types the tab appears on.
    pub fn with_instance_types(mut self, types: &'static [InstanceType]) -> Self {
        self.instance_types = types;
        self
    }

    /// Show the tab on every probe node.
    pub fn on_probe_nodes(mut self) -> Self {
        self.probe_protocols = Some(&[]);
        self
    }

    /// Show the tab only on the probe nodes exposing one of `protocols`, named
    /// by `ProbeType::display_name()`.
    pub fn on_probe_nodes_for(mut self, protocols: &'static [&'static str]) -> Self {
        self.probe_protocols = Some(protocols);
        self
    }

    /// Show the tab on account nodes.
    pub fn on_account_nodes(mut self) -> Self {
        self.account_nodes = true;
        self
    }
}

/// Resolves a probe node's device (its `SubNode` key) to the protocols it
/// exposes, named by `ProbeType::display_name()`. Installed by the probe
/// subsystem, the only one that can read devices.
pub type ProbeProtocolsFn = Arc<dyn Fn(u64) -> Vec<&'static str> + Send + Sync>;

/// The installed [`ProbeProtocolsFn`], if the probe subsystem is in this build.
#[derive(Resource, Default, Clone)]
pub struct ProbeProtocols(pub Option<ProbeProtocolsFn>);

/// Whether `info`'s tab belongs on the node `target` describes.
///
/// The kind of node is read off the target's shape: an instance node has an
/// instance id and no sub key, a probe device borrows its gateway's id and adds
/// the device's as the sub key, and an account node has only the sub key.
pub fn applies(
    info: &SubsystemClientInfo,
    target: PanelTarget,
    probe_protocols: &dyn Fn(u64) -> Vec<&'static str>,
) -> bool {
    let instance = target.node.and_then(crate::gui::node::instance_id);
    match (instance, target.sub) {
        (Some(instance), None) => info
            .instance_types
            .iter()
            .any(|instance_type| instance.is_type(*instance_type)),
        (Some(_), Some(device)) => match info.probe_protocols {
            None => false,
            Some([]) => true,
            Some(allowed) => probe_protocols(device)
                .iter()
                .any(|protocol| allowed.contains(protocol)),
        },
        (None, Some(_)) => info.account_nodes,
        (None, None) => false,
    }
}

/// Registry of every subsystem's client info. Populated at app build time by
/// each subsystem's client plugin via [`RegisterSubsystemClient`], and kept in
/// [`TAB_ORDER`] so consumers needn't sort it themselves.
#[derive(Resource, Default)]
pub struct SubsystemRegistry {
    subsystems: Vec<SubsystemClientInfo>,
}

impl SubsystemRegistry {
    /// Look up a subsystem's info.
    pub fn get(&self, name: &LayerName) -> Option<&SubsystemClientInfo> {
        self.subsystems.iter().find(|info| &info.name == name)
    }

    /// Iterate over all registered subsystems, in [`TAB_ORDER`].
    pub fn iter(&self) -> impl Iterator<Item = &SubsystemClientInfo> {
        self.subsystems.iter()
    }

    /// Every subsystem's server actions, in [`TAB_ORDER`].
    pub fn server_actions(&self) -> impl Iterator<Item = &ServerAction> {
        self.subsystems
            .iter()
            .flat_map(|info| info.server_actions.iter())
    }
}

/// App extension for registering a subsystem's client info from its plugin.
pub trait RegisterSubsystemClient {
    /// Register a subsystem's [`SubsystemClientInfo`]. Idempotent w.r.t. the
    /// registry resource (it is created on first use).
    fn register_subsystem_client(&mut self, info: SubsystemClientInfo) -> &mut Self;
}

impl RegisterSubsystemClient for App {
    fn register_subsystem_client(&mut self, info: SubsystemClientInfo) -> &mut Self {
        self.init_resource::<SubsystemRegistry>();
        let mut registry = self.world_mut().resource_mut::<SubsystemRegistry>();
        // Insert in [`TAB_ORDER`] rather than pushing: plugins register in
        // whatever order the app assembles them, and which subsystems register
        // at all depends on the build's features.
        let rank = tab_rank(&info.name);
        let index = registry
            .subsystems
            .iter()
            .position(|existing| tab_rank(&existing.name) > rank)
            .unwrap_or(registry.subsystems.len());
        registry.subsystems.insert(index, info);
        self
    }
}

#[cfg(test)]
mod test_subsystem {
    use super::*;
    use crate::gui::node::node_id;
    use sandpolis_instance::InstanceId;

    fn no_protocols(_: u64) -> Vec<&'static str> {
        Vec::new()
    }

    fn ssh_only(_: u64) -> Vec<&'static str> {
        vec!["SSH"]
    }

    fn instance(instance_type: InstanceType) -> PanelTarget {
        PanelTarget::node(node_id(InstanceId::random(instance_type)))
    }

    fn probe() -> PanelTarget {
        PanelTarget {
            sub: Some(7),
            ..instance(InstanceType::Server)
        }
    }

    fn account() -> PanelTarget {
        PanelTarget {
            node: None,
            sub: Some(7),
        }
    }

    #[test]
    fn instance_nodes_follow_instance_types() {
        let info =
            SubsystemClientInfo::new("Shell", "").with_instance_types(&[InstanceType::Agent]);
        assert!(applies(&info, instance(InstanceType::Agent), &no_protocols));
        assert!(!applies(
            &info,
            instance(InstanceType::Server),
            &no_protocols
        ));
        assert!(!applies(
            &info,
            instance(InstanceType::Client),
            &no_protocols
        ));
    }

    #[test]
    fn probe_nodes_are_not_their_gateway() {
        // A probe borrows its gateway server's id, so a server-only tab must not
        // follow the id onto the device.
        let info =
            SubsystemClientInfo::new("Snapshot", "").with_instance_types(&[InstanceType::Server]);
        assert!(applies(
            &info,
            instance(InstanceType::Server),
            &no_protocols
        ));
        assert!(!applies(&info, probe(), &no_protocols));
    }

    #[test]
    fn probe_nodes_follow_protocols() {
        let every = SubsystemClientInfo::new("Probe", "").on_probe_nodes();
        assert!(applies(&every, probe(), &no_protocols));

        let ssh = SubsystemClientInfo::new("Shell", "").on_probe_nodes_for(&["SSH"]);
        assert!(applies(&ssh, probe(), &ssh_only));
        assert!(!applies(&ssh, probe(), &no_protocols));

        let vnc = SubsystemClientInfo::new("Desktop", "").on_probe_nodes_for(&["VNC", "RDP"]);
        assert!(!applies(&vnc, probe(), &ssh_only));
    }

    #[test]
    fn account_nodes_are_opt_in() {
        let accounts = SubsystemClientInfo::new("Account", "")
            .with_instance_types(&[])
            .on_account_nodes();
        assert!(applies(&accounts, account(), &no_protocols));
        assert!(!applies(
            &accounts,
            instance(InstanceType::Agent),
            &no_protocols
        ));

        let everything = SubsystemClientInfo::new("Network", "")
            .with_instance_types(&[
                InstanceType::Server,
                InstanceType::Agent,
                InstanceType::Client,
            ])
            .on_probe_nodes();
        assert!(!applies(&everything, account(), &no_protocols));
    }

    #[test]
    fn registry_keeps_tab_order() {
        let mut app = App::new();
        app.register_subsystem_client(SubsystemClientInfo::new("Network", ""));
        app.register_subsystem_client(SubsystemClientInfo::new("Shell", ""));
        app.register_subsystem_client(SubsystemClientInfo::new("Unlisted", ""));
        app.register_subsystem_client(SubsystemClientInfo::new("Inventory", ""));
        let names: Vec<String> = app
            .world()
            .resource::<SubsystemRegistry>()
            .iter()
            .map(|info| info.name.to_string())
            .collect();
        assert_eq!(names, ["Inventory", "Shell", "Network", "Unlisted"]);
    }
}
