// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

mod ipc;

use crate::wayland::{self, WaylandUpdate};
use cctk::sctk::reexports::calloop;
use color_eyre::eyre::WrapErr;
use cosmic_config::{ConfigSet, CosmicConfigEntry};
use cosmic_gpui::{Button, ButtonKind, CosmicTheme, TextInput, TextInputEvent, lookup_icon, rgba};
use cosmic_greeter_config::Config as CosmicGreeterConfig;
use cosmic_greeter_daemon::{AccelConfig, AccelProfile, CosmicCompConfig, InputConfig};
use cosmic_greeter_daemon::{UserData, UserFilter};
use cosmic_randr_shell::{KdlParseWithError, List};
use cosmic_settings_a11y_manager_subscription::{AccessibilityEvent, AccessibilityRequest};
use cosmic_theme::{CosmicPalette, ThemeBuilder};
use freedesktop_desktop_entry::{DesktopEntry, get_languages_from_env};
use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedSender};
use gpui::{
    AnyElement, App, AppContext as _, Context, DisplayId, Entity, QuitMode, RenderImage,
    Subscription, Task, Window, WindowKind, WindowOptions, div,
    layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
    prelude::*,
    px,
};
use greetd_ipc::Request;
use kdl::KdlDocument;
use std::collections::{HashMap, hash_map};
use std::error::Error;
use std::num::NonZeroU32;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, io, process, thread};
use tokio::process::Child;
use tokio::runtime::Handle;
use tracing::metadata::LevelFilter;
use tracing::warn;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};
use zbus::{Connection, proxy};

use crate::common::{self, Status, Wallpapers, decode_avatar};
use crate::fl;
use crate::ui::{self, Field, InputFocus, MenuItem, Screens};

/// What picking a menu item does.
type Choose = Box<dyn Fn(&mut Greeter, &mut Context<Greeter>)>;

/// How long the restart and shut down dialogs wait before going ahead.
const DIALOG_TIMEOUT: Duration = Duration::from_secs(60);

#[proxy(
    interface = "com.system76.CosmicGreeter",
    default_service = "com.system76.CosmicGreeter",
    default_path = "/com/system76/CosmicGreeter"
)]
trait Greeter {
    async fn get_user_data(&self) -> Result<String, zbus::Error>;
}

async fn user_data_dbus() -> Result<Vec<UserData>, Box<dyn Error>> {
    let connection = Connection::system().await?;

    // `dbus_proxy` macro creates `MyGreaterProxy` based on `Notifications` trait.
    let proxy = GreeterProxy::new(&connection).await?;
    let reply = proxy.get_user_data().await?;

    let user_datas: Vec<UserData> = ron::from_str(&reply)?;
    Ok(user_datas)
}

async fn user_data_fallback() -> Vec<UserData> {
    let user_filter = UserFilter::new().await;

    // The pwd::Passwd method is unsafe (but not labelled as such) due to using global state (libc pwent functions).
    /* unsafe */
    {
        pwd::Passwd::iter()
            .filter(|user| user_filter.filter(user))
            .map(UserData::from)
            .collect()
    }
}

