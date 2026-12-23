//! Server side of the tunnel subsystem: the global stratum server reads the
//! realm config and *bridges* each tunnel.
//!
//! For every configured tunnel the server opens one [`streams::TunnelStream`]
//! toward the listener endpoint and one toward the terminator endpoint, then
//! copies bytes between them keyed by a logical connection id. An endpoint that
//! is the local server runs the worker in-process; a remote endpoint runs it
//! over the relay, so an instance behind a local stratum server is reached
//! transparently. This is the indirect data path — the default that always
//! works.
//!
//! [`crate::streams`]: crate::streams

use crate::config::{TunnelConfig, TunnelManagerConfig};
use crate::forward::run_endpoint;
use crate::streams::{TunnelStreamRequest, TunnelStreamResponse};
use crate::{TunnelData, TunnelMode, TunnelProtocol, TunnelRole, TunnelState, direct};
use anyhow::Result;
use sandpolis_instance::InstanceId;
use sandpolis_instance::database::{Data, RealmDatabase, Resident, ResidentVec};
use sandpolis_instance::network::stream::StreamMessage;
use sandpolis_instance::network::{NetworkManager, StreamRequester};
use sandpolis_macros::Stream;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::mpsc::{Sender, UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// How often the orchestrator re-checks whether an endpoint became reachable.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(3);
/// How long an endpoint has to report it's ready before the attempt is abandoned.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait between attempts at a tunnel that keeps failing.
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(300);
/// Minimum time between traffic-stat writes, so a busy tunnel doesn't replicate
/// thousands of revisions.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);

pub struct TunnelServerContext {
    pub network: NetworkManager,
    pub self_id: InstanceId,
    pub tunnels: Vec<TunnelConfig>,
    /// The live tunnel rows, replicated out to every client.
    pub rows: ResidentVec<TunnelData>,
}

impl TunnelServerContext {
    pub fn new(
        realm: RealmDatabase,
        network: NetworkManager,
        self_id: InstanceId,
        config: TunnelManagerConfig,
    ) -> Result<Self> {
        Ok(Self {
            network,
            self_id,
            tunnels: config.tunnels,
            rows: realm.resident_vec(())?,
        })
    }
}

static CONTEXT: OnceLock<TunnelServerContext> = OnceLock::new();

/// Install the server context and start the orchestrator. Called once at
/// startup; a server with no configured tunnels simply idles.
pub fn install(context: TunnelServerContext) {
    if context.tunnels.is_empty() {
        // Still record the context so nothing else has to special-case it.
        let _ = CONTEXT.set(context);
        return;
    }
    let _ = CONTEXT.set(context);
    tokio::spawn(orchestrate());
}

/// One tunnel the orchestrator is managing.
struct Managed {
    config: TunnelConfig,
    /// `None` when the config couldn't be parsed; the row is left `Failed`.
    endpoints: Option<(InstanceId, InstanceId)>,
    row: Arc<Resident<TunnelData>>,
    cancel: Option<CancellationToken>,
    /// The running bridge; resolves to whether it ended in failure.
    handle: Option<tokio::task::JoinHandle<bool>>,
    /// Consecutive failed attempts, which space out the retries.
    failures: u32,
    /// Don't attempt the tunnel again before this.
    retry_at: Option<Instant>,
}

/// How long to wait before attempting a tunnel again after its `failures`th
/// consecutive failure: doubling from the reconcile interval, capped.
///
/// A failure like a listen address already in use won't clear by itself
/// within seconds, and every attempt costs both endpoints a stream and the
/// row a replicated revision.
fn retry_delay(failures: u32) -> Duration {
    RECONCILE_INTERVAL
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(MAX_RETRY_INTERVAL)
}

async fn orchestrate() {
    let Some(ctx) = CONTEXT.get() else { return };

    // Drop any rows a previous run left behind, then declare each tunnel fresh.
    let stale: Vec<_> = ctx.rows.iter().map(|row| row.read().id()).collect();
    for id in stale {
        let _ = ctx.rows.remove(id);
    }

    let mut managed: Vec<Managed> = Vec::new();
    for config in &ctx.tunnels {
        let listener = config.listener.parse::<InstanceId>();
        let terminator = config.terminator.parse::<InstanceId>();
        let (endpoints, error) = match (listener, terminator) {
            (Ok(l), Ok(t)) => (Some((l, t)), None),
            _ => (
                None,
                Some("Invalid listener or terminator instance id".to_string()),
            ),
        };

        let data = TunnelData {
            name: config.name.clone(),
            listener_id: endpoints.map(|(l, _)| l),
            listen_addr: config.listen.to_string(),
            terminator_id: endpoints.map(|(_, t)| t),
            target_addr: config.target.clone(),
            protocol: config.protocol,
            mode: config.mode,
            effective_mode: TunnelMode::Indirect,
            state: if endpoints.is_some() {
                TunnelState::Pending
            } else {
                TunnelState::Failed
            },
            error,
            ..Default::default()
        };
        let row = match ctx.rows.push(data) {
            Ok(row) => Arc::new(row),
            Err(e) => {
                warn!(error = %e, tunnel = %config.name, "Failed to record tunnel");
                continue;
            }
        };
        managed.push(Managed {
            config: config.clone(),
            endpoints,
            row,
            cancel: None,
            handle: None,
            failures: 0,
            retry_at: None,
        });
    }

    // Wake promptly whenever a connection comes or goes; otherwise poll.
    let notify = Arc::new(Notify::new());
    {
        let notify = notify.clone();
        ctx.network.connections.listen(move |_| notify.notify_one());
    }

    loop {
        for m in managed.iter_mut() {
            let Some((listener_id, terminator_id)) = m.endpoints else {
                continue;
            };
            // Clear a bridge that ended (an endpoint dropped), cancelling its
            // token so the surviving endpoint's forwarder/worker tasks and
            // streams are torn down rather than left running.
            if let Some(handle) = m.handle.take_if(|h| h.is_finished()) {
                if let Some(cancel) = m.cancel.take() {
                    cancel.cancel();
                }
                if handle.await.unwrap_or(true) {
                    m.failures += 1;
                    m.retry_at = Some(Instant::now() + retry_delay(m.failures));
                } else {
                    m.failures = 0;
                    m.retry_at = None;
                }
            }
            if m.handle.is_some() || m.retry_at.is_some_and(|at| Instant::now() < at) {
                continue;
            }
            if !endpoint_reachable(ctx, listener_id) || !endpoint_reachable(ctx, terminator_id) {
                continue;
            }

            let cancel = CancellationToken::new();
            let listener = open_endpoint(
                ctx,
                listener_id,
                TunnelRole::Listener {
                    listen: m.config.listen,
                },
                m.config.protocol,
                cancel.clone(),
            )
            .await;
            let terminator = open_endpoint(
                ctx,
                terminator_id,
                TunnelRole::Terminator {
                    target: m.config.target.clone(),
                },
                m.config.protocol,
                cancel.clone(),
            )
            .await;

            let (listener, terminator) = match (listener, terminator) {
                (Ok(l), Ok(t)) => (l, t),
                (l, t) => {
                    if let Err(e) = l {
                        debug!(tunnel = %m.config.name, error = %e, "Listener endpoint unavailable");
                    }
                    if let Err(e) = t {
                        debug!(tunnel = %m.config.name, error = %e, "Terminator endpoint unavailable");
                    }
                    cancel.cancel();
                    continue;
                }
            };

            // The direct/hole-punch path is a stub, so a `Direct` client<->agent
            // tunnel falls back to the indirect bridge here.
            let effective = match m.config.mode {
                TunnelMode::Direct => match direct::attempt_direct(terminator_id) {
                    direct::DirectOutcome::Unsupported => TunnelMode::Indirect,
                },
                TunnelMode::Indirect => TunnelMode::Indirect,
            };
            let row = m.row.clone();
            let bridge_cancel = cancel.clone();
            m.handle = Some(tokio::spawn(async move {
                run_bridge(listener, terminator, row, effective, bridge_cancel).await
            }));
            m.cancel = Some(cancel);
        }

        tokio::select! {
            _ = notify.notified() => {}
            _ = tokio::time::sleep(RECONCILE_INTERVAL) => {}
        }
    }
}

/// Whether a tunnel endpoint can be reached right now (the local server always
/// can reach itself).
fn endpoint_reachable(ctx: &TunnelServerContext, id: InstanceId) -> bool {
    id == ctx.self_id || ctx.network.connection_to(id).is_some()
}

/// Server side of the tunnel stream: forwards the endpoint's responses.
#[derive(Stream)]
pub struct TunnelStreamRequester {
    responses: UnboundedSender<TunnelStreamResponse>,
}

impl TunnelStreamRequester {
    fn channel() -> (Self, UnboundedReceiver<TunnelStreamResponse>) {
        let (responses, rx) = unbounded_channel();
        (Self { responses }, rx)
    }
}

impl StreamRequester for TunnelStreamRequester {
    type In = TunnelStreamResponse;
    type Out = TunnelStreamRequest;

    async fn on_message(&self, response: Self::In, _tx: Sender<Self::Out>) -> Result<()> {
        let _ = self.responses.send(response);
        Ok(())
    }
}

/// One end of a bridged tunnel, whether local or reached over a stream.
struct Endpoint {
    /// Requests toward the endpoint (after the initial `Open`).
    to: UnboundedSender<TunnelStreamRequest>,
    /// Responses from the endpoint.
    from: UnboundedReceiver<TunnelStreamResponse>,
}

/// Open a tunnel endpoint, in-process if it's the local server, otherwise over
/// a (possibly relayed) stream.
async fn open_endpoint(
    ctx: &TunnelServerContext,
    id: InstanceId,
    role: TunnelRole,
    protocol: TunnelProtocol,
    cancel: CancellationToken,
) -> Result<Endpoint> {
    if id == ctx.self_id {
        let (to, req_rx) = unbounded_channel::<TunnelStreamRequest>();
        let (resp_tx, from) = unbounded_channel::<TunnelStreamResponse>();
        tokio::spawn(async move {
            run_endpoint(role, protocol, req_rx, resp_tx, cancel).await;
        });
        return Ok(Endpoint { to, from });
    }

    let (conn, dst) = ctx
        .network
        .connection_to(id)
        .ok_or_else(|| anyhow::anyhow!("endpoint {id} is not reachable"))?;
    let (requester, from) = TunnelStreamRequester::channel();
    let initial = TunnelStreamRequest::Open { role, protocol };
    let (stream_id, msg_tx) = match dst {
        Some(target) => conn.open_stream_to(target, requester, initial).await?,
        None => conn.open_stream(requester, initial).await?,
    };

    let (to, mut to_rx) = unbounded_channel::<TunnelStreamRequest>();
    let conn = conn.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                // The endpoint went away. Closing the stream drops its
                // requester, which ends the bridge so the orchestrator reopens
                // the tunnel once the endpoint is back. Without this, a
                // listener endpoint is never written to and the bridge would
                // wait on the dead stream forever.
                _ = conn.cancel.cancelled() => break,
                request = to_rx.recv() => match request {
                    Some(request) => match serde_cbor::to_vec(&request) {
                        Ok(payload) => {
                            if msg_tx.send(StreamMessage::routed(stream_id, payload, dst)).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => warn!(error = %e, "Failed to encode tunnel request"),
                    },
                    None => break,
                }
            }
        }
        conn.close_stream(stream_id);
    });

    Ok(Endpoint { to, from })
}

