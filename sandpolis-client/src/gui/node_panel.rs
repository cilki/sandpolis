//! What Sandpolis puts in node panels.
//!
//! The panel host — the chrome, the anchoring, collapsing and expanding — is
//! `gesso::node_panel`. It builds every panel's body from whatever
//! [`ActiveNodePanel`] holds, and this module points that at a [`TabbedPanel`]:
//! one tab per subsystem whose panel applies to the node, plus the server
//! actions tab on server nodes. It also names instance nodes and picks their
//! panel icons.

use crate::gui::node::{NodeEntity, instance_icon_path, instance_id};
use crate::gui::queries;
use crate::gui::ui::subsystem::{
    ActionEnabledFn, ProbeProtocols, SERVER_TAB, ServerAction, SubsystemClientInfo,
    SubsystemRegistry, applies, subsystem_icon_path,
};
use bevy::ecs::world::CommandQueue;
use bevy::prelude::*;
use gesso::node::{NodeIdentity, SubNode};
use gesso::node_panel::{ActiveNodePanel, manage_node_panels, update_panel_verbosity};
use gesso::ui::Activate;
use gesso::ui::icon::IconCache;
use gesso::ui::node_panel::{NodePanel, PanelCtx, PanelTarget, Verbosity};
use gesso::ui::theme::{Role, Theme, ThemedBorder};
use gesso::ui::tooltip::Tooltip;
use gesso::ui::widgets::{button, column, heading, row};
use sandpolis_instance::{InstanceId, InstanceType, LayerName};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Icon rasterization size (px) for server action buttons.
const ACTION_ICON_PX: u32 = 16;

/// Reads the instance out of a [`PanelTarget`].
pub trait PanelTargetExt {
    /// The instance this node stands for, when it is one. A probe device
    /// borrows its gateway server's `InstanceId` (and adds a `sub`), while an
    /// account node has no instance at all.
    fn instance(&self) -> Option<InstanceId>;
}

impl PanelTargetExt for PanelTarget {
    fn instance(&self) -> Option<InstanceId> {
        self.node.and_then(instance_id)
    }
}

/// Installs the Sandpolis half of the node panels.
pub struct NodePanelsPlugin;

impl Plugin for NodePanelsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<SubsystemRegistry>()
            .init_resource::<ProbeProtocols>()
            .init_resource::<SelectedTabs>()
            .add_systems(
                Update,
                (update_instance_node_identity, sync_active_node_panel)
                    .after(update_panel_verbosity)
                    .before(manage_node_panels),
            )
            .add_systems(Update, update_action_buttons);
    }
}

/// The identity to show for an instance node.
pub fn node_identity(instance_id: InstanceId) -> String {
    queries::query_instance_metadata(instance_id)
        .ok()
        .and_then(|m| m.hostname)
        .unwrap_or_else(|| format!("Node {}", instance_id))
}

/// Name instance nodes from their metadata.
///
/// Only newly spawned nodes are named: resolving metadata is not cheap enough to
/// redo every frame for every node, and a host's name doesn't change under it.
/// Nodes that stand for something else — probe devices, accounts — are named by
/// the subsystem that owns them, so they're skipped here.
pub fn update_instance_node_identity(
    mut commands: Commands,
    nodes: Query<(Entity, &NodeEntity), (Added<NodeEntity>, Without<SubNode>)>,
) {
    for (entity, node) in &nodes {
        commands
            .entity(entity)
            .insert(NodeIdentity(node_identity(node.instance_id)));
    }
}

/// Which tab each node's panel last showed, so a panel that is rebuilt (or
/// collapsed and expanded again) comes back on the same tab.
#[derive(Resource, Default, Clone)]
pub struct SelectedTabs(Arc<Mutex<HashMap<PanelTarget, LayerName>>>);

impl SelectedTabs {
    fn get(&self, target: PanelTarget) -> Option<LayerName> {
        self.0.lock().unwrap().get(&target).cloned()
    }

    fn set(&self, target: PanelTarget, tab: LayerName) {
        self.0.lock().unwrap().insert(target, tab);
    }
}

