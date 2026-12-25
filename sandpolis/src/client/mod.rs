use crate::InstanceState;

#[cfg(feature = "client")]
pub mod gui;

#[cfg(all(feature = "client", not(target_os = "android")))]
pub mod tui;

/// Bring up everything a client needs and run `command`: the GUI in the
/// foreground, or a subcommand's focused TUI.
#[cfg(not(target_os = "android"))]
pub async fn start(command: crate::cli::Commands) -> anyhow::Result<std::process::ExitCode> {
    // Without a display bevy panics deep inside its startup, after the
    // connections are already up. Say so before reaching for a server at all.
    if let crate::cli::Commands::Client { .. } = command
        && let Some(reason) = missing_display(|name| std::env::var(name).ok())
    {
        anyhow::bail!(reason);
    }

    let args = command.client_args().cloned().unwrap_or_default();
    let options = args.options();

    // Clients read no config file, so a realm cert is the only way to point one
    // at a server without going through the GUI login dialog. Naming one
    // outright wins; otherwise every cert in the data directory attaches, which
    // is how a client installed by a package manager is configured. An
    // ephemeral client falls back to the default cert dir, which is where the
    // GUI realm-selection dialog saves an imported cert.
    let cert_dir = match args.realm {
        Some(_) => None,
        None => args.data.clone().or_else(default_realm_cert_dir),
    };
    let endpoint_certs = match (args.realm.as_deref(), cert_dir.as_deref()) {
        (Some(path), _) => crate::load_realm_cert(Some(path))?.into_iter().collect(),
        (None, Some(dir)) => crate::load_realm_certs_dir(dir)?,
        (None, None) => Vec::new(),
    };

    // The GUI asks for a cert when it has none, and `servers` manages the saved
    // servers itself. Every other subcommand would only wait out its connection
    // timeout and then report that nothing connected, so say why up front.
    if endpoint_certs.is_empty() && command.needs_realm_cert() {
        anyhow::bail!(missing_realm_cert(cert_dir.as_deref()));
    }

    let state = crate::endpoint_state(&options, endpoint_certs.clone()).await?;

    for cert in &endpoint_certs {
        spawn_server_connection(state.clone(), cert.url()?);
    }

    let result = run(command, options, &state).await;
    hang_up(&state).await;
    result
}

/// Run the GUI, or `command`'s TUI (or JSON output), to completion.
#[cfg(not(target_os = "android"))]
async fn run(
    command: crate::cli::Commands,
    options: crate::RuntimeOptions,
    state: &InstanceState,
) -> anyhow::Result<std::process::ExitCode> {
    // The GUI establishes the sync session itself; a subcommand needs it
    // before its view can show anything.
    if let crate::cli::Commands::Client { .. } = command {
        tracing::info!("Starting Sandpolis client");
        gui::main(options, state.clone()).await?;
        return Ok(std::process::ExitCode::SUCCESS);
    }

    // A subcommand against a realm with user accounts needs a login before it
    // can do anything, so the prompt comes up front rather than mid-command.
    ensure_authenticated(state, options.database.storage.as_deref()).await?;

    spawn_client_sync(state.clone());
    command.dispatch_client(state).await
}

/// The longest a client on its way out waits for its servers to hear it go.
#[cfg(not(target_os = "android"))]
const HANG_UP_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Close every server connection before the process exits.
///
/// A client that simply exits looks the same to a server as one that lost its
/// network, so it would stay attached (and be counted as connected) until the
/// keepalive deadline ran out. That matters most for the one-shot subcommands,
/// which come and go within a second.
#[cfg(not(target_os = "android"))]
async fn hang_up(state: &InstanceState) {
    for connection in state.server.server_connections() {
        connection.close(HANG_UP_GRACE).await;
    }
}

/// Make sure every connected server that requires a login holds a usable auth
/// token, opening an interactive login prompt when one is missing. Realms
/// without users and servers with a cached token pass straight through;
/// non-interactive runs fail with instructions instead of hanging on a prompt.
///
/// `data` is the client's `--data` directory, which is the only place a token
/// from an earlier login can have been kept.
#[cfg(not(target_os = "android"))]
pub async fn ensure_authenticated(
    state: &InstanceState,
    data: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    use sandpolis_client::tui::login::{LoginOutcome, LoginPromptWidget};
    use std::io::IsTerminal;

    // Connections come up in the background; give them a moment to appear so a
    // subcommand run right after startup still gets its login prompt.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while state.server.server_connections().is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    for connection in state.server.server_connections() {
        if !connection.awaiting_login() {
            continue;
        }

        if let Some(token) = state.server.saved_token(&connection.url) {
            *connection.token.write().unwrap() = Some(token);
            continue;
        }

        if !std::io::stdout().is_terminal() {
            anyhow::bail!(auth_required(&connection.url, data));
        }

        let saved_user = state.server.servers.iter().find_map(|server| {
            let server = server.read();
            (server.address == connection.url && !server.user.is_empty())
                .then(|| server.user.clone())
        });

        // The clone shares the connection's token slot, so a successful login
        // lands on the retained connection too.
        let widget = LoginPromptWidget::new((*connection).clone(), saved_user);
        let widget =
            sandpolis_client::tui::run_tui_until(widget, |widget| widget.finished()).await?;

        match widget.outcome() {
            Some(LoginOutcome::Success { username }) => {
                if let Some(token) = connection.token.read().unwrap().clone() {
                    state
                        .server
                        .update_server_token(&connection.url, username, token)?;
                }
            }
            _ => anyhow::bail!("login cancelled"),
        }
    }

    Ok(())
}