/// Per-connection bridge state.
///
/// An endpoint's `Closed` means its socket has finished sending, not that the
/// connection is over: it's forwarded as a `Close` that shuts the other side's
/// write half, and the connection lasts until both sides have closed. That's
/// what lets a client half-close after its request and still read the answer.
#[derive(Default)]
struct ConnState {
    /// Whether the terminator has connected to the target yet.
    connected: bool,
    /// Listener bytes buffered until the terminator connects, which the
    /// connection's window keeps from growing without bound.
    buffer: Vec<Vec<u8>>,
    /// The listener's client has finished sending. Until the terminator
    /// connects, its `Close` waits behind the buffered bytes.
    listener_closed: bool,
    /// The target has finished sending.
    terminator_closed: bool,
}

/// Copy bytes between the two endpoints until one goes away or `cancel` fires.
///
/// The row only turns `Active` once both endpoints report they're ready, so a
/// tunnel whose listener can't bind stays `Failed` rather than flickering
/// through `Active` on every attempt. Returns whether the bridge failed.
async fn run_bridge(
    mut listener: Endpoint,
    mut terminator: Endpoint,
    row: Arc<Resident<TunnelData>>,
    effective: TunnelMode,
    cancel: CancellationToken,
) -> bool {
    if let Err(e) = wait_ready(&mut listener.from, &cancel).await {
        return finish(&row, Some(format!("listener: {e}")));
    }
    if let Err(e) = wait_ready(&mut terminator.from, &cancel).await {
        return finish(&row, Some(format!("terminator: {e}")));
    }
    let _ = row.update(|d| {
        d.state = TunnelState::Active;
        d.effective_mode = effective;
        d.error = None;
        Ok(())
    });

    let mut conns: HashMap<u64, ConnState> = HashMap::new();
    let (mut rx_bytes, mut tx_bytes) = {
        let data = row.read();
        (data.rx_bytes, data.tx_bytes)
    };
    let mut dirty = false;
    let mut flush = tokio::time::interval(PROGRESS_INTERVAL);
    flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return false,

            // Listener -> server: accepted connections and upload bytes.
            message = listener.from.recv() => match message {
                None => return finish(&row, None),
                Some(TunnelStreamResponse::Accepted { conn, .. }) => {
                    conns.insert(conn, ConnState::default());
                    let _ = terminator.to.send(TunnelStreamRequest::Connect { conn });
                    dirty = true;
                }
                Some(TunnelStreamResponse::Data { conn, bytes }) => {
                    tx_bytes += bytes.len() as u64;
                    dirty = true;
                    match conns.get_mut(&conn) {
                        Some(state) if state.connected => {
                            let _ = terminator.to.send(TunnelStreamRequest::Data { conn, bytes });
                        }
                        Some(state) => state.buffer.push(bytes),
                        // The target couldn't be dialed. Nobody will write
                        // these, but the listener is owed its window back or it
                        // would never read its client's socket to the end.
                        None => {
                            let _ = listener.to.send(TunnelStreamRequest::Written {
                                conn,
                                bytes: bytes.len() as u32,
                            });
                        }
                    }
                }
                Some(TunnelStreamResponse::Written { conn, bytes }) => {
                    let _ = terminator.to.send(TunnelStreamRequest::Written { conn, bytes });
                }
                Some(TunnelStreamResponse::Closed { conn }) => {
                    if let Some(state) = conns.get_mut(&conn) {
                        state.listener_closed = true;
                        if state.connected {
                            let _ = terminator.to.send(TunnelStreamRequest::Close { conn });
                        }
                        if state.terminator_closed {
                            conns.remove(&conn);
                            dirty = true;
                        }
                    }
                }
                Some(TunnelStreamResponse::Error { message }) => {
                    return finish(&row, Some(format!("listener: {message}")));
                }
                Some(_) => {}
            },

            // Terminator -> server: connect results and download bytes.
            message = terminator.from.recv() => match message {
                None => return finish(&row, None),
                Some(TunnelStreamResponse::Connected { conn }) => {
                    set_connect_error(&row, None);
                    if let Some(state) = conns.get_mut(&conn) {
                        state.connected = true;
                        for bytes in state.buffer.drain(..) {
                            let _ = terminator.to.send(TunnelStreamRequest::Data { conn, bytes });
                        }
                        if state.listener_closed {
                            let _ = terminator.to.send(TunnelStreamRequest::Close { conn });
                        }
                    }
                }
                Some(TunnelStreamResponse::ConnectFailed { conn, message }) => {
                    if conns.remove(&conn).is_some() {
                        let _ = listener.to.send(TunnelStreamRequest::Close { conn });
                        dirty = true;
                    }
                    // The client only sees its connection close, so this is the
                    // one place the reason can surface.
                    let (name, target) = {
                        let data = row.read();
                        (data.name.clone(), data.target_addr.clone())
                    };
                    warn!(
                        tunnel = %name,
                        %target,
                        error = %message,
                        "Tunnel could not reach its target"
                    );
                    set_connect_error(&row, Some(format!("terminator: {target}: {message}")));
                }
                Some(TunnelStreamResponse::Data { conn, bytes }) => {
                    rx_bytes += bytes.len() as u64;
                    dirty = true;
                    let _ = listener.to.send(TunnelStreamRequest::Data { conn, bytes });
                }
                Some(TunnelStreamResponse::Written { conn, bytes }) => {
                    let _ = listener.to.send(TunnelStreamRequest::Written { conn, bytes });
                }
                Some(TunnelStreamResponse::Closed { conn }) => {
                    if let Some(state) = conns.get_mut(&conn) {
                        state.terminator_closed = true;
                        let _ = listener.to.send(TunnelStreamRequest::Close { conn });
                        if state.listener_closed {
                            conns.remove(&conn);
                            dirty = true;
                        }
                    }
                }
                Some(TunnelStreamResponse::Error { message }) => {
                    return finish(&row, Some(format!("terminator: {message}")));
                }
                Some(_) => {}
            },

            _ = flush.tick() => {
                if dirty {
                    let connections = conns.len() as u32;
                    let _ = row.update(|d| {
                        d.rx_bytes = rx_bytes;
                        d.tx_bytes = tx_bytes;
                        d.active_connections = connections;
                        Ok(())
                    });
                    dirty = false;
                }
            }
        }
    }
}