/// Point the panel host at a [`TabbedPanel`] built from the registry.
///
/// Rebuilt only when the registry or the probe resolver changes, which in
/// practice means once, at startup. The key changes with it, so the host
/// rebuilds any panel built from an older registry.
pub fn sync_active_node_panel(
    registry: Res<SubsystemRegistry>,
    protocols: Res<ProbeProtocols>,
    selected: Res<SelectedTabs>,
    mut active: ResMut<ActiveNodePanel>,
    mut generation: Local<u32>,
) {
    if !registry.is_changed() && !protocols.is_changed() {
        return;
    }
    *generation += 1;

    let panel = TabbedPanel::new(&registry, protocols.clone(), selected.clone());
    let icons = panel.clone();
    *active = ActiveNodePanel {
        key: format!("tabs-{}", *generation),
        panel: Some(Arc::new(panel)),
        fallback_icon: Some(Arc::new(move |target| icons.icon_path(target).to_string())),
    };
}

/// A node panel with one tab per subsystem that applies to the node.
///
/// A collapsed panel shows the first tab's summary. An expanded one shows a tab
/// bar above the selected tab's detail; switching tabs collapses the old tab
/// (so its streams stop like they would on a real collapse) and builds the new
/// one in its place.
#[derive(Clone)]
pub struct TabbedPanel(Arc<TabbedPanelInner>);

struct TabbedPanelInner {
    /// Every tab, in tab order. Each carries a panel.
    tabs: Vec<SubsystemClientInfo>,
    protocols: ProbeProtocols,
    selected: SelectedTabs,
}

impl TabbedPanel {
    fn new(
        registry: &SubsystemRegistry,
        protocols: ProbeProtocols,
        selected: SelectedTabs,
    ) -> Self {
        let mut tabs = Vec::new();

        let actions: Vec<ServerAction> = registry.server_actions().cloned().collect();
        if !actions.is_empty() {
            // A collapsed server panel would otherwise say nothing at all, so it
            // borrows the network summary: how this client reaches the server.
            let summary = registry
                .get(&LayerName::from("Network"))
                .and_then(|info| info.panel.clone());
            tabs.push(
                SubsystemClientInfo::new(SERVER_TAB, "Actions on the estate")
                    .with_instance_types(&[InstanceType::Server])
                    .with_panel(ServerActionsPanel { actions, summary }),
            );
        }
        tabs.extend(registry.iter().filter(|info| info.panel.is_some()).cloned());

        Self(Arc::new(TabbedPanelInner {
            tabs,
            protocols,
            selected,
        }))
    }

    /// The tabs `target`'s panel shows, in order.
    fn tabs_for(&self, target: PanelTarget) -> Vec<&SubsystemClientInfo> {
        let resolve = |device: u64| match &self.0.protocols.0 {
            Some(resolve) => resolve(device),
            None => Vec::new(),
        };
        self.0
            .tabs
            .iter()
            .filter(|info| applies(info, target, &resolve))
            .collect()
    }

    /// The tab named `name`, if it applies to `target`.
    fn tab(&self, target: PanelTarget, name: &LayerName) -> Option<&SubsystemClientInfo> {
        self.tabs_for(target)
            .into_iter()
            .find(|info| &info.name == name)
    }

