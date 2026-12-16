// TODO rename server_selection
use anyhow::Result;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Text},
    widgets::{
        Block, Borders, Clear, ListItem, Paragraph, StatefulWidget, Widget, WidgetRef, Wrap,
    },
};
use ratatui_image::{StatefulImage, protocol::StatefulProtocol};
use sandpolis_client::tui::{
    EventHandler, Panel, help::HelpWidget, loading::LoadingWidget, resident_vec::ResidentVecWidget,
};
use sandpolis_instance::database::Data;
use sandpolis_server::ServerUrl;
use sandpolis_server::login::{LoginPassword, LoginRequest, LoginResponse};
use sandpolis_server::user::UserName;
use sandpolis_server::{ServerManager, client::SavedServerData};
use std::{
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::time::sleep;
use tracing::debug;
use tui_popup::{KnownSize, Popup};
use validator::Validate;

use super::GRAPHICS;

/// The scale the sandpolis emblem is rasterized at for the banner drawn above
/// the server list. Well above the size it's drawn at, so fitting it into the
/// banner area is a downscale.
const BANNER_SCALE: f32 = 3.0;

/// The sandpolis emblem from the `cilki` crate as an image, or `None` if it
/// can't be rasterized. Built from the emblem's own SVG, so nothing is read
/// from disk at runtime.
fn banner_image() -> Option<image::DynamicImage> {
    let banner = cilki::terminal::rasterize(&cilki::emblem::SANDPOLIS, BANNER_SCALE, None);
    if banner.is_none() {
        debug!("Failed to rasterize the sandpolis emblem");
    }
    banner
}

pub struct ServerListWidget {
    state: Arc<RwLock<ServerListWidgetState>>,
    focused: bool,
    server_manager: ServerManager,
    server_list_widget: Arc<RwLock<ResidentVecWidget<SavedServerData>>>,
}

struct ServerListWidgetState {
    default_banner_image: Option<StatefulProtocol>,
    mode: ServerListWidgetMode,
    add_server_widget: AddServerWidget,
    loading_widget: LoadingWidget,
    help_widget: HelpWidget,
}

enum ServerListWidgetMode {
    Normal,
    Adding,
    /// While we're trying to login
    TryingLogin,
    /// Successfully connected to a server
    Connected,
    Selecting,
}

impl ServerListWidget {
    pub fn new(server_manager: ServerManager) -> anyhow::Result<Self> {
        let mut server_list_widget = ResidentVecWidget::builder(server_manager.servers.clone())
            .title("Server Selection")
            .item_renderer(|server_resident| {
                let server_data = server_resident.read();
                let server_item = ServerListItem {
                    address: server_data.address.clone(),
                    status: RwLock::new(ServerListItemStatus::Unknown),
                    ping: RwLock::new(None),
                };
                ListItem::from(&server_item)
            })
            .event_handler(|event, list| {
                if let Event::Key(key) = event
                    && key.kind == KeyEventKind::Press
                {
                    match key.code {
                        KeyCode::Char('j') | KeyCode::Down => {
                            list.select_next();
                            return None;
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            list.select_previous();
                            return None;
                        }
                        _ => {}
                    }
                }
                Some(event)
            })
            .build()?;

        // The list only moves its selection while it has focus, and this
        // widget starts out focused.
        server_list_widget.set_focus(true);

        let state = Arc::new(RwLock::new(ServerListWidgetState {
            default_banner_image: GRAPHICS
                .as_ref()
                .and_then(|picker| Some(picker.new_resize_protocol(banner_image()?))),
            mode: ServerListWidgetMode::Normal,
            add_server_widget: AddServerWidget::default(),
            loading_widget: LoadingWidget::new("Connecting to server..."),
            help_widget: HelpWidget::new(vec![
                (KeyCode::Char('a'), "Add a new server".to_string()),
                (KeyCode::Char('X'), "Remove server".to_string()),
                (KeyCode::Right, "Login".to_string()),
            ]),
        }));

        Ok(Self {
            state,
            focused: true,
            server_manager,
            server_list_widget: Arc::new(RwLock::new(server_list_widget)),
        })
    }
}

impl WidgetRef for ServerListWidget {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        let mut state = self.state.write().unwrap();

        let block = Block::default()
            .borders(Borders::ALL)
            .title("Server Selection");

        let [banner_area, list_area, help_area] = Layout::vertical([
            Constraint::Percentage(30),
            Constraint::Percentage(70),
            Constraint::Length(state.help_widget.height()),
        ])
        .areas(block.inner(area));

        block.render(area, buf);

        // Render banner
        if let Some(ref mut banner_image) = state.default_banner_image {
            StatefulWidget::render(StatefulImage::default(), banner_area, buf, banner_image);
        }

        // Drop the lock before rendering the list widget to avoid deadlock
        drop(state);

        // Check if the list is empty and render instructions
        let server_list_widget = self.server_list_widget.read().unwrap();
        if server_list_widget.is_empty() {
            // Render empty state instructions in the list area
            let empty_message = vec![
                Line::from(""),
                Line::from("No servers configured").gray(),
                Line::from(""),
                Line::from("Press 'a' to add a new server").cyan(),
            ];

            Paragraph::new(empty_message)
                .alignment(Alignment::Center)
                .render(list_area, buf);
        } else {
            // Render server list using ResidentVecWidget
            server_list_widget.render_ref(list_area, buf);
        }
        drop(server_list_widget);

        // Re-acquire lock for remaining rendering
        let mut state = self.state.write().unwrap();

        // Render help
        if self.focused {
            state.help_widget.render_ref(help_area, buf);
        }

        match state.mode {
            // Render dialog if we're in "add" mode
            ServerListWidgetMode::Adding => {
                let popup = Popup::new(state.add_server_widget.clone());
                // Use the full buffer area to center the popup on the entire screen
                Widget::render(popup, buf.area, buf);
            }
            // Render loading dialog during login
            ServerListWidgetMode::TryingLogin => {
                state.loading_widget.update_animation();
                let popup = Popup::new(state.loading_widget.clone());
                // Use the full buffer area to center the popup on the entire screen
                Widget::render(popup, buf.area, buf);
            }
            // Show connected state
            ServerListWidgetMode::Connected => {
                // Display a simple message that we're connected
                let message = vec![
                    Line::from(""),
                    Line::from("Successfully connected!").green(),
                    Line::from(""),
                    Line::from("Agent management coming soon...").gray(),
                    Line::from(""),
                    Line::from("Press Esc to return").cyan(),
                ];

                let [_, popup_area, _] = Layout::vertical([
                    Constraint::Percentage(30),
                    Constraint::Percentage(40),
                    Constraint::Percentage(30),
                ])
                .areas(buf.area);

                // The list underneath would otherwise show through the gaps
                Clear.render(popup_area, buf);
                Paragraph::new(message)
                    .alignment(Alignment::Center)
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .title("Connected")
                            .style(Style::default().white()),
                    )
                    .render(popup_area, buf);
            }
            _ => (),
        }
    }
}