pub fn main() -> Result<(), Box<dyn Error>> {
    color_eyre::install().wrap_err("failed to install color_eyre error handler")?;

    let trace = tracing_subscriber::registry();
    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::WARN.into())
        .from_env_lossy();

    #[cfg(feature = "systemd")]
    if let Ok(journald) = tracing_journald::layer() {
        trace
            .with(journald)
            .with(env_filter)
            .try_init()
            .wrap_err("failed to initialize logger")?;
    } else {
        trace
            .with(fmt::layer())
            .with(env_filter)
            .try_init()
            .wrap_err("failed to initialize logger")?;
        warn!("failed to connect to journald")
    }

    #[cfg(not(feature = "systemd"))]
    trace
        .with(fmt::layer())
        .with(env_filter)
        .try_init()
        .wrap_err("failed to initialize logger")?;

    crate::localize::localize();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .wrap_err("failed to start the async runtime")?;
    let mut user_datas = match runtime.block_on(user_data_dbus()) {
        Ok(ok) => ok,
        Err(err) => {
            tracing::error!("failed to load user data from daemon: {}", err);
            runtime.block_on(user_data_fallback())
        }
    };

    // Sort user data by uid
    user_datas.sort_by_key(|a| a.uid);
    let (mut greeter_config, greeter_config_handler) = CosmicGreeterConfig::load();
    // Filter out users that were removed from the system since the last time we loaded config
    greeter_config.users.retain(|uid, _| {
        user_datas
            .binary_search_by(|probe| probe.uid.cmp(&uid.get()))
            .is_ok()
    });

    enum SessionType {
        X11,
        Wayland,
    }

    let session_dirs = xdg::BaseDirectories::with_prefix("wayland-sessions")
        .get_data_dirs()
        .into_iter()
        .map(|dir| (dir, SessionType::Wayland))
        .chain(
            xdg::BaseDirectories::with_prefix("xsessions")
                .get_data_dirs()
                .into_iter()
                .map(|dir| (dir, SessionType::X11)),
        );

    let sessions = {
        let mut sessions = HashMap::new();
        let locales = get_languages_from_env();
        for (session_dir, session_type) in session_dirs {
            let read_dir = match fs::read_dir(&session_dir) {
                Ok(ok) => ok,
                Err(err) => {
                    tracing::warn!(
                        "failed to read session directory {:?}: {:?}",
                        session_dir,
                        err
                    );
                    continue;
                }
            };

            for dir_entry_res in read_dir {
                let dir_entry = match dir_entry_res {
                    Ok(ok) => ok,
                    Err(err) => {
                        tracing::warn!(
                            "failed to read session directory {:?} entry: {:?}",
                            session_dir,
                            err
                        );
                        continue;
                    }
                };

                let entry = match DesktopEntry::from_path(dir_entry.path(), Some(&locales)) {
                    Ok(ok) => ok,
                    Err(err) => {
                        tracing::warn!(
                            "failed to read session file {:?}: {:?}",
                            dir_entry.path(),
                            err
                        );
                        continue;
                    }
                };

                let name = match entry.name(&locales) {
                    Some(some) => some,
                    None => {
                        tracing::warn!(
                            "failed to read session file {:?}: no Desktop Entry/Name attribute",
                            dir_entry.path()
                        );
                        continue;
                    }
                };

                let exec = match entry.exec() {
                    Some(some) => some,
                    None => {
                        tracing::warn!(
                            "failed to read session file {:?}: no Desktop Entry/Exec attribute",
                            dir_entry.path()
                        );
                        continue;
                    }
                };

                let mut command = Vec::new();
                let mut env = Vec::new();
                match session_type {
                    SessionType::X11 => {
                        //TODO: xinit may be better, but more complicated to set up
                        command.push("startx".to_string());
                        env.push("XDG_SESSION_TYPE=x11".to_string());
                    }
                    SessionType::Wayland => {
                        env.push("XDG_SESSION_TYPE=wayland".to_string());
                    }
                };

                if let Some(desktop_names) = entry
                    .groups
                    .desktop_entry()
                    .and_then(|g| g.entry("DesktopNames"))
                {
                    env.push(format!("XDG_CURRENT_DESKTOP={desktop_names}"));
                    if let Some(name) = desktop_names.split(':').next() {
                        env.push(format!("XDG_SESSION_DESKTOP={name}"));
                    }
                }

                // Session exec may contain environmental variables
                command.push("/usr/bin/env".to_string());

                // To ensure the env is set correctly, we also set it in the session command
                for arg in env.iter() {
                    command.push(arg.clone());
                }

                match shlex::split(exec) {
                    Some(args) => {
                        for arg in args {
                            command.push(arg)
                        }
                    }
                    None => {
                        tracing::warn!(
                            "failed to parse session file {:?} Exec field {:?}",
                            dir_entry.path(),
                            exec
                        );
                        continue;
                    }
                };

                tracing::info!("session {} using command {:?} env {:?}", name, command, env);
                if let Some(some) = sessions.insert(name.to_string(), (command, env)) {
                    tracing::warn!("session {} overwrote old command {:?}", name, some);
                }
            }
        }
        sessions
    };

    match process::Command::new("cosmic-osk")
        .arg("overlay")
        .env("RUST_LOG", "cosmic_osk=info")
        .spawn()
    {
        Ok(mut child) => {
            thread::spawn(move || match child.wait() {
                Ok(status) => tracing::warn!("cosmic-osk exited: {}", status),
                Err(err) => tracing::error!("failed to wait on cosmic-osk: {}", err),
            });
        }
        Err(err) => {
            tracing::error!("failed to spawn cosmic-osk: {}", err);
        }
    }

    let user_icons = user_datas
        .iter_mut()
        .map(|data| data.icon_opt.take().and_then(|bytes| decode_avatar(&bytes)))
        .collect();
    #[cfg(feature = "logind")]
    let logind_available = crate::logind::is_available();
    #[cfg(not(feature = "logind"))]
    let logind_available = false;
    let flags = Flags {
        user_icons,
        user_datas,
        sessions,
        greeter_config,
        greeter_config_handler,
        logind_available,
    };

    let handle = runtime.handle().clone();
    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            CosmicTheme::init(cx);
            ui::bind_keys(cx);
            let (sender, mut messages) = mpsc::unbounded();
            let greeter = cx.new(|cx| Greeter::new(flags, handle, sender, cx));
            greeter.update(cx, |greeter, cx| greeter.sync_screens(cx));
            cx.observe_displays({
                let greeter = greeter.downgrade();
                move |_, cx| {
                    greeter
                        .update(cx, |greeter, cx| {
                            greeter.sync_screens(cx);
                            greeter.apply_display_config();
                        })
                        .ok();
                }
            })
            .detach();
            cx.spawn(async move |cx| {
                while let Some(message) = messages.next().await {
                    greeter.update(cx, |greeter, cx| greeter.update(message, cx));
                }
            })
            .detach();
        });

    Ok(())
}

pub struct Flags {
    user_datas: Vec<UserData>,
    user_icons: Vec<Option<Arc<RenderImage>>>,
    sessions: HashMap<String, (Vec<String>, Vec<String>)>,
    greeter_config: CosmicGreeterConfig,
    greeter_config_handler: Option<cosmic_config::Config>,
    logind_available: bool,
}