    /// The icon a node's panel shows when the node doesn't override it with
    /// [`PanelIcon`](gesso::node::PanelIcon).
    ///
    /// An instance is worth naming by *what it is* — a server, an agent, a
    /// client. Nodes standing in for something finer-grained than an instance (a
    /// probe device, an account) have no instance type of their own, so they
    /// take the icon of their first tab's subsystem. A probe device borrows its
    /// gateway's `InstanceId`, which is why the `sub` check has to come before
    /// the id is consulted.
    fn icon_path(&self, target: PanelTarget) -> &'static str {
        if target.sub.is_none()
            && let Some(instance) = target.instance()
        {
            return instance_icon_path(instance.instance_type());
        }
        self.tabs_for(target)
            .first()
            .map(|info| subsystem_icon_path(&info.name))
            .unwrap_or("layer/Network.svg")
    }

    /// Build the tab bar and `selected`'s detail into `body`.
    fn build_tabs(
        &self,
        commands: &mut Commands,
        body: Entity,
        node: Entity,
        target: PanelTarget,
        theme: &Theme,
        selected: &LayerName,
    ) {
        let tabs = self.tabs_for(target);
        let Some(tab) = tabs.iter().find(|info| &info.name == selected) else {
            return;
        };
        let Some(panel) = tab.panel.clone() else {
            return;
        };
        self.0.selected.set(target, selected.clone());

        // A single tab needs no bar to choose it.
        if tabs.len() > 1 {
            let bar = commands
                .spawn(Node {
                    flex_wrap: FlexWrap::Wrap,
                    row_gap: Val::Px(theme.metrics.space_sm),
                    margin: UiRect::bottom(Val::Px(theme.metrics.space_md)),
                    ..row(theme.metrics.space_sm)
                })
                .id();
            for info in &tabs {
                let mut tab_button = commands.spawn((
                    button(theme, info.name.name()),
                    Tooltip::new(info.description),
                ));
                if &info.name == selected {
                    tab_button.insert((
                        BorderColor::all(theme.color(Role::Accent)),
                        ThemedBorder(Role::Accent),
                    ));
                }
                let this = self.clone();
                let name = info.name.clone();
                tab_button.observe(move |_: On<Activate>, mut commands: Commands| {
                    let this = this.clone();
                    let name = name.clone();
                    commands.queue(move |world: &mut World| {
                        this.switch(world, body, node, target, name);
                    });
                });
                let tab_button = tab_button.id();
                commands.entity(bar).add_child(tab_button);
            }
            commands.entity(body).add_child(bar);
        }

        let content = commands.spawn(column(theme.metrics.space_sm)).id();
        commands.entity(body).add_child(content);
        panel.build_detail(&mut PanelCtx {
            commands,
            body: content,
            node,
            target,
            theme,
            verbosity: Verbosity::Detailed,
        });
    }

    /// Replace the expanded panel's current tab with `to`.
    fn switch(
        &self,
        world: &mut World,
        body: Entity,
        node: Entity,
        target: PanelTarget,
        to: LayerName,
    ) {
        // The panel may have been retired between the click and now.
        if world.get_entity(body).is_err() {
            return;
        }
        let current = self.0.selected.get(target);
        if current.as_ref() == Some(&to) {
            return;
        }

        let theme = world.resource::<Theme>().clone();
        let mut queue = CommandQueue::default();
        {
            let mut commands = Commands::new(&mut queue, world);
            if let Some(panel) = current
                .and_then(|name| self.tab(target, &name))
                .and_then(|info| info.panel.clone())
            {
                panel.on_collapse(&mut commands, target);
            }
            commands.entity(body).despawn_related::<Children>();
            self.build_tabs(&mut commands, body, node, target, &theme, &to);
        }
        queue.apply(world);
    }
}

impl NodePanel for TabbedPanel {
    fn build_summary(&self, ctx: &mut PanelCtx) {
        if let Some(panel) = self
            .tabs_for(ctx.target)
            .first()
            .and_then(|info| info.panel.clone())
        {
            panel.build_summary(ctx);
        }
    }

    fn build_detail(&self, ctx: &mut PanelCtx) {
        let tabs = self.tabs_for(ctx.target);
        let remembered = self
            .0
            .selected
            .get(ctx.target)
            .filter(|name| tabs.iter().any(|info| &info.name == name));
        let Some(selected) = remembered.or_else(|| tabs.first().map(|info| info.name.clone()))
        else {
            return;
        };
        self.build_tabs(
            ctx.commands,
            ctx.body,
            ctx.node,
            ctx.target,
            ctx.theme,
            &selected,
        );
    }

    fn on_collapse(&self, commands: &mut Commands, target: PanelTarget) {
        if let Some(panel) = self
            .0
            .selected
            .get(target)
            .and_then(|name| self.tab(target, &name))
            .and_then(|info| info.panel.clone())
        {
            panel.on_collapse(commands, target);
        }
    }
}