enum ServerListItemStatus {
    Unknown,
    Loading,
    LoginFailed,
    ConnectionFailed,
    /// Some other kind of failure
    Failed,
    Ok,
}

struct ServerListItem {
    address: ServerUrl,
    status: RwLock<ServerListItemStatus>,
    ping: RwLock<Option<u32>>,
}

impl ServerListItem {
    async fn run(&self) {
        loop {
            match *self.status.read().unwrap() {
                ServerListItemStatus::Loading => {}
                ServerListItemStatus::Ok => {
                    sleep(Duration::from_secs(3)).await;
                    // TODO ping
                }
                ServerListItemStatus::ConnectionFailed => {
                    sleep(Duration::from_secs(3)).await;
                    // TODO try again
                }
                _ => {}
            }
        }
    }
}

impl From<&ServerListItem> for ListItem<'_> {
    fn from(item: &ServerListItem) -> Self {
        let mut text = Text::default();

        // Add server name
        text.extend([format!("{}", item.address).blue()]);

        // Add online status
        match &*item.status.read().unwrap() {
            ServerListItemStatus::Loading => text.extend(["Loading".to_string().gray()]),
            ServerListItemStatus::Ok => text.extend(["Online".to_string().green()]),
            ServerListItemStatus::ConnectionFailed => text.extend(["Offline".to_string()]),
            ServerListItemStatus::Failed => text.extend(["Error".to_string().red()]),
            ServerListItemStatus::Unknown => text.extend(["Unknown".to_string().gray()]),
            ServerListItemStatus::LoginFailed => text.extend(["Login failed".to_string().red()]),
        }
        ListItem::new(text)
    }
}