#[derive(Clone, Debug)]
pub enum SocketState {
    /// Opening GREETD_SOCK
    Pending,
    /// GREETD_SOCK is open
    Open,
    /// No GREETD_SOCK variable set
    NotSet,
    /// Failed to open GREETD_SOCK
    Error(Arc<io::Error>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Power {
    Restart,
    Shutdown,
}

struct Dialog {
    power: Power,
    since: Instant,
    /// Counts the dialog down.
    _heartbeat: Task<()>,
}

impl Dialog {
    fn remaining(&self) -> Option<Duration> {
        DIALOG_TIMEOUT.checked_sub(self.since.elapsed())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Dropdown {
    Accessibility,
    Keyboard,
    User,
    Session,
}

struct NameIndexPair {
    /// Selected username
    username: String,
    /// Index of the [`UserData`] for the selected username
    data_idx: Option<usize>,
}

pub enum Message {
    Status(common::Event),
    Question {
        text: String,
        secret: bool,
    },
    /// Non-fatal error message from PAM (`PAM_ERROR_MSG`), reported by greetd as an auth
    /// message of type `Error`. Unlike [`Message::Error`] the conversation stays alive.
    AuthError(String),
    /// Non-fatal info message from PAM (`PAM_TEXT_INFO`), reported by greetd as an auth
    /// message of type `Info`. Unlike [`Message::Error`], the conversation stays alive.
    AuthInfo(String),
    Error(String),
    Exit,
    /// Available outputs from cosmic-randr.
    Randr(Result<List, cosmic_randr_shell::Error>),
    Login,
    Reconnect,
    Socket(SocketState),
    Wayland(WaylandUpdate),
}

/// The question on screen.
struct Prompt {
    field: Field,
    _subscription: Subscription,
}

#[derive(Default)]
struct Accessibility {
    wayland_sender: Option<calloop::channel::Sender<AccessibilityRequest>>,

    state: cosmic_settings_daemon_config::greeter::GreeterAccessibilityState,
    helper: Option<cosmic_config::Config>,

    screen_reader: Option<Child>,
    magnifier: bool,
    high_contrast: bool,
    invert_colors: bool,
}

pub struct Greeter {
    flags: Flags,
    status: Status,
    wallpapers: Wallpapers,
    screens: Screens,
    runtime: Handle,
    greetd: tokio::sync::mpsc::UnboundedSender<Request>,
    socket_state: SocketState,
    usernames: Vec<(String, String)>,
    selected_username: NameIndexPair,
    session_names: Vec<String>,
    selected_session: String,
    dialog: Option<Dialog>,
    dropdown: Option<Dropdown>,
    /// The input for a name typed by hand, while one is being typed.
    entering_name: Option<(Entity<TextInput>, Subscription)>,
    theme_builder: ThemeBuilder,
    randr_list: Option<List>,
    accessibility: Accessibility,
    prompt: Option<Prompt>,
    error: Option<String>,
    authenticating: bool,
    auth_infos: Vec<String>,
}

/// Applies a display configuration via `cosmic-randr`.
async fn exec_randr(user_config: List) {
    let mut task = tokio::process::Command::new("cosmic-randr");
    task.arg("kdl");
    task.stdin(Stdio::piped());
    let Ok(mut p) = task.spawn() else {
        return;
    };

    let kdl_doc = KdlDocument::from(user_config).to_string();
    use tokio::io::AsyncWriteExt;

    if let Some(mut stdin) = p.stdin.take() {
        if let Err(err) = stdin.write_all(kdl_doc.as_bytes()).await {
            tracing::error!("Failed to write KDL to stdin: {err:?}");
        }
        if let Err(err) = stdin.flush().await {
            tracing::error!("Failed to flush stdin: {err:?}");
        }
    }
    tracing::debug!("executing {task:?}");
    let status = p.wait().await;
    if let Err(err) = status {
        tracing::error!("Randr error: {err:?}");
    }
}

fn with_explicit_defaults(mut config: InputConfig) -> InputConfig {
    if config.acceleration.is_none() {
        config.acceleration = Some(AccelConfig {
            profile: Some(AccelProfile::Adaptive),
            speed: 0.0,
        });
    }
    if config.left_handed.is_none() {
        config.left_handed = Some(false);
    }
    config
}

impl Greeter {
    fn new(
        flags: Flags,
        runtime: Handle,
        sender: UnboundedSender<Message>,
        cx: &mut Context<Self>,
    ) -> Self {
        let status = Status::new(&runtime, &sender, Message::Status);

        let (greetd, requests) = tokio::sync::mpsc::unbounded_channel();
        runtime.spawn(ipc::run(sender.clone(), requests));

        let (a11y_tx, mut a11y_rx) = mpsc::unbounded();
        runtime.spawn(wayland::watch_a11y(a11y_tx));
        runtime.spawn(async move {
            while let Some(update) = a11y_rx.next().await {
                if sender.unbounded_send(Message::Wayland(update)).is_err() {
                    break;
                }
            }
        });

        //TODO: use full_name?
        let mut usernames: Vec<_> = flags
            .user_datas
            .iter()
            .map(|x| (x.name.clone(), x.full_name.clone()))
            .collect();
        usernames.sort_by(|a, b| a.1.cmp(&b.1));

        let last_user = flags.greeter_config.last_user.as_ref();

        let (username, uid) = last_user
            .and_then(|last_user| {
                flags
                    .user_datas
                    .iter()
                    .find(|d| d.uid == last_user.get())
                    .map(|x| (x.name.clone(), NonZeroU32::new(x.uid)))
            })
            .or_else(|| {
                flags
                    .user_datas
                    .first()
                    .map(|x| (x.name.clone(), NonZeroU32::new(x.uid)))
            })
            .unwrap_or_default();

        let mut session_names: Vec<_> = flags.sessions.keys().map(|x| x.to_string()).collect();
        session_names.sort();

        let selected_session = uid
            .and_then(|uid| {
                flags
                    .greeter_config
                    .users
                    .get(&uid)
                    .and_then(|user| user.last_session.clone())
            })
            .or_else(|| session_names.first().cloned())
            .unwrap_or_default();
        let data_idx = flags.user_datas.iter().position(|d| d.name == username);
        let selected_username = NameIndexPair { username, data_idx };
        let accessibility = Accessibility {
            helper: cosmic_settings_daemon_config::greeter::GreeterAccessibilityState::config()
                .ok(),
            ..Default::default()
        };

        let mut greeter = Greeter {
            flags,
            status,
            wallpapers: Wallpapers::default(),
            screens: Screens::default(),
            runtime,
            greetd,
            socket_state: SocketState::Pending,
            usernames,
            selected_username,
            session_names,
            selected_session,
            dialog: None,
            dropdown: None,
            entering_name: None,
            accessibility,
            theme_builder: Default::default(),
            randr_list: None,
            prompt: None,
            error: None,
            authenticating: false,
            auth_infos: Vec::new(),
        };
        greeter.update_user_data(cx);
        greeter
    }

    fn selected_user(&self) -> Option<&UserData> {
        self.selected_username
            .data_idx
            .and_then(|i| self.flags.user_datas.get(i))
    }

    /// Send a [`Request`] to the greetd IPC task.
    fn send_request(&self, request: Request) {
        _ = self.greetd.send(request);
    }

    fn apply_input_settings(&self) {
        let Some(user_data) = self.selected_user() else {
            return;
        };

        let handler = match cosmic_config::Config::new(
            "com.system76.CosmicComp",
            CosmicCompConfig::VERSION,
        ) {
            Ok(handler) => handler,
            Err(err) => {
                tracing::error!("failed to open cosmic-comp config: {err}");
                return;
            }
        };

        let input_default = with_explicit_defaults(user_data.input_default.clone());
        let input_touchpad = with_explicit_defaults(user_data.input_touchpad.clone());

        if let Err(err) = handler.set("input_default", &input_default) {
            tracing::error!("failed to set input_default: {err}");
        }
        if let Err(err) = handler.set("input_touchpad", &input_touchpad) {
            tracing::error!("failed to set input_touchpad: {err}");
        }
        if let Err(err) = handler.set("keyboard_config", &user_data.keyboard_config) {
            tracing::error!("failed to set keyboard_config: {err}");
        }
    }

    /// Takes on the selected user's wallpaper, layouts, theme and displays.
    fn update_user_data(&mut self, cx: &mut Context<Self>) {
        let Some(user_data) = self
            .selected_username
            .data_idx
            .and_then(|i| self.flags.user_datas.get(i))
        else {
            return;
        };

        self.wallpapers.load(user_data, cx);
        self.status.update_layouts(user_data);

        if let Some(builder) = &user_data.theme_builder_opt {
            self.theme_builder = builder.clone();
        }
        self.accessibility.magnifier = user_data.accessibility_zoom.start_on_login;
        if let Some(theme) = &user_data.theme_opt {
            self.accessibility.high_contrast = theme.is_high_contrast;
            common::use_theme(theme.clone(), cx);
        }
        self.apply_input_settings();
        self.randr_list = None;
        self.list_displays(cx);
    }

    fn list_displays(&self, cx: &mut Context<Self>) {
        let listed = self.runtime.spawn(cosmic_randr_shell::list());
        cx.spawn(async move |greeter, cx| {
            if let Ok(randr) = listed.await {
                greeter
                    .update(cx, |greeter, cx| greeter.update(Message::Randr(randr), cx))
                    .ok();
            }
        })
        .detach();
    }

    /// Picks the user's saved arrangement for the displays now connected.
    fn apply_display_config(&self) {
        let (Some(outputs), Some(user_data)) = (&self.randr_list, self.selected_user()) else {
            return;
        };
        let mut list: Option<List> = None;
        'outer: for configured_list in user_data
            .kdl_output_lists
            .iter()
            .filter_map(|s| match KdlDocument::parse(s) {
                Ok(doc) => Some(doc),
                Err(err) => {
                    tracing::warn!("Invalid output KDL {err:?}");
                    None
                }
            })
            .map(|kdl| match List::try_from(kdl) {
                Ok(list) => list,
                Err(KdlParseWithError { list, errors }) => {
                    for err in errors {
                        tracing::warn!("KDL output error: {err:?}");
                    }
                    list
                }
            })
        {
            if configured_list.outputs.len() != outputs.outputs.len() {
                continue;
            }

            for o in outputs.outputs.values() {
                if configured_list.outputs.values().all(|configured| {
                    configured.name != o.name
                        || configured.make != o.make
                        || configured.model != o.model
                }) {
                    continue 'outer;
                }
            }
            if list
                .as_ref()
                .is_none_or(|old| old.outputs.len() < configured_list.outputs.len())
            {
                list = Some(configured_list);
            }
        }
        if let Some(list) = list {
            self.runtime.spawn(exec_randr(list));
        } else {
            tracing::warn!("Failed to apply user display config");
        }
    }

    fn sync_screens(&mut self, cx: &mut Context<Self>) {
        let mut screens = std::mem::take(&mut self.screens);
        screens.sync(
            |display| WindowOptions {
                titlebar: None,
                display_id: Some(display),
                app_id: Some("com.system76.CosmicGreeter".into()),
                kind: WindowKind::LayerShell(LayerShellOptions {
                    namespace: "cosmic-greeter".into(),
                    layer: Layer::Top,
                    keyboard_interactivity: KeyboardInteractivity::Exclusive,
                    anchor: Anchor::TOP | Anchor::LEFT | Anchor::BOTTOM | Anchor::RIGHT,
                    exclusive_zone: Some(px(-1.)),
                    ..Default::default()
                }),
                // All four edges are anchored, so the compositor picks the size.
                window_bounds: Some(gpui::WindowBounds::Windowed(Default::default())),
                ..Default::default()
            },
            Screen::new,
            |greeter| &mut greeter.screens,
            cx,
        );
        self.screens = screens;
    }

    fn update(&mut self, message: Message, cx: &mut Context<Self>) {
        match message {
            Message::Status(event) => self.status.handle(event),
            Message::Socket(socket_state) => {
                self.socket_state = socket_state;
                if let SocketState::Open = &self.socket_state {
                    self.auth_infos.clear();
                    // When socket is opened, send create session
                    self.send_request(Request::CreateSession {
                        username: self.selected_username.username.clone(),
                    });
                }
            }
            Message::Question { text, secret } => {
                self.authenticating = false;
                let (field, subscription) = Field::new(text, secret, cx, Self::submit);
                self.prompt = Some(Prompt {
                    field,
                    _subscription: subscription,
                });
            }
            Message::AuthError(error) => {
                self.error = Some(error);
                if self.authenticating {
                    // Cancel failed password session so pam_faillock records the attempt.
                    self.authenticating = false;
                    self.send_request(Request::CancelSession);
                } else {
                    // The conversation continues, so acknowledge like any other
                    // non-interactive auth message rather than cancelling the session.
                    self.send_request(Request::PostAuthMessageResponse { response: None });
                }
            }
            Message::AuthInfo(info) => {
                // Repeated prompts (e.g. fingerprint retries) send the same text again.
                if self.auth_infos.last() != Some(&info) {
                    self.auth_infos.push(info);
                }
                // A previous "wrong password" error is misleading once PAM explains
                // the situation itself (e.g. account locked).
                self.error = None;
                self.send_request(Request::PostAuthMessageResponse { response: None });
            }
            Message::Login => self.login(cx),
            Message::Error(error) => {
                self.error = Some(error);
                self.authenticating = false;

                self.send_request(Request::CancelSession);
            }
            Message::Reconnect => self.update_user_data(cx),
            Message::Exit => {
                self.screens.close(cx);
                cx.quit();
            }
            Message::Randr(Ok(list)) => {
                self.randr_list = Some(list);
                self.apply_display_config();
            }
            Message::Randr(Err(err)) => tracing::error!("Randr error: {err}"),
            Message::Wayland(update) => self.wayland_update(update),
        }
        cx.notify();
    }

    fn login(&mut self, cx: &mut Context<Self>) {
        self.prompt = None;
        self.error = None;
        self.authenticating = false;

        if !self.flags.sessions.contains_key(&self.selected_session)
            && let Some(first) = self.flags.sessions.keys().min()
        {
            self.selected_session = first.clone();
        }

        match self.flags.sessions.get(&self.selected_session).cloned() {
            Some((cmd, env)) => {
                self.send_request(Request::StartSession { cmd, env });
                self.save_choice();
            }
            None => {
                let error = format!("session {:?} not found", self.selected_session);
                self.update(Message::Error(error), cx);
            }
        }
    }

    /// Remembers the user and their session for next time.
    fn save_choice(&mut self) {
        let Some(user_entry) = self.selected_username.data_idx.and_then(|i| {
            self.flags
                .user_datas
                .get(i)
                .and_then(|UserData { uid, .. }| {
                    NonZeroU32::new(*uid).map(|uid| self.flags.greeter_config.users.entry(uid))
                })
        }) else {
            tracing::error!(
                "Couldn't find user: {:?} {:?}",
                self.selected_username.username,
                self.selected_username.data_idx,
            );
            return;
        };

        let Some(handler) = self.flags.greeter_config_handler.as_mut() else {
            tracing::error!(
                "Failed to update config for {} (UID: {}): no config handler",
                self.selected_username.username,
                user_entry.key()
            );
            return;
        };

        let uid = *user_entry.key();
        self.flags.greeter_config.last_user = Some(uid);
        if let Err(err) = handler.set("last_user", self.flags.greeter_config.last_user) {
            tracing::error!(
                "Failed to set {:?} as last user: {:?}",
                self.flags.greeter_config.last_user,
                err
            );
        }
        match user_entry {
            hash_map::Entry::Vacant(entry) => {
                let last_session = Some(self.selected_session.clone());
                entry.insert(cosmic_greeter_config::user::UserState { uid, last_session });
            }
            hash_map::Entry::Occupied(mut entry) => {
                let last_session = entry.get_mut().last_session.as_mut();
                if last_session
                    .as_ref()
                    .is_some_and(|session| session.as_str() == self.selected_session)
                {
                    return;
                }
                if let Some(session) = last_session {
                    self.selected_session.clone_into(session);
                } else {
                    let last_session = Some(self.selected_session.clone());
                    entry.insert(cosmic_greeter_config::user::UserState { uid, last_session });
                }
            }
        }

        // xxx Not sure why this doesn't work unless the handler is used directly
        // if let Err(err) = self
        //     .flags
        //     .greeter_config
        //     .set_users(&handler, self.flags.greeter_config.users.clone())
        if let Err(err) = handler.set("users", &self.flags.greeter_config.users) {
            tracing::error!(
                "Failed to set {} as last selected session for {} (UID: {}): {:?}",
                self.selected_session,
                self.selected_username.username,
                uid,
                err
            );
        }
    }

    /// Sends the answer in the field to greetd.
    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.authenticating {
            return;
        }
        let Some(prompt) = &self.prompt else {
            return;
        };
        let response = prompt.field.input.read(cx).text().to_string();
        if response.is_empty() {
            return;
        }
        prompt.field.input.update(cx, |input, cx| input.clear(cx));
        self.error = None;
        self.authenticating = true;
        self.send_request(Request::PostAuthMessageResponse {
            response: Some(response),
        });
        cx.notify();
    }

    fn enter_name(&mut self, cx: &mut Context<Self>) {
        self.dropdown = None;
        let input = cx.new(|cx| TextInput::new(fl!("type-username"), cx));
        let subscription = cx.subscribe(&input, |greeter, input, event, cx| {
            if *event == TextInputEvent::Submitted {
                let username = input.read(cx).text().to_string();
                greeter.choose_user(username, cx);
            }
        });
        self.entering_name = Some((input, subscription));
        cx.notify();
    }

    fn choose_user(&mut self, username: String, cx: &mut Context<Self>) {
        self.dropdown = None;
        if self.entering_name.is_some() || username != self.selected_username.username {
            self.entering_name = None;
            self.authenticating = false;
            self.error = None;
            self.auth_infos.clear();
            let data_idx = self
                .flags
                .user_datas
                .iter()
                .position(|d| d.name == username);
            self.selected_username = NameIndexPair { username, data_idx };
            if let Some(session) = data_idx
                .and_then(|i| self.flags.user_datas.get(i))
                .and_then(|data| NonZeroU32::new(data.uid))
                .and_then(|uid| self.flags.greeter_config.users.get(&uid))
                .and_then(|conf| conf.last_session.as_deref())
            {
                session.clone_into(&mut self.selected_session);
            };
            if let SocketState::Open = &self.socket_state {
                self.prompt = None;
                self.send_request(Request::CancelSession);
            }
            self.update_user_data(cx);
        }
        cx.notify();
    }

    fn ask_power(&mut self, power: Power, cx: &mut Context<Self>) {
        self.dropdown = None;
        let heartbeat = cx.spawn(async move |greeter, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let ticked = greeter.update(cx, |greeter, cx| {
                    if greeter
                        .dialog
                        .as_ref()
                        .is_some_and(|dialog| dialog.remaining().is_none())
                    {
                        greeter.confirm_power(cx);
                    }
                    cx.notify();
                });
                if ticked.is_err() {
                    break;
                }
            }
        });
        self.dialog = Some(Dialog {
            power,
            since: Instant::now(),
            _heartbeat: heartbeat,
        });
        cx.notify();
    }

    fn confirm_power(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        #[cfg(feature = "logind")]
        self.runtime.spawn(async move {
            let done = match dialog.power {
                Power::Restart => crate::logind::reboot().await,
                Power::Shutdown => crate::logind::power_off().await,
            };
            if let Err(err) = done {
                tracing::error!("failed to {:?}: {err:?}", dialog.power);
            }
        });
        cx.notify();
    }

    fn suspend(&self) {
        #[cfg(feature = "logind")]
        self.runtime.spawn(async {
            if let Err(err) = crate::logind::suspend().await {
                tracing::error!("failed to suspend: {:?}", err);
            }
        });
    }

    fn toggle_screen_reader(&mut self) {
        let enabled = self.accessibility.screen_reader.is_none();
        // Spawning needs the runtime.
        let _runtime = self.runtime.enter();
        if enabled {
            self.accessibility.screen_reader = tokio::process::Command::new("orca").spawn().ok();
        } else if let Some(mut c) = self.accessibility.screen_reader.take() {
            self.runtime.spawn(async move {
                if let Err(err) = c.kill().await {
                    tracing::error!("Failed to stop screen reader: {err:?}");
                }
            });
        }

        if let Some(helper) = self.accessibility.helper.as_ref() {
            _ = self
                .accessibility
                .state
                .set_screen_reader(helper, Some(enabled));
        }
    }

    fn toggle_magnifier(&mut self) {
        let enabled = !self.accessibility.magnifier;
        if let Some(tx) = &self.accessibility.wayland_sender {
            self.accessibility.magnifier = enabled;
            let _ = tx.send(AccessibilityRequest::Magnifier(enabled));
            if let Some(helper) = self.accessibility.helper.as_ref() {
                _ = self
                    .accessibility
                    .state
                    .set_magnifier(helper, Some(enabled));
            }
        } else {
            self.accessibility.magnifier = false;
        }
    }

    fn toggle_high_contrast(&mut self, cx: &mut App) {
        let enabled = !self.accessibility.high_contrast;
        self.accessibility.high_contrast = enabled;

        if let Some(helper) = self.accessibility.helper.as_ref() {
            _ = self
                .accessibility
                .state
                .set_high_contrast(helper, Some(enabled));
        }
        common::use_theme(high_contrast_theme(&self.theme_builder, enabled), cx);
    }

    fn toggle_invert_colors(&mut self) {
        let enabled = !self.accessibility.invert_colors;
        if let Some(tx) = &self.accessibility.wayland_sender {
            self.accessibility.invert_colors = enabled;
            let _ = tx.send(AccessibilityRequest::ScreenFilter {
                inverted: enabled,
                filter: None,
            });
            if let Some(helper) = self.accessibility.helper.as_ref() {
                _ = self
                    .accessibility
                    .state
                    .set_invert_colors(helper, Some(enabled));
            }
        } else {
            self.accessibility.invert_colors = false;
        }
    }

    fn wayland_update(&mut self, update: WaylandUpdate) {
        match update {
            WaylandUpdate::Errored => {
                let _ = self.accessibility.wayland_sender.take();
                self.accessibility.magnifier = false;
                self.accessibility.invert_colors = false;
            }
            WaylandUpdate::State(AccessibilityEvent::Bound(_)) => {}
            WaylandUpdate::State(AccessibilityEvent::Magnifier(enabled)) => {
                self.accessibility.magnifier = enabled;
            }
            WaylandUpdate::State(AccessibilityEvent::ScreenFilter { inverted, .. }) => {
                self.accessibility.invert_colors = inverted;
            }
            WaylandUpdate::State(AccessibilityEvent::Closed) => {
                self.accessibility.wayland_sender = None;
            }
            WaylandUpdate::Started(tx) => {
                let _ = tx.send(AccessibilityRequest::ScreenFilter {
                    inverted: self.accessibility.invert_colors,
                    filter: None,
                });
                let _ = tx.send(AccessibilityRequest::Magnifier(
                    self.accessibility.magnifier,
                ));

                self.accessibility.wayland_sender = Some(tx);
            }
        }
    }

    /// A button which opens `dropdown`, with its menu while it is open.
    fn menu_button(
        &self,
        greeter: &Entity<Self>,
        dropdown: Dropdown,
        (id, icon, hint): (&'static str, &str, String),
        items: impl FnOnce() -> Vec<MenuItem>,
        cx: &App,
    ) -> gpui::Div {
        let greeter = greeter.clone();
        let button = ui::icon_button(
            id,
            icon,
            hint,
            move |_, _, cx| greeter.update(cx, |greeter, cx| greeter.toggle(dropdown, cx)),
            cx,
        );
        ui::dropdown(
            button,
            (self.dropdown == Some(dropdown)).then(|| ui::menu(items(), cx)),
        )
    }

    fn toggle(&mut self, dropdown: Dropdown, cx: &mut Context<Self>) {
        self.dropdown = (self.dropdown != Some(dropdown)).then_some(dropdown);
        cx.notify();
    }

    fn buttons(&self, greeter: &Entity<Self>, cx: &App) -> gpui::Div {
        // Runs `choose` on the greeter and closes the menu.
        let item = |id: (&'static str, usize), label: String, checked: bool, choose: Choose| {
            let greeter = greeter.clone();
            MenuItem::new(id, label, checked, move |_, _, cx| {
                greeter.update(cx, |greeter, cx| {
                    greeter.dropdown = None;
                    choose(greeter, cx);
                    cx.notify();
                })
            })
        };

        let accessibility = self.menu_button(
            greeter,
            Dropdown::Accessibility,
            (
                "accessibility",
                "applications-accessibility-symbolic",
                fl!("accessibility"),
            ),
            || {
                vec![
                    item(
                        ("a11y", 0),
                        fl!("accessibility", "screen-reader"),
                        self.accessibility.screen_reader.is_some(),
                        Box::new(|greeter, _| greeter.toggle_screen_reader()),
                    ),
                    item(
                        ("a11y", 1),
                        fl!("accessibility", "magnifier"),
                        self.accessibility.magnifier,
                        Box::new(|greeter, _| greeter.toggle_magnifier()),
                    ),
                    item(
                        ("a11y", 2),
                        fl!("accessibility", "high-contrast"),
                        self.accessibility.high_contrast,
                        Box::new(|greeter, cx| greeter.toggle_high_contrast(cx)),
                    ),
                    item(
                        ("a11y", 3),
                        fl!("accessibility", "invert-colors"),
                        self.accessibility.invert_colors,
                        Box::new(|greeter, _| greeter.toggle_invert_colors()),
                    ),
                ]
            },
            cx,
        );

        let layout = self
            .status
            .active_layouts
            .get(self.status.current_layout)
            .map(|layout| layout.name())
            .unwrap_or_default();
        let toggle = greeter.clone();
        let layout_button = ui::action_button(
            "keyboard-layout",
            fl!("keyboard-layout"),
            div().max_w(px(80.0)).truncate().child(layout),
            move |_, _, cx| toggle.update(cx, |greeter, cx| greeter.toggle(Dropdown::Keyboard, cx)),
            cx,
        );
        let layouts = (self.dropdown == Some(Dropdown::Keyboard)).then(|| {
            let items = self
                .status
                .active_layouts
                .iter()
                .enumerate()
                .map(|(index, layout)| {
                    item(
                        ("layout", index),
                        layout.description.clone(),
                        index == self.status.current_layout,
                        Box::new(move |greeter, _| greeter.status.set_layout(index)),
                    )
                })
                .collect();
            ui::menu(items, cx)
        });

        let users = self.menu_button(
            greeter,
            Dropdown::User,
            ("users", "system-users-symbolic", fl!("user")),
            || {
                let mut items: Vec<_> = self
                    .usernames
                    .iter()
                    .enumerate()
                    .map(|(index, (name, full_name))| {
                        let username = name.clone();
                        item(
                            ("user", index),
                            full_name.clone(),
                            *name == self.selected_username.username,
                            Box::new(move |greeter, cx| greeter.choose_user(username.clone(), cx)),
                        )
                    })
                    .collect();
                items.push(item(
                    ("enter-user", 0),
                    fl!("enter-user"),
                    false,
                    Box::new(|greeter, cx| greeter.enter_name(cx)),
                ));
                items
            },
            cx,
        );

        let sessions = self.menu_button(
            greeter,
            Dropdown::Session,
            ("sessions", "application-menu-symbolic", fl!("session")),
            || {
                self.session_names
                    .iter()
                    .enumerate()
                    .map(|(index, name)| {
                        let session = name.clone();
                        item(
                            ("session", index),
                            name.clone(),
                            *name == self.selected_session,
                            Box::new(move |greeter, _| greeter.selected_session = session.clone()),
                        )
                    })
                    .collect()
            },
            cx,
        );

        let mut buttons = ui::button_row()
            .child(accessibility)
            .child(ui::icon_button(
                "on-screen-keyboard",
                "input-keyboard-symbolic",
                fl!("on-screen-keyboard"),
                |_, _, _| common::toggle_on_screen_keyboard(),
                cx,
            ))
            .child(ui::dropdown(layout_button, layouts))
            .child(users)
            .child(sessions);
        if self.flags.logind_available {
            let suspend = greeter.clone();
            buttons = buttons.child(ui::icon_button(
                "suspend",
                "system-suspend-symbolic",
                fl!("suspend"),
                move |_, _, cx| suspend.read(cx).suspend(),
                cx,
            ));
            for (id, icon, hint, power) in [
                (
                    "restart",
                    "system-reboot-symbolic",
                    fl!("restart"),
                    Power::Restart,
                ),
                (
                    "shutdown",
                    "system-shutdown-symbolic",
                    fl!("shutdown"),
                    Power::Shutdown,
                ),
            ] {
                let greeter = greeter.clone();
                buttons = buttons.child(ui::icon_button(
                    id,
                    icon,
                    hint,
                    move |_, _, cx| greeter.update(cx, |greeter, cx| greeter.ask_power(power, cx)),
                    cx,
                ));
            }
        }
        buttons
    }

    fn form(&self, window: &Window, cx: &App) -> gpui::Div {
        let military_time = self.military_time();
        // The bottom of the input lines up with the bottom of the time.
        let mut form = ui::form().pt(px(if military_time { 63.0 } else { 10.0 }));
        match &self.socket_state {
            SocketState::Pending => form = form.child("Opening GREETD_SOCK"),
            SocketState::Open => {
                if let Some((input, _)) = &self.entering_name {
                    form = form.child(div().w_full().child(input.clone()));
                } else {
                    if let Some(index) = self.selected_username.data_idx
                        && let Some(user_data) = self.flags.user_datas.get(index)
                    {
                        let picture = self.flags.user_icons.get(index).cloned().flatten();
                        form = form
                            .child(ui::avatar(picture))
                            .child(cosmic_gpui::title4(user_data.full_name.clone()));
                    }
                    // Only show password input when not authenticating
                    if let Some(prompt) = &self.prompt
                        && !self.authenticating
                    {
                        form = form.child(prompt.field.view(cx));
                        if window.capslock().on {
                            form = form.child(fl!("caps-lock"));
                        }
                    }
                }
            }
            SocketState::NotSet => form = form.child("GREETD_SOCK variable not set"),
            SocketState::Error(err) => {
                form = form.child(format!("Failed to open GREETD_SOCK: {err:?}"))
            }
        }

        // Show either authenticating message or error message in the same location
        if self.authenticating {
            form = form.child(ui::busy(fl!("authenticating"), cx));
        } else if let Some(error) = &self.error {
            form = form.child(ui::error_text(error.clone(), cx));
        }

        // PAM info messages (`PAM_TEXT_INFO`), e.g. the pam_faillock lockout notice.
        if self.entering_name.is_none() {
            form = form.children(
                self.auth_infos
                    .iter()
                    .map(|info| div().w_full().child(info.clone())),
            );
        }
        form
    }

    fn military_time(&self) -> bool {
        self.selected_user()
            .map(|user_data| user_data.time_applet_config.military_time)
            .unwrap_or_default()
    }

    /// The question before restarting or shutting down.
    fn dialog_view(&self, greeter: &Entity<Self>, cx: &App) -> Option<AnyElement> {
        let dialog = self.dialog.as_ref()?;
        let theme = CosmicTheme::get(cx);
        let seconds = dialog.remaining().unwrap_or_default().as_secs();
        let (title, body, action, icon) = match dialog.power {
            Power::Restart => (
                fl!("restart-now"),
                fl!("restart-timeout", seconds = seconds),
                fl!("restart"),
                "system-reboot-symbolic",
            ),
            Power::Shutdown => (
                fl!("shutdown-now"),
                fl!("shutdown-timeout", seconds = seconds),
                fl!("shutdown"),
                "system-shutdown-symbolic",
            ),
        };
        let on = rgba(theme.background(false).on);
        let confirm = greeter.clone();
        let cancel = greeter.clone();
        let card = cosmic_gpui::card(cx)
            .w(px(440.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(16.0))
                    .children(lookup_icon(icon).map(|path| cosmic_gpui::icon(path, px(48.0), on)))
                    .child(cosmic_gpui::title3(title)),
            )
            .child(body)
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        Button::new("cancel", fl!("cancel")).on_click(move |_, _, cx| {
                            cancel.update(cx, |greeter, cx| {
                                greeter.dialog = None;
                                cx.notify();
                            })
                        }),
                    )
                    .child(
                        Button::new("confirm", action)
                            .kind(ButtonKind::Suggested)
                            .on_click(move |_, _, cx| {
                                confirm.update(cx, |greeter, cx| greeter.confirm_power(cx))
                            }),
                    ),
            );
        Some(
            div()
                .id("dialog")
                .absolute()
                .size_full()
                .occlude()
                .bg(gpui::black().opacity(0.4))
                .flex()
                .items_center()
                .justify_center()
                .child(card)
                .into_any_element(),
        )
    }
}