/// Establish the session to the first available server and install it for DB
/// sync. Runs in the background until a server connection exists (the user logs
/// in), then opens the session once and hands it to `sandpolis_client::sync`.
pub fn spawn_client_sync(state: InstanceState) {
    let server = state.server.clone();
    let network = state.network.clone();
    let database = state.network.database.clone();
    let instance = state.instance.clone();

    // Start surfacing notifications before any of them can arrive. This is the
    // one path both the GUI and the subcommand TUIs take, so it covers every
    // way the client runs; without a GUI to toast into, delivery falls through
    // to the operating system.
    if let Err(e) = sandpolis_client::notification::watch(&database) {
        tracing::warn!(error = %e, "Notifications will not be surfaced");
    }

    tokio::spawn(async move {
        loop {
            let conns = server.server_connections();
            tracing::debug!(
                count = conns.len(),
                "spawn_client_sync: checking server connections"
            );
            for connection in conns {
                let has_ws = connection.inner.read().unwrap().is_some();
                tracing::debug!(has_ws, "spawn_client_sync: connection slot");
                if has_ws || connection.awaiting_login() {
                    continue;
                }
                tracing::info!("spawn_client_sync: opening session");
                match connection.open_session(&network, &instance).await {
                    Ok(ic) => {
                        tracing::info!("Established sync session to server");
                        sandpolis_client::sync::clear_connect_failure();
                        // Register every server for routing; the first also becomes
                        // the primary connection backing `sync::connection()`.
                        sandpolis_client::sync::register_connection(
                            connection.url.clone(),
                            ic.clone(),
                        );
                        sandpolis_client::sync::init(ic, database.clone());

                        // Domains group nodes in the world view, so they're
                        // needed for as long as the GUI runs. Subscribing is a
                        // no-op before `init`, hence here rather than at
                        // startup.
                        sandpolis_client::sync::subscribe(
                            sandpolis_instance::domain::domain_model_id(),
                            None,
                        );

                        // Notifications are wanted for as long as the client
                        // runs, not only while some view is open, so this
                        // subscription is standing rather than opened by a
                        // panel.
                        sandpolis_client::notification::subscribe();

                        // Which instances exist, and which of them are up. The
                        // client holds no connection to an agent, so both are
                        // things it can only learn by replication — and it needs
                        // them for as long as there's a world view to draw.
                        sandpolis_client::sync::subscribe(
                            sandpolis_instance::instance_manager_model_id(),
                            None,
                        );
                        sandpolis_client::sync::subscribe(
                            sandpolis_instance::network::liveness::liveness_model_id(),
                            None,
                        );
                    }
                    Err(e) if e.is::<sandpolis_server::AuthRequired>() => {
                        // The realm gained users since the banner was fetched,
                        // or the token is no longer good. The GUI brings up
                        // the login dialog, and this loop retries after it.
                        tracing::debug!("Sync session awaiting login");
                        sandpolis_client::sync::record_connect_failure(&connection.url, &e);
                    }
                    Err(e) => {
                        tracing::info!(error = %e, "Failed to open sync session");
                        sandpolis_client::sync::record_connect_failure(&connection.url, &e);
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    });
}

/// Why a subcommand that has to reach a server can't: there was no realm cert
/// to connect with, and `searched` (if any) is the directory that held none.
#[cfg(not(target_os = "android"))]
fn missing_realm_cert(searched: Option<&std::path::Path>) -> String {
    let hint = "pass --realm <PATH> ($S7S_REALM) naming a server's realm cert, \
                or --data <DIR> ($S7S_DATA) holding a *.realm.pem";
    match searched {
        Some(dir) => format!(
            "no realm cert to connect with: {} holds no *.realm.pem; {hint}",
            dir.display()
        ),
        None => format!("no realm cert to connect with; {hint}"),
    }
}

/// Why a non-interactive subcommand can't reach `url`, whose realm has user
/// accounts, and how to get a login it can use. Logins only outlive the process
/// in a `--data` directory (`data`), so without one the only way to have a token
/// on a later run is to start passing one.
#[cfg(not(target_os = "android"))]
fn auth_required(url: &sandpolis_server::ServerUrl, data: Option<&std::path::Path>) -> String {
    match data {
        Some(dir) => format!(
            "authentication required for {url}, and {} holds no login for it: run this \
             command from a terminal to log in, and the login is kept there for later runs",
            dir.display()
        ),
        None => format!(
            "authentication required for {url}, and without --data <DIR> ($S7S_DATA) no \
             login is kept between runs: run this command from a terminal with --data <DIR> \
             to log in, then pass the same --data <DIR> to later runs"
        ),
    }
}

/// Why the GUI can't open a window, if it can't, given a lookup of environment
/// variables.
///
/// On the Unix desktops winit picks its Wayland or X11 backend from these
/// variables alone, treating an empty one as unset, and bevy panics when it
/// finds neither. Elsewhere the platform always has a window system.
#[cfg(not(target_os = "android"))]
fn missing_display(var: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    if !cfg!(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )) {
        return None;
    }

    let set = |name| var(name).is_some_and(|value| !value.is_empty());
    if set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET") || set("DISPLAY") {
        return None;
    }
    Some(
        "no display to open the GUI on: none of WAYLAND_DISPLAY, WAYLAND_SOCKET or \
         DISPLAY is set; run it from a graphical session, or use a subcommand \
         (`sandpolis --help` lists them) for a terminal interface",
    )
}

/// Where a client without `--data` keeps its realm certs, so a cert imported
/// through the GUI survives ephemeral runs.
#[cfg(not(target_os = "android"))]
pub fn default_realm_cert_dir() -> Option<std::path::PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_dir)
        .map(|dir| dir.join("sandpolis"))
}