/// The server nodes' actions tab: every subsystem's [`ServerAction`]s.
struct ServerActionsPanel {
    actions: Vec<ServerAction>,
    /// The panel whose summary a collapsed server panel shows.
    summary: Option<Arc<dyn NodePanel>>,
}

/// A server action button's enabled predicate, evaluated each frame.
#[derive(Component)]
pub struct ActionGate(pub ActionEnabledFn);

impl NodePanel for ServerActionsPanel {
    fn build_summary(&self, ctx: &mut PanelCtx) {
        if let Some(summary) = &self.summary {
            summary.build_summary(ctx);
        }
    }

    fn build_detail(&self, ctx: &mut PanelCtx) {
        let theme = ctx.theme;
        ctx.children(|p| {
            p.spawn(heading(theme, "Actions"));
        });
        let list = ctx.commands.spawn(column(theme.metrics.space_sm)).id();
        ctx.commands.entity(ctx.body).add_child(list);

        for action in &self.actions {
            let on_click = action.on_click.clone();
            let gate = action.enabled.clone();
            let action_button = ctx
                .commands
                .spawn((
                    button(theme, action.label),
                    ActionGate(action.enabled.clone()),
                ))
                .observe(move |_: On<Activate>, mut commands: Commands| {
                    let on_click = on_click.clone();
                    let gate = gate.clone();
                    // Evaluate the gate against the world, then run the action's
                    // own command-queueing closure only if enabled.
                    commands.queue(move |world: &mut World| {
                        if !(gate)(world) {
                            return;
                        }
                        let mut queue = CommandQueue::default();
                        let mut commands = Commands::new(&mut queue, world);
                        (on_click)(&mut commands);
                        queue.apply(world);
                    });
                })
                .id();

            // The icon goes ahead of the label. Rasterizing it needs the icon
            // cache, which a panel build can't reach, so it's filled in once the
            // commands apply.
            let icon = ctx
                .commands
                .spawn(Node {
                    width: Val::Px(ACTION_ICON_PX as f32),
                    height: Val::Px(ACTION_ICON_PX as f32),
                    margin: UiRect::right(Val::Px(theme.metrics.space_sm)),
                    ..default()
                })
                .id();
            ctx.commands
                .entity(action_button)
                .insert_children(0, &[icon]);
            ctx.commands.entity(list).add_child(action_button);

            let path = action.icon;
            ctx.commands.queue(move |world: &mut World| {
                world.resource_scope(|world, mut cache: Mut<IconCache>| {
                    let handle = {
                        let mut images = world.resource_mut::<Assets<Image>>();
                        cache.get_or_rasterize(&mut images, path, ACTION_ICON_PX)
                    };
                    if let Ok(mut icon) = world.get_entity_mut(icon) {
                        icon.insert(ImageNode::new(handle));
                    }
                });
            });
        }
    }
}

/// Evaluate each action button's gate and dim it while disabled.
pub fn update_action_buttons(world: &mut World) {
    let mut gates = world.query::<(Entity, &ActionGate)>();
    let gates: Vec<(Entity, ActionEnabledFn)> = gates
        .iter(world)
        .map(|(entity, gate)| (entity, gate.0.clone()))
        .collect();
    if gates.is_empty() {
        return;
    }

    let states: Vec<(Entity, bool)> = gates
        .into_iter()
        .map(|(entity, gate)| (entity, gate(world)))
        .collect();

    for (entity, enabled) in states {
        let alpha = if enabled { 1.0 } else { 0.3 };
        let children: Vec<Entity> = world
            .get::<Children>(entity)
            .map(|children| children.iter().collect())
            .unwrap_or_default();
        for child in children {
            if let Some(mut image) = world.get_mut::<ImageNode>(child)
                && image.color.alpha() != alpha
            {
                image.color.set_alpha(alpha);
            }
            if let Some(mut color) = world.get_mut::<TextColor>(child)
                && color.0.alpha() != alpha
            {
                color.0.set_alpha(alpha);
            }
        }
    }
}