/// The greeter on one display.
struct Screen {
    greeter: Entity<Greeter>,
    display: DisplayId,
    focus: InputFocus,
}

impl Screen {
    fn new(
        greeter: Entity<Greeter>,
        display: DisplayId,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&greeter, |_, _, cx| cx.notify()).detach();
        Self {
            greeter,
            display,
            focus: InputFocus::default(),
        }
    }
}

impl Render for Screen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let greeter = self.greeter.read(cx);
        let input = greeter
            .entering_name
            .as_ref()
            .map(|(input, _)| input.clone())
            .or_else(|| {
                greeter
                    .prompt
                    .as_ref()
                    .filter(|_| !greeter.authenticating)
                    .map(|prompt| prompt.field.input.clone())
            });
        self.focus.follow(input.as_ref(), window, cx);

        let greeter = self.greeter.read(cx);
        let card = ui::card(
            ui::overview(
                &greeter.status,
                greeter.military_time(),
                greeter.buttons(&self.greeter, cx),
                cx,
            ),
            greeter.form(window, cx),
            cx,
        );
        let picture = greeter.wallpapers.get(self.display, cx);
        let dialog = greeter.dialog_view(&self.greeter, cx);
        let dismiss = self.greeter.clone();
        InputFocus::restore_on_click(ui::screen(picture, card, cx), input)
            .children(dialog)
            .on_modifiers_changed(cx.listener(|_, _, _, cx| cx.notify()))
            .on_action(move |_: &ui::Dismiss, _, cx| {
                dismiss.update(cx, |greeter, cx| {
                    greeter.dropdown = None;
                    greeter.dialog = None;
                    cx.notify();
                })
            })
    }
}

fn high_contrast_theme(builder: &ThemeBuilder, enabled: bool) -> cosmic_theme::Theme {
    let is_dark = builder.palette.is_dark();
    let mut builder = builder.clone();

    builder.palette = if is_dark {
        if enabled {
            CosmicPalette::HighContrastDark(builder.palette.inner())
        } else {
            CosmicPalette::Dark(builder.palette.inner())
        }
    } else if enabled {
        CosmicPalette::HighContrastLight(builder.palette.inner())
    } else {
        CosmicPalette::Light(builder.palette.inner())
    };

    builder.build()
}
