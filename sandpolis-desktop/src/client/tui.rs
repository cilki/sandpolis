//! Terminal viewer for the desktop subsystem.
//!
//! Mirrors the shell subsystem's `ShellTerminalWidget`: on connect it opens a relayed
//! stream to the agent, decodes incoming frames (via the shared
//! [`DesktopStreamRequester`]) and renders the latest one with `ratatui_image`
//! halfblocks. Typed characters are forwarded to the remote as input events.
//!
//! `run_tui` does not enable mouse capture, so pointer input is not forwarded
//! here (the GUI viewer covers full pointer control).

use image::Rgba;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, StatefulWidget, Widget, WidgetRef};
use ratatui_image::{
    StatefulImage,
    protocol::{StatefulProtocol, StatefulProtocolType, halfblocks::Halfblocks},
};
use sandpolis_client::tui::EventHandler;
use sandpolis_instance::InstanceId;
use sandpolis_instance::network::stream::StreamMessage;
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver, channel};
use tracing::warn;

use crate::session::{
    DesktopStreamColorMode, DesktopStreamCompressionMode, DesktopStreamEvent,
    DesktopStreamInputEvent, DesktopStreamRequest, DesktopStreamRequester, DesktopStreamUpdate,
};

/// Render-time state mutated during the `&self` render pass.
struct RenderState {
    /// Terminal image protocol state for the most recent frame.
    image_state: Option<StatefulProtocol>,
    fps: u32,
    frame_count: u32,
    last_fps_update: Instant,
}

/// An open stream; dropping it closes the stream.
struct Session {
    /// Decoded frames/state from the relayed stream, drained each render.
    events: UnboundedReceiver<DesktopStreamEvent>,
    /// Outbound input/Stop to the agent.
    outbound: Sender<DesktopStreamRequest>,
    /// Remote display dimensions, once known.
    size: Option<(u32, u32)>,
}

/// A terminal desktop viewer for a single agent.
pub struct DesktopViewerWidget {
    instance: InstanceId,
    /// Terminal cell size used to build the image protocol.
    font_size: ratatui_image::FontSize,
    /// The stream being shown, until it ends or the user disconnects.
    session: Mutex<Option<Session>>,
    /// What the status line says while there is no session.
    idle_status: Mutex<String>,
    render: Mutex<RenderState>,
}

impl DesktopViewerWidget {
    pub fn new(instance: InstanceId) -> Self {
        // Query the terminal's cell size for halfblock rendering; fall back to a
        // common 8x16 if the query fails.
        let font_size = ratatui_image::picker::Picker::from_query_stdio()
            .map(|picker| picker.font_size())
            .unwrap_or_else(|_| (8u16, 16u16).into());

        Self {
            instance,
            font_size,
            session: Mutex::new(None),
            idle_status: Mutex::new("Not connected".to_string()),
            render: Mutex::new(RenderState {
                image_state: None,
                fps: 0,
                frame_count: 0,
                last_fps_update: Instant::now(),
            }),
        }
    }

    fn connect(&mut self) {
        let (requester, events) = DesktopStreamRequester::channel();
        let (outbound, outbound_rx) = channel(64);
        let initial = DesktopStreamRequest::Start {
            desktop_uuid: String::new(),
            color_mode: DesktopStreamColorMode::Rgb888,
            compression_mode: DesktopStreamCompressionMode::Zstd,
        };
        spawn_desktop_stream(self.instance, requester, initial, outbound_rx);

        *self.session.lock().unwrap() = Some(Session {
            events,
            outbound,
            size: None,
        });
    }

    fn connected(&self) -> bool {
        self.session.lock().unwrap().is_some()
    }

    fn disconnect(&mut self) {
        if let Some(session) = self.session.lock().unwrap().take() {
            let _ = session.outbound.try_send(DesktopStreamRequest::Stop);
        }
        self.render.lock().unwrap().image_state = None;
        *self.idle_status.lock().unwrap() = "Disconnected".to_string();
    }

    /// Take in what arrived since the last render, and let go of the session if
    /// that includes its end.
    fn update(&self) {
        let mut guard = self.session.lock().unwrap();
        let Some(session) = guard.as_mut() else {
            return;
        };
        let update = DesktopStreamUpdate::drain(&mut session.events);
        let mut render = self.render.lock().unwrap();

        if let Some(reason) = update.ended {
            *guard = None;
            render.image_state = None;
            *self.idle_status.lock().unwrap() = reason;
            return;
        }
        if update.size.is_some() {
            session.size = update.size;
        }
        if let Some(frame) = update.frame
            && let Some(img) = image::RgbaImage::from_raw(frame.width, frame.height, frame.rgba)
        {
            render.frame_count += 1;
            let now = Instant::now();
            if now.duration_since(render.last_fps_update).as_secs() >= 1 {
                render.fps = render.frame_count;
                render.frame_count = 0;
                render.last_fps_update = now;
            }
            render.image_state = Some(StatefulProtocol::new(
                image::DynamicImage::ImageRgba8(img),
                self.font_size,
                Some(Rgba([0, 0, 0, 255])),
                StatefulProtocolType::Halfblocks(Halfblocks::default()),
            ));
        }
    }