impl EventHandler for ServerListWidget {
    fn handle_event(&mut self, event: Event) -> Option<Event> {
        // Let help widget handle event first (it never consumes)
        let mut state = self.state.write().unwrap();

        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            match state.mode {
                ServerListWidgetMode::Normal => {
                    state.help_widget.handle_event(event.clone())?;

                    match key.code {
                        KeyCode::Char('a') => {
                            state.mode = ServerListWidgetMode::Adding;
                            debug!("Entering add server mode");
                            return None;
                        }
                        KeyCode::Char('X') => {
                            // Remove the currently selected server
                            drop(state);
                            let server_list_widget = self.server_list_widget.read().unwrap();
                            if let Some(selected_server) = server_list_widget.selected() {
                                let server_id = selected_server.read().id();
                                drop(server_list_widget);

                                debug!(server_id = ?server_id, "Removing server");
                                if let Err(e) = self.server_manager.remove_server(server_id) {
                                    debug!(error = %e, "Failed to remove server");
                                }
                            }
                            return None;
                        }
                        KeyCode::Right => {
                            // Login to the currently selected server
                            let server_list_widget = self.server_list_widget.read().unwrap();
                            if let Some(selected_server) = server_list_widget.selected() {
                                let server_data = selected_server.read().clone();
                                drop(server_list_widget);
                                state.mode = ServerListWidgetMode::TryingLogin;
                                drop(state);

                                let server_manager = self.server_manager.clone();
                                let state_clone = self.state.clone();

                                debug!(address = %server_data.address, "Connecting to server");

                                tokio::spawn(async move {
                                    match server_manager.connect(server_data.address.clone()).await
                                    {
                                        Ok(connection) => {
                                            // Requests on this connection carry
                                            // the saved token from the last login.
                                            if server_data.token.is_usable() {
                                                *connection.token.write().unwrap() =
                                                    Some(server_data.token.clone());
                                            }
                                            debug!("Connected successfully");
                                            state_clone.write().unwrap().mode =
                                                ServerListWidgetMode::Connected;
                                        }
                                        Err(e) => {
                                            debug!(error = %e, "Failed to connect to server");
                                            state_clone.write().unwrap().mode =
                                                ServerListWidgetMode::Normal;
                                        }
                                    }
                                });
                            }
                            return None;
                        }
                        _ => {
                            // Delegate navigation events to the ResidentVecWidget
                            drop(state);
                            if let Some(unhandled_event) =
                                self.server_list_widget.write().unwrap().handle_event(event)
                            {
                                return Some(unhandled_event);
                            }
                            return None;
                        }
                    }
                }
                ServerListWidgetMode::TryingLogin => {
                    if key.code == KeyCode::Esc {
                        state.mode = ServerListWidgetMode::Normal;
                        state.add_server_widget = AddServerWidget::default(); // Reset form
                        debug!("Exiting add server mode");
                        return None;
                    }
                }
                ServerListWidgetMode::Adding => match key.code {
                    KeyCode::Esc => {
                        state.mode = ServerListWidgetMode::Normal;
                        state.add_server_widget = AddServerWidget::default(); // Reset form
                        debug!("Exiting add server mode");
                        return None;
                    }
                    KeyCode::Tab => {
                        state.add_server_widget.next_field();
                        return None;
                    }
                    KeyCode::BackTab => {
                        state.add_server_widget.prev_field();
                        return None;
                    }
                    KeyCode::Enter => {
                        if let Ok(form_data) = state.add_server_widget.get_form_data() {
                            state.mode = ServerListWidgetMode::TryingLogin;
                            state.add_server_widget.error = None;

                            let server_manager = self.server_manager.clone();
                            let state = self.state.clone();

                            tokio::spawn(async move {
                                let result = add_server(&server_manager, form_data).await;

                                let mut state = state.write().unwrap();
                                // Esc during the attempt already dismissed the
                                // form, so there's nothing left to report into.
                                if !matches!(state.mode, ServerListWidgetMode::TryingLogin) {
                                    return;
                                }
                                match result {
                                    Ok(()) => {
                                        debug!("Server saved successfully");
                                        state.add_server_widget = AddServerWidget::default();
                                        state.mode = ServerListWidgetMode::Normal;
                                    }
                                    // Back to the form as it was filled in, so
                                    // a typo is a correction away rather than a
                                    // start over.
                                    Err(error) => {
                                        debug!(%error, "Failed to add server");
                                        state.add_server_widget.error = Some(error);
                                        state.mode = ServerListWidgetMode::Adding;
                                    }
                                }
                            });
                        }
                        return None;
                    }
                    KeyCode::Backspace => {
                        state.add_server_widget.handle_backspace();
                        return None;
                    }
                    KeyCode::Delete => {
                        state.add_server_widget.handle_delete();
                        return None;
                    }
                    KeyCode::Left => {
                        state.add_server_widget.move_cursor_left();
                        return None;
                    }
                    KeyCode::Right => {
                        state.add_server_widget.move_cursor_right();
                        return None;
                    }
                    // A Ctrl chord isn't text: typing it into the field would
                    // also keep Ctrl-C from reaching whoever quits on it.
                    KeyCode::Char(ch)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            || key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        state.add_server_widget.handle_char_input(ch);
                        return None;
                    }
                    _ => {}
                },
                ServerListWidgetMode::Connected => {
                    if key.code == KeyCode::Esc {
                        state.mode = ServerListWidgetMode::Normal;
                        return None;
                    }
                }
                // Owns no keys of its own yet, so anything arriving here falls
                // through to whoever owns this widget.
                ServerListWidgetMode::Selecting => {}
            }
        }
        Some(event)
    }
}