/// Record a terminal state on a tunnel row: `Failed` with the message, or
/// `Pending` (endpoint lost) so the orchestrator retries. Returns whether the
/// bridge failed.
///
/// A row already in that state is left alone, so a retry that fails the same
/// way again doesn't replicate a new revision to every client.
fn finish(row: &Resident<TunnelData>, error: Option<String>) -> bool {
    let failed = error.is_some();
    let state = if failed {
        TunnelState::Failed
    } else {
        TunnelState::Pending
    };
    let unchanged = {
        let d = row.read();
        d.state == state && d.error == error && d.active_connections == 0
    };
    if !unchanged {
        let _ = row.update(|d| {
            d.state = state;
            d.active_connections = 0;
            d.error = error.clone();
            Ok(())
        });
    }
    failed
}

/// Record on an active tunnel why its last connection couldn't reach the
/// target, or clear it once one gets through. The tunnel stays `Active`: the
/// listener is still up, and the next connection may well succeed.
///
/// Written only when it changes, so a target that stays down doesn't replicate
/// a new revision for every refused connection.
fn set_connect_error(row: &Resident<TunnelData>, error: Option<String>) {
    if row.read().error == error {
        return;
    }
    let _ = row.update(|d| {
        d.error = error.clone();
        Ok(())
    });
}