/// Open (and retain) a connection to `url`, retrying until it succeeds.
///
/// Clients read no config file, so a realm cert is how a standalone client is
/// pointed at a server without going through the GUI login dialog. Either
/// stratum works — the client addresses agents by id and the servers route to
/// them.
pub fn spawn_server_connection(state: InstanceState, url: sandpolis_server::ServerUrl) {
    let server = state.server.clone();

    // Surface the server in the (database-backed) saved server list so it
    // appears in the TUI, deduplicating so it isn't re-added every run. On a
    // read-only replica this list can't be written, which is harmless — the
    // connection itself still comes up.
    let already_saved = server.servers.iter().any(|s| s.read().address == url);
    if !already_saved {
        use sandpolis_instance::database::{DataCreation, DataIdentifier, DataRevision};
        if let Err(e) = server.save_server(sandpolis_server::client::SavedServerData {
            address: url.clone(),
            token: sandpolis_server::user::ClientAuthToken(String::new()),
            user: sandpolis_server::user::UserName::default(),
            _id: DataIdentifier::default(),
            _revision: DataRevision::Latest(0),
            _creation: DataCreation::default(),
        }) {
            tracing::debug!(error = %e, "Failed to save local server entry");
        }
    }

    tokio::spawn(async move {
        loop {
            tracing::debug!(%url, "Attempting server connection");
            match server.connect(url.clone()).await {
                Ok(connection) => {
                    // A token from an earlier login lets this connection skip
                    // the login dialog entirely.
                    if let Some(token) = server.saved_token(&url) {
                        *connection.token.write().unwrap() = Some(token);
                    }

                    server
                        .outbound
                        .write()
                        .unwrap()
                        .push(std::sync::Arc::new(connection));
                    tracing::info!(%url, "Connected to server");
                    return;
                }
                // The reason is kept for whichever subcommand ends up waiting
                // on this connection; at `debug`, in a log file, nobody sees it.
                Err(e) => {
                    tracing::debug!(error = %e, %url, "Server not ready yet, retrying in 2s");
                    sandpolis_client::sync::record_connect_failure(&url, &e);
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        }
    });
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{auth_required, missing_display};

    fn url() -> sandpolis_server::ServerUrl {
        "gs.example.com:8768/default".parse().unwrap()
    }

    /// A login made in a data directory is what later runs pick up, so the
    /// error points there.
    #[test]
    fn auth_required_with_data_names_the_directory() {
        let message = auth_required(&url(), Some(std::path::Path::new("/srv/s7s")));
        assert!(message.contains("/srv/s7s"), "{message}");
        assert!(message.contains("from a terminal"), "{message}");
    }

    /// An ephemeral client forgets every login, so logging in again without a
    /// data directory can never help; the error has to say to pass one.
    #[test]
    fn auth_required_without_data_asks_for_a_data_directory() {
        let message = auth_required(&url(), None);
        assert!(message.contains("--data <DIR>"), "{message}");
        assert!(!message.contains("servers list"), "{message}");
    }

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    #[test]
    fn any_display_variable_is_enough() {
        for name in ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"] {
            assert_eq!(missing_display(env(&[(name, "x")])), None, "{name}");
        }
    }

    /// winit treats an empty variable as unset, so an empty one is no display.
    #[test]
    fn no_or_empty_variables_are_no_display() {
        assert!(missing_display(env(&[])).is_some());
        assert!(missing_display(env(&[("WAYLAND_DISPLAY", ""), ("DISPLAY", "")])).is_some());
    }
}