impl Panel for ServerListWidget {
    fn set_focus(&mut self, focused: bool) {
        self.focused = focused;
        self.server_list_widget.write().unwrap().set_focus(focused);
    }
}

/// Log in to the server the form names and save it with the token that comes
/// back. The error is worded for the form to show.
async fn add_server(server_manager: &ServerManager, form: ServerFormData) -> Result<(), String> {
    let connection = server_manager
        .connect(form.server_url.clone())
        .await
        .map_err(|e| format!("Connection failed: {e:#}"))?;

    let response = connection
        .login(LoginRequest {
            username: form.username.clone(),
            password: LoginPassword::new(connection.cluster_id, &form.password),
            setup: false,
            totp_token: form.totp,
            lifetime: None,
        })
        .await
        .map_err(|e| format!("Login failed: {e:#}"))?;

    let token = match response {
        LoginResponse::Ok(token) => token,
        LoginResponse::Denied => return Err("Invalid username, password, or code".to_string()),
        LoginResponse::Expired => return Err("Account has expired".to_string()),
        LoginResponse::Invalid => return Err("Invalid login request".to_string()),
        // First-login setup takes a dialog this form doesn't have
        LoginResponse::PasswordSetupRequired { .. } => {
            return Err(format!("{} has not set a password yet", form.username));
        }
        LoginResponse::TotpSetupRequired { .. } => {
            return Err(format!(
                "{} has not enrolled a one-time code yet",
                form.username
            ));
        }
    };

    // Not `save_server`: a server that's already in the list gets its entry
    // refreshed rather than a second one.
    server_manager
        .update_server_token(&form.server_url, form.username, token)
        .map_err(|e| format!("Failed to save server: {e:#}"))
}