/// Wait for an endpoint's `Ready` (or a fatal `Error`).
async fn wait_ready(
    from: &mut UnboundedReceiver<TunnelStreamResponse>,
    cancel: &CancellationToken,
) -> std::result::Result<(), String> {
    let deadline = tokio::time::sleep(READY_TIMEOUT);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled".into()),
            _ = &mut deadline => return Err("did not become ready".into()),
            message = from.recv() => match message {
                Some(TunnelStreamResponse::Ready) => return Ok(()),
                Some(TunnelStreamResponse::Error { message }) => return Err(message),
                Some(_) => continue,
                None => return Err("disconnected".into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sandpolis_instance::database::DatabaseManager;
    use sandpolis_instance::realm::RealmName;
    use sandpolis_instance::test_db;

    /// An endpoint driven by the test: responses go in through the returned
    /// sender, requests toward it are dropped.
    fn endpoint() -> (Endpoint, UnboundedSender<TunnelStreamResponse>) {
        let (to, _) = unbounded_channel();
        let (responses, from) = unbounded_channel();
        (Endpoint { to, from }, responses)
    }

    fn row() -> Result<Arc<Resident<TunnelData>>> {
        let db: DatabaseManager = test_db!(TunnelData);
        let rows: ResidentVec<TunnelData> = db.realm(RealmName::default())?.resident_vec(())?;
        Ok(Arc::new(rows.push(TunnelData {
            name: "busy".into(),
            ..Default::default()
        })?))
    }

    #[test]
    fn retries_back_off_to_a_cap() {
        assert_eq!(retry_delay(1), RECONCILE_INTERVAL);
        assert_eq!(retry_delay(2), RECONCILE_INTERVAL * 2);
        assert_eq!(retry_delay(3), RECONCILE_INTERVAL * 4);
        assert_eq!(retry_delay(10), MAX_RETRY_INTERVAL);
        assert_eq!(retry_delay(u32::MAX), MAX_RETRY_INTERVAL);
    }

    /// A listener that can't bind fails the tunnel without it ever showing
    /// `Active`, and failing the same way again writes nothing new.
    #[tokio::test]
    async fn failing_listener_never_shows_active() -> Result<()> {
        let row = row()?;
        let initial = row.read().revision();

        for _ in 0..3 {
            let (listener, responses) = endpoint();
            let (terminator, _ready) = endpoint();
            responses.send(TunnelStreamResponse::Error {
                message: "Address already in use".into(),
            })?;
            let failed = run_bridge(
                listener,
                terminator,
                row.clone(),
                TunnelMode::Indirect,
                CancellationToken::new(),
            )
            .await;
            assert!(failed);
        }

        let data = row.read();
        assert_eq!(data.state, TunnelState::Failed);
        assert_eq!(data.error.as_deref(), Some("listener: Address already in use"));
        // Pending -> Failed once; no detour through Active, no rewrite on retry.
        assert_eq!(data.revision(), initial + 1);
        Ok(())
    }

    /// Once both endpoints are ready the tunnel is `Active`; losing one puts it
    /// back to `Pending` without counting as a failure.
    #[tokio::test]
    async fn ready_endpoints_activate_the_tunnel() -> Result<()> {
        let row = row()?;
        let (listener, listener_responses) = endpoint();
        let (terminator, terminator_responses) = endpoint();
        listener_responses.send(TunnelStreamResponse::Ready)?;
        terminator_responses.send(TunnelStreamResponse::Ready)?;

        let bridge = tokio::spawn(run_bridge(
            listener,
            terminator,
            row.clone(),
            TunnelMode::Indirect,
            CancellationToken::new(),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while row.read().state != TunnelState::Active {
                tokio::task::yield_now().await;
            }
        })
        .await?;

        drop(listener_responses);
        assert!(!bridge.await?);
        assert_eq!(row.read().state, TunnelState::Pending);
        Ok(())
    }

    /// A connection the terminator can't dial closes on the client with no
    /// explanation, so the reason goes on the row while the tunnel stays
    /// `Active`, and the next connection that gets through clears it.
    #[tokio::test]
    async fn unreachable_target_is_reported_on_the_row() -> Result<()> {
        let row = row()?;
        let _ = row.update(|d| {
            d.target_addr = "db.internal:5432".into();
            Ok(())
        });
        let (listener_to, mut listener_requests) = unbounded_channel();
        let (listener_responses, listener_from) = unbounded_channel();
        let (terminator_to, mut terminator_requests) = unbounded_channel();
        let (terminator_responses, terminator_from) = unbounded_channel();
        listener_responses.send(TunnelStreamResponse::Ready)?;
        terminator_responses.send(TunnelStreamResponse::Ready)?;
        tokio::spawn(run_bridge(
            Endpoint {
                to: listener_to,
                from: listener_from,
            },
            Endpoint {
                to: terminator_to,
                from: terminator_from,
            },
            row.clone(),
            TunnelMode::Indirect,
            CancellationToken::new(),
        ));

        let expected = "terminator: db.internal:5432: Connection refused (os error 111)";
        for conn in [1, 2] {
            listener_responses.send(TunnelStreamResponse::Accepted {
                conn,
                peer: "127.0.0.1:1".into(),
            })?;
            assert!(matches!(
                next(&mut terminator_requests).await,
                TunnelStreamRequest::Connect { conn: c } if c == conn
            ));
            terminator_responses.send(TunnelStreamResponse::ConnectFailed {
                conn,
                message: "Connection refused (os error 111)".into(),
            })?;
            assert!(matches!(
                next(&mut listener_requests).await,
                TunnelStreamRequest::Close { conn: c } if c == conn
            ));
            // What the client had already sent is dropped, but not held against
            // its window.
            listener_responses.send(TunnelStreamResponse::Data {
                conn,
                bytes: b"request".to_vec(),
            })?;
            assert!(matches!(
                next(&mut listener_requests).await,
                TunnelStreamRequest::Written { conn: c, bytes: 7 } if c == conn
            ));
        }
        {
            let data = row.read();
            assert_eq!(data.state, TunnelState::Active);
            assert_eq!(data.error.as_deref(), Some(expected));
        }

        listener_responses.send(TunnelStreamResponse::Accepted {
            conn: 3,
            peer: "127.0.0.1:1".into(),
        })?;
        next(&mut terminator_requests).await;
        terminator_responses.send(TunnelStreamResponse::Connected { conn: 3 })?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while row.read().error.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert_eq!(row.read().state, TunnelState::Active);
        Ok(())
    }

    async fn next(rx: &mut UnboundedReceiver<TunnelStreamRequest>) -> TunnelStreamRequest {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("bridge request timed out")
            .expect("bridge hung up")
    }

    /// A client that sends its request and half-closes before the target is
    /// even dialed: the terminator gets the request and then the `Close`, in
    /// that order, and the answer still flows back to the listener after the
    /// listener's side has closed. What either endpoint reports written reaches
    /// the other, which stops sending without it.
    #[tokio::test]
    async fn half_closed_connection_carries_the_answer() -> Result<()> {
        let row = row()?;
        let (listener_to, mut listener_requests) = unbounded_channel();
        let (listener_responses, listener_from) = unbounded_channel();
        let (terminator_to, mut terminator_requests) = unbounded_channel();
        let (terminator_responses, terminator_from) = unbounded_channel();
        listener_responses.send(TunnelStreamResponse::Ready)?;
        terminator_responses.send(TunnelStreamResponse::Ready)?;
        tokio::spawn(run_bridge(
            Endpoint {
                to: listener_to,
                from: listener_from,
            },
            Endpoint {
                to: terminator_to,
                from: terminator_from,
            },
            row.clone(),
            TunnelMode::Indirect,
            CancellationToken::new(),
        ));

        listener_responses.send(TunnelStreamResponse::Accepted {
            conn: 1,
            peer: "127.0.0.1:1".into(),
        })?;
        listener_responses.send(TunnelStreamResponse::Data {
            conn: 1,
            bytes: b"request".to_vec(),
        })?;
        listener_responses.send(TunnelStreamResponse::Closed { conn: 1 })?;
        assert!(matches!(
            next(&mut terminator_requests).await,
            TunnelStreamRequest::Connect { conn: 1 }
        ));

        terminator_responses.send(TunnelStreamResponse::Connected { conn: 1 })?;
        match next(&mut terminator_requests).await {
            TunnelStreamRequest::Data { conn: 1, bytes } => assert_eq!(bytes, b"request"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            next(&mut terminator_requests).await,
            TunnelStreamRequest::Close { conn: 1 }
        ));
        terminator_responses.send(TunnelStreamResponse::Written { conn: 1, bytes: 7 })?;
        assert!(matches!(
            next(&mut listener_requests).await,
            TunnelStreamRequest::Written { conn: 1, bytes: 7 }
        ));

        terminator_responses.send(TunnelStreamResponse::Data {
            conn: 1,
            bytes: b"answer".to_vec(),
        })?;
        terminator_responses.send(TunnelStreamResponse::Closed { conn: 1 })?;
        match next(&mut listener_requests).await {
            TunnelStreamRequest::Data { conn: 1, bytes } => assert_eq!(bytes, b"answer"),
            other => panic!("unexpected {other:?}"),
        }
        listener_responses.send(TunnelStreamResponse::Written { conn: 1, bytes: 6 })?;
        assert!(matches!(
            next(&mut terminator_requests).await,
            TunnelStreamRequest::Written { conn: 1, bytes: 6 }
        ));
        assert!(matches!(
            next(&mut listener_requests).await,
            TunnelStreamRequest::Close { conn: 1 }
        ));
        Ok(())
    }
}