#[cfg(test)]
mod test_node_panel {
    use super::*;
    use crate::gui::node::node_id;
    use crate::gui::ui::subsystem::RegisterSubsystemClient;

    struct Empty;

    impl NodePanel for Empty {
        fn build_detail(&self, _: &mut PanelCtx) {}
    }

    /// A target standing in for an instance of the given type.
    fn instance_target(instance_type: InstanceType) -> PanelTarget {
        PanelTarget::node(node_id(InstanceId::random(instance_type)))
    }

    fn probe_target() -> PanelTarget {
        PanelTarget {
            sub: Some(7),
            ..instance_target(InstanceType::Server)
        }
    }

    fn account_target() -> PanelTarget {
        PanelTarget {
            node: None,
            sub: Some(7),
        }
    }

    /// A panel over a registry like a full build's: a few subsystems with
    /// panels, and some with only actions.
    fn panel() -> TabbedPanel {
        let mut app = App::new();
        app.register_subsystem_client(
            SubsystemClientInfo::new("Network", "")
                .with_panel(Empty)
                .with_instance_types(&[
                    InstanceType::Server,
                    InstanceType::Agent,
                    InstanceType::Client,
                ])
                .on_probe_nodes(),
        );
        app.register_subsystem_client(
            SubsystemClientInfo::new("Shell", "")
                .with_panel(Empty)
                .with_instance_types(&[InstanceType::Agent])
                .on_probe_nodes_for(&["SSH"]),
        );
        app.register_subsystem_client(
            SubsystemClientInfo::new("Probe", "")
                .with_panel(Empty)
                .with_instance_types(&[InstanceType::Server])
                .on_probe_nodes(),
        );
        app.register_subsystem_client(
            SubsystemClientInfo::new("Account", "")
                .with_panel(Empty)
                .with_instance_types(&[])
                .on_account_nodes()
                .with_server_action("Create account", "toolbar/create_account.svg", |_| {}),
        );
        app.register_subsystem_client(SubsystemClientInfo::new("Agent", "").with_server_action(
            "Deploy agent",
            "toolbar/add_agent.svg",
            |_| {},
        ));
        let protocols = ProbeProtocols(Some(Arc::new(|_| vec!["SSH"])));
        TabbedPanel::new(
            app.world().resource::<SubsystemRegistry>(),
            protocols,
            SelectedTabs::default(),
        )
    }

    fn tab_names(panel: &TabbedPanel, target: PanelTarget) -> Vec<String> {
        panel
            .tabs_for(target)
            .iter()
            .map(|info| info.name.to_string())
            .collect()
    }

    #[test]
    fn each_kind_of_node_gets_its_own_tabs() {
        let panel = panel();
        assert_eq!(
            tab_names(&panel, instance_target(InstanceType::Server)),
            ["Server", "Probe", "Network"]
        );
        assert_eq!(
            tab_names(&panel, instance_target(InstanceType::Agent)),
            ["Shell", "Network"]
        );
        assert_eq!(
            tab_names(&panel, instance_target(InstanceType::Client)),
            ["Network"]
        );
        assert_eq!(
            tab_names(&panel, probe_target()),
            ["Probe", "Shell", "Network"]
        );
        assert_eq!(tab_names(&panel, account_target()), ["Account"]);
    }

    #[test]
    fn instances_are_iconed_by_type() {
        let panel = panel();
        for (instance_type, want) in [
            (InstanceType::Agent, "network/agent.svg"),
            (InstanceType::Client, "network/client.svg"),
            (InstanceType::Server, "network/server.svg"),
        ] {
            assert_eq!(panel.icon_path(instance_target(instance_type)), want);
        }
    }

    #[test]
    fn sub_nodes_take_their_first_tab_icon() {
        let panel = panel();
        // A probe device carries its gateway's `InstanceId`, so keying on the id
        // alone would give every device on a server the server's icon.
        assert_eq!(panel.icon_path(probe_target()), "layer/Probe.svg");
        // An account node has no instance at all.
        assert_eq!(panel.icon_path(account_target()), "layer/Account.svg");
    }
}