/// Byte offset of the `chars`-th character of `s`, or of its end when `s` is
/// shorter than that.
fn byte_offset(s: &str, chars: usize) -> usize {
    s.char_indices().nth(chars).map_or(s.len(), |(i, _)| i)
}

#[derive(Debug, Clone, Default)]
struct AddServerWidget {
    server_url: String,
    username: String,
    password: String,
    totp: String,
    focused_field: FormField,
    /// Where the cursor sits in the focused field, counted in characters (not
    /// bytes, which is what `String` indexes by).
    cursor_position: usize,
    /// Why the last attempt to add the server failed, until the form changes.
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum FormField {
    #[default]
    ServerUrl,
    Username,
    Password,
    Totp,
}

impl AddServerWidget {
    fn next_field(&mut self) {
        self.focused_field = match self.focused_field {
            FormField::ServerUrl => FormField::Username,
            FormField::Username => FormField::Password,
            FormField::Password => FormField::Totp,
            FormField::Totp => FormField::ServerUrl,
        };
        self.update_cursor_position();
    }

    fn prev_field(&mut self) {
        self.focused_field = match self.focused_field {
            FormField::ServerUrl => FormField::Totp,
            FormField::Username => FormField::ServerUrl,
            FormField::Password => FormField::Username,
            FormField::Totp => FormField::Password,
        };
        self.update_cursor_position();
    }

    fn update_cursor_position(&mut self) {
        self.cursor_position = self.current_field_value().chars().count();
    }

    fn current_field_value(&self) -> &str {
        match self.focused_field {
            FormField::ServerUrl => &self.server_url,
            FormField::Username => &self.username,
            FormField::Password => &self.password,
            FormField::Totp => &self.totp,
        }
    }

    fn current_field_value_mut(&mut self) -> &mut String {
        match self.focused_field {
            FormField::ServerUrl => &mut self.server_url,
            FormField::Username => &mut self.username,
            FormField::Password => &mut self.password,
            FormField::Totp => &mut self.totp,
        }
    }

    fn handle_char_input(&mut self, ch: char) {
        // Apply input filtering for TOTP field
        if self.focused_field == FormField::Totp {
            // Only allow numeric characters
            if !ch.is_ascii_digit() {
                return;
            }
            // Limit to 6 characters
            if self.totp.len() >= 6 {
                return;
            }
        }

        let cursor_pos = self.cursor_position;
        let field = self.current_field_value_mut();
        field.insert(byte_offset(field, cursor_pos), ch);
        self.cursor_position += 1;
        self.error = None;
    }

    fn handle_backspace(&mut self) {
        if self.cursor_position > 0 {
            let cursor_pos = self.cursor_position;
            let field = self.current_field_value_mut();
            field.remove(byte_offset(field, cursor_pos - 1));
            self.cursor_position -= 1;
            self.error = None;
        }
    }

    fn handle_delete(&mut self) {
        let cursor_pos = self.cursor_position;
        let field = self.current_field_value_mut();
        let at = byte_offset(field, cursor_pos);
        if at < field.len() {
            field.remove(at);
            self.error = None;
        }
    }

    fn move_cursor_left(&mut self) {
        if self.cursor_position > 0 {
            self.cursor_position -= 1;
        }
    }

    fn move_cursor_right(&mut self) {
        let field_len = self.current_field_value().chars().count();
        if self.cursor_position < field_len {
            self.cursor_position += 1;
        }
    }

    fn validate_totp(&self) -> Result<(), String> {
        let totp_str = self.totp.trim();
        if totp_str.is_empty() {
            return Ok(()); // TOTP is optional
        }

        if totp_str.len() != 6 {
            return Err("TOTP must be exactly 6 digits".to_string());
        }

        if !totp_str.chars().all(|c| c.is_ascii_digit()) {
            return Err("TOTP must contain only numeric characters".to_string());
        }

        Ok(())
    }