    /// Forward an input event to the remote desktop.
    fn send_input(&self, event: DesktopStreamInputEvent) {
        if let Some(session) = self.session.lock().unwrap().as_ref() {
            let _ = session.outbound.try_send(DesktopStreamRequest::Input(event));
        }
    }
}

/// A typed-character input event with no other fields set.
fn input_key_typed(c: char) -> DesktopStreamInputEvent {
    DesktopStreamInputEvent {
        key_pressed: None,
        key_released: None,
        key_typed: Some(c),
        pointer_pressed: None,
        pointer_released: None,
        pointer_x: None,
        pointer_y: None,
        clipboard: None,
    }
}

/// Map a key code to the character it types, if any.
fn key_char(code: KeyCode) -> Option<char> {
    match code {
        KeyCode::Char(c) => Some(c),
        KeyCode::Enter => Some('\n'),
        KeyCode::Tab => Some('\t'),
        _ => None,
    }
}

impl WidgetRef for DesktopViewerWidget {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        self.update();
        let connected = self.connected();

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(4)])
            .split(area);

        let viewer_block = Block::default()
            .title("Desktop Viewer")
            .borders(Borders::ALL)
            .border_style(if connected {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::Red)
            });
        let viewer_inner = viewer_block.inner(chunks[0]);
        viewer_block.render(chunks[0], buf);

        {
            let mut r = self.render.lock().unwrap();
            if let Some(state) = r.image_state.as_mut() {
                StatefulWidget::render(StatefulImage::default(), viewer_inner, buf, state);
            } else {
                let hint = if connected {
                    "Waiting for frames…"
                } else {
                    "Press Space to connect"
                };
                Paragraph::new(hint).render(viewer_inner, buf);
            }
        }

        // Status bar: stream state plus controls.
        let state_line = match self.session.lock().unwrap().as_ref().map(|s| s.size) {
            Some(Some((w, h))) => {
                format!("Streaming {}×{} @ {} fps", w, h, self.render.lock().unwrap().fps)
            }
            Some(None) => "Connecting…".to_string(),
            None => self.idle_status.lock().unwrap().clone(),
        };
        let controls = if connected {
            "Ctrl+C=Disconnect, keys forwarded to remote"
        } else {
            "Space=Connect, q=Quit"
        };
        let status = Paragraph::new(Text::from(vec![
            Line::from(vec![
                Span::styled("Status: ", Style::default().fg(Color::Yellow)),
                Span::raw(state_line),
            ]),
            Line::from(vec![
                Span::styled("Controls: ", Style::default().fg(Color::Cyan)),
                Span::raw(controls),
            ]),
        ]))
        .block(
            Block::default()
                .title("Status")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Blue)),
        );
        status.render(chunks[1], buf);
    }
}

impl EventHandler for DesktopViewerWidget {
    fn handle_event(&mut self, event: Event) -> Option<Event> {
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press {
                // Ctrl+C disconnects; if already disconnected, let it bubble to quit.
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    if self.connected() {
                        self.disconnect();
                        return None;
                    }
                    return Some(event);
                }

                if !self.connected() {
                    if matches!(key.code, KeyCode::Char(' ') | KeyCode::Enter) {
                        self.connect();
                        return None;
                    }
                } else if let Some(c) = key_char(key.code) {
                    // Connected: forward typed characters to the remote desktop.
                    self.send_input(input_key_typed(c));
                    return None;
                }
            }
        // Unconsumed: let `run_tui` handle quit keys (q / Ctrl+C when idle).
        Some(event)
    }
}

/// Open a relayed desktop stream to `instance` and forward outbound requests
/// (input, Stop) over it until the channel closes.
fn spawn_desktop_stream(
    instance: InstanceId,
    requester: DesktopStreamRequester,
    initial: DesktopStreamRequest,
    mut outbound_rx: Receiver<DesktopStreamRequest>,
) {
    let Some(conn) = sandpolis_client::sync::connection() else {
        warn!("No server connection; cannot start desktop stream");
        return;
    };
    sandpolis_client::sync::spawn(async move {
        let (id, msg_tx) = match conn.open_stream_to(instance, requester, initial).await {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %e, "Failed to open desktop stream");
                return;
            }
        };
        while let Some(req) = outbound_rx.recv().await {
            let payload = match serde_cbor::to_vec(&req) {
                Ok(p) => p,
                Err(_) => continue,
            };
            if msg_tx
                .send(StreamMessage::to(id, payload, instance))
                .await
                .is_err()
            {
                break;
            }
        }
        conn.close_stream(id);
    });
}