    fn get_validation_errors(&self) -> Vec<String> {
        let mut errors = Vec::new();

        if self.server_url.trim().is_empty() {
            errors.push("Server URL is required".to_string());
        } else if let Err(_err) = self.server_url.parse::<ServerUrl>() {
            errors.push("Invalid server URL".to_string());
        }

        if self.username.parse::<UserName>().is_err() {
            errors.push("Username is required".to_string());
        }

        if self.password.trim().is_empty() {
            errors.push("Password is required".to_string());
        }

        if let Err(err) = self.validate_totp() {
            errors.push(err);
        }

        errors
    }

    fn get_form_data(&self) -> Result<ServerFormData> {
        let data = ServerFormData {
            server_url: self.server_url.parse()?,
            username: self.username.parse()?,
            password: self.password.clone(),
            totp: if self.totp.is_empty() {
                None
            } else {
                Some(self.totp.to_string())
            },
        };
        data.validate()?;

        Ok(data)
    }
}

#[derive(Debug, Clone, Validate)]
struct ServerFormData {
    password: String,
    server_url: ServerUrl,
    totp: Option<String>,
    username: UserName,
}

impl KnownSize for AddServerWidget {
    fn width(&self) -> usize {
        60
    }

    fn height(&self) -> usize {
        12
    }
}

impl Widget for AddServerWidget {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.render_ref(area, buf);
    }
}

impl WidgetRef for AddServerWidget {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        let block = Block::default()
            .title("Add Server")
            .borders(Borders::ALL)
            .style(Style::default().white());

        let inner = block.inner(area);
        block.render(area, buf);

        // Layout: 4 form fields, each with a blank row under it, then the
        // instructions. Those get two rows because what goes there — the
        // validation errors, why a login failed — doesn't fit on one.
        let chunks = Layout::vertical([
            Constraint::Length(2), // Server URL
            Constraint::Length(2), // Username
            Constraint::Length(2), // Password
            Constraint::Length(2), // TOTP (optional)
            Constraint::Length(2), // Instructions
        ])
        .split(inner);

        // Render Server URL field
        self.render_field(
            "Server URL",
            &self.server_url,
            FormField::ServerUrl,
            chunks[0],
            buf,
        );

        // Render Username field
        self.render_field(
            "Username",
            &self.username,
            FormField::Username,
            chunks[1],
            buf,
        );

        // Render Password field
        self.render_password_field(chunks[2], buf);

        // Render TOTP field
        self.render_field(
            "TOTP (6 digits)",
            &self.totp,
            FormField::Totp,
            chunks[3],
            buf,
        );

        // Render instructions, validation errors, or why the last attempt failed
        let errors = self.get_validation_errors();
        let text = if let Some(error) = &self.error {
            Line::from(error.clone()).red()
        } else if self.get_form_data().is_ok() {
            Line::from("Enter: Connect  •  Esc: Cancel  •  Tab: Next Field").gray()
        } else if !errors.is_empty() {
            Line::from(format!("Errors: {}", errors.join(", "))).red()
        } else {
            Line::from("Tab: Next Field  •  Esc: Cancel  •  (Enter server URL, username, and password to connect)").gray()
        };

        Paragraph::new(text)
            .wrap(Wrap { trim: true })
            .render(chunks[4], buf);
    }
}

impl AddServerWidget {
    fn render_field(
        &self,
        label: &str,
        value: &str,
        field_type: FormField,
        area: Rect,
        buf: &mut Buffer,
    ) {
        let is_focused = self.focused_field == field_type;
        let style = if is_focused {
            Style::default().white().on_blue()
        } else {
            Style::default().gray()
        };

        // Create display value with cursor if focused
        let display_value = if is_focused {
            let mut chars: Vec<char> = value.chars().collect();
            if self.cursor_position <= chars.len() {
                chars.insert(self.cursor_position, '│');
            }
            chars.into_iter().collect()
        } else {
            value.to_string()
        };

        let chunks = Layout::horizontal([
            Constraint::Length(label.len() as u16 + 2),
            Constraint::Min(1),
        ])
        .split(area);

        // Render label
        Paragraph::new(format!("{}: ", label))
            .style(Style::default().white())
            .render(chunks[0], buf);

        // Render input field
        Paragraph::new(display_value)
            .style(style)
            .render(chunks[1], buf);
    }

    fn render_password_field(&self, area: Rect, buf: &mut Buffer) {
        let is_focused = self.focused_field == FormField::Password;
        let style = if is_focused {
            Style::default().white().on_blue()
        } else {
            Style::default().gray()
        };

        // Mask password with asterisks
        let masked_password = if is_focused {
            let mut masked: Vec<char> = self.password.chars().map(|_| '*').collect();
            if self.cursor_position <= masked.len() {
                masked.insert(self.cursor_position, '│');
            }
            masked.into_iter().collect()
        } else {
            "*".repeat(self.password.chars().count())
        };

        let chunks = Layout::horizontal([
            Constraint::Length(11), // "Password: ".len()
            Constraint::Min(1),
        ])
        .split(area);

        // Render label
        Paragraph::new("Password: ")
            .style(Style::default().white())
            .render(chunks[0], buf);

        // Render masked input field
        Paragraph::new(masked_password)
            .style(style)
            .render(chunks[1], buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEvent;
    use sandpolis_instance::database::{DataCreation, DataIdentifier, DataRevision};
    use sandpolis_server::user::ClientAuthToken;

    fn press(widget: &mut ServerListWidget, code: KeyCode) -> Option<Event> {
        widget.handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn type_text(widget: &mut ServerListWidget, text: &str) {
        for ch in text.chars() {
            assert!(press(widget, KeyCode::Char(ch)).is_none());
        }
    }

    /// Wait for something that lands on another task: the outcome of an
    /// attempt, or the database watcher catching up with a removal.
    async fn eventually(condition: impl Fn() -> bool) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !condition() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }

    /// The saved servers' addresses, in list order.
    fn addresses(server_manager: &ServerManager) -> Vec<String> {
        server_manager
            .servers
            .iter()
            .map(|server| server.read().address.to_string())
            .collect()
    }

    /// A server list over an in-memory client that has `servers` saved and no
    /// realm cert, so nothing it's asked to connect to can be reached.
    async fn widget(servers: &[&str]) -> Result<(ServerListWidget, ServerManager)> {
        let mut options = crate::RuntimeOptions::embedded();
        options.database.storage = None;
        let state = crate::endpoint_state(&options, Vec::new()).await?;

        for address in servers {
            state.server.save_server(SavedServerData {
                address: address.parse()?,
                token: ClientAuthToken::default(),
                user: UserName::default(),
                _id: DataIdentifier::default(),
                _revision: DataRevision::Latest(0),
                _creation: DataCreation::default(),
            })?;
        }

        Ok((
            ServerListWidget::new(state.server.clone())?,
            state.server.clone(),
        ))
    }

    /// The cursor counts characters, so text outside ASCII — a password, most
    /// likely — is edited where the cursor is rather than panicking on a byte
    /// offset that falls inside a character.
    #[test]
    fn form_edits_text_outside_ascii() {
        let mut form = AddServerWidget {
            focused_field: FormField::Password,
            ..Default::default()
        };

        for ch in "pä€s".chars() {
            form.handle_char_input(ch);
        }
        assert_eq!(form.password, "pä€s");
        assert_eq!(form.cursor_position, 4);

        // Backspace takes the whole character before the cursor
        form.move_cursor_left();
        form.handle_backspace();
        assert_eq!(form.password, "päs");
        assert_eq!(form.cursor_position, 2);

        // Insertion and deletion happen at the cursor, mid-string
        form.move_cursor_left();
        form.handle_char_input('ö');
        assert_eq!(form.password, "pöäs");
        form.handle_delete();
        assert_eq!(form.password, "pös");

        // The cursor stops at the last character, not the last byte
        for _ in 0..10 {
            form.move_cursor_right();
        }
        assert_eq!(form.cursor_position, 3);
        form.handle_delete();
        assert_eq!(form.password, "pös");

        // Coming back to the field lands after its last character
        form.next_field();
        form.prev_field();
        assert_eq!(form.cursor_position, 3);
    }

    /// `j` moves the selection, so the keys that act on a server reach more
    /// than the first one.
    #[tokio::test]
    async fn selection_moves_off_the_first_server() -> Result<()> {
        let (mut widget, server_manager) = widget(&["one.example.com", "two.example.com"]).await?;
        let first = widget.server_list_widget.read().unwrap().items()[0]
            .read()
            .address
            .to_string();

        // Down one, then remove what's selected: the first server is what's left
        assert!(press(&mut widget, KeyCode::Char('j')).is_none());
        assert!(press(&mut widget, KeyCode::Char('X')).is_none());

        eventually(|| server_manager.servers.len() == 1).await?;
        assert_eq!(addresses(&server_manager), [first]);
        Ok(())
    }

    /// An attempt that fails comes back to the form, still filled in, saying
    /// why — and saves nothing.
    #[tokio::test]
    async fn failed_add_reports_into_the_form() -> Result<()> {
        let (mut widget, server_manager) = widget(&[]).await?;

        press(&mut widget, KeyCode::Char('a'));
        type_text(&mut widget, "gs.example.com");
        press(&mut widget, KeyCode::Tab);
        type_text(&mut widget, "admin");
        press(&mut widget, KeyCode::Tab);
        type_text(&mut widget, "hunter42");
        press(&mut widget, KeyCode::Enter);

        // No realm cert is loaded, so the attempt fails before it dials
        let state = widget.state.clone();
        eventually(|| {
            !matches!(
                state.read().unwrap().mode,
                ServerListWidgetMode::TryingLogin
            )
        })
        .await?;

        {
            let state = state.read().unwrap();
            assert!(matches!(state.mode, ServerListWidgetMode::Adding));
            let error = state.add_server_widget.error.as_deref().unwrap_or_default();
            assert!(error.starts_with("Connection failed: "), "{error}");
            assert_eq!(state.add_server_widget.server_url, "gs.example.com");
            assert_eq!(state.add_server_widget.password, "hunter42");
        }
        assert!(addresses(&server_manager).is_empty());

        // Editing the form takes the stale error down
        press(&mut widget, KeyCode::Backspace);
        assert!(state.read().unwrap().add_server_widget.error.is_none());
        Ok(())
    }

    /// Ctrl-C isn't typed into the focused field; it's left for the caller,
    /// which quits on it.
    #[tokio::test]
    async fn ctrl_c_passes_through_the_form() -> Result<()> {
        let (mut widget, _) = widget(&[]).await?;
        press(&mut widget, KeyCode::Char('a'));

        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(widget.handle_event(ctrl_c.clone()), Some(ctrl_c));
        assert_eq!(
            widget.state.read().unwrap().add_server_widget.server_url,
            ""
        );
        Ok(())
    }

    /// The connected view says Esc returns to the list, so it has to.
    #[tokio::test]
    async fn esc_leaves_the_connected_view() -> Result<()> {
        let (mut widget, _) = widget(&[]).await?;
        widget.state.write().unwrap().mode = ServerListWidgetMode::Connected;

        assert!(press(&mut widget, KeyCode::Esc).is_none());
        assert!(matches!(
            widget.state.read().unwrap().mode,
            ServerListWidgetMode::Normal
        ));
        Ok(())
    }

    #[test]
    fn banner_is_the_rasterized_emblem() {
        let banner = banner_image().unwrap();
        assert!(banner.width() > 0 && banner.height() > 0);
        // The emblem is an icon beside a word, so it's wider than it is tall
        assert!(banner.width() > banner.height());
    }
}
