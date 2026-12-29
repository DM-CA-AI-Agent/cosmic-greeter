// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use color_eyre::eyre::WrapErr;
use cosmic_config::CosmicConfigEntry;
use cosmic_gpui::CosmicTheme;
use cosmic_greeter_daemon::{BgState, TimeAppletConfig, UserData};
use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedSender};
use gpui::{
    App, AppContext as _, Context, DisplayId, Entity, QuitMode, RenderImage, Subscription, Window,
    WindowKind, WindowOptions, div, prelude::*, session_lock::SessionLockEvent,
};
use std::ffi::{CStr, CString};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs};
use tokio::runtime::Handle;
use tokio::task;
use tracing::level_filters::LevelFilter;
use tracing::warn;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};
use zeroize::Zeroizing;

use crate::common::{self, Status, Wallpapers, decode_avatar};
use crate::fl;
use crate::ui::{self, Field, InputFocus, MenuItem, Screens};

/// Minimum time duration of a PAM attempt.
///
/// If a failed PAM attempt takes less time than this, wait out the rest of
/// this duration before retrying.
const PAM_MIN_ATTEMPT_DURATION: Duration = Duration::from_millis(500);

fn lockfile_opt() -> Option<PathBuf> {
    let runtime_dir = dirs::runtime_dir()?;
    let session_id = env::var("XDG_SESSION_ID").ok()?;
    Some(runtime_dir.join(format!("cosmic-greeter-{}.lock", session_id)))
}

pub fn main(user: pwd::Passwd) -> Result<(), Box<dyn std::error::Error>> {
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

    let mut user_data = UserData::from(user);
    // We are already the user at this point
    user_data.load_config_as_user();

    #[cfg(feature = "logind")]
    let logind_available = crate::logind::is_available();
    #[cfg(not(feature = "logind"))]
    let logind_available = false;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .wrap_err("failed to start the async runtime")?;
    let handle = runtime.handle().clone();

    gpui_platform::application()
        // There are no windows while the session is unlocked.
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            CosmicTheme::init(cx);
            CosmicTheme::follow_changes(cx);
            ui::bind_keys(cx);
            let (sender, mut messages) = mpsc::unbounded();
            let locker = cx.new(|cx| Locker::new(user_data, logind_available, handle, sender, cx));
            cx.observe_displays({
                let locker = locker.downgrade();
                move |_, cx| {
                    locker.update(cx, |locker, cx| locker.sync_screens(cx)).ok();
                }
            })
            .detach();
            // This task keeps the locker alive while nothing is on screen.
            cx.spawn(async move |cx| {
                while let Some(message) = messages.next().await {
                    locker.update(cx, |locker, cx| locker.update(message, cx));
                }
            })
            .detach();
        });

    Ok(())
}

/// Convert PAM errors to user-friendly localized messages
fn pam_error_to_message(error: &pam_client::Error) -> String {
    use pam_client::ErrorCode;

    // Use the structured error code instead of string matching for reliability
    match error.code() {
        ErrorCode::AUTH_ERR | ErrorCode::CRED_INSUFFICIENT => {
            fl!("auth-error-credentials")
        }
        ErrorCode::PERM_DENIED => {
            fl!("auth-error-denied")
        }
        ErrorCode::MAXTRIES => {
            fl!("auth-error-maxtries")
        }
        ErrorCode::ACCT_EXPIRED | ErrorCode::USER_UNKNOWN => {
            fl!("auth-error-account")
        }
        _ => {
            // For any other error, show a generic message
            fl!("auth-error-default")
        }
    }
}

fn pam_thread(username: String, conversation: Conversation) -> Result<(), pam_client::Error> {
    //TODO: send errors to GUI, restart process

    // Create PAM context
    let mut context = pam_client::Context::new("cosmic-greeter", Some(&username), conversation)?;

    // Authenticate the user (ask for password, 2nd-factor token, fingerprint, etc.)
    tracing::info!("authenticate");
    context.authenticate(pam_client::Flag::NONE)?;

    // Validate the account (is not locked, expired, etc.)
    tracing::info!("acct_mgmt");
    context.acct_mgmt(pam_client::Flag::NONE)?;

    Ok(())
}

/// What one PAM session says to the screen.
pub enum PamMessage {
    /// A question to answer on the channel from [`PamMessage::Ready`].
    Question {
        text: String,
        secret: bool,
    },
    Info(String),
    Error(String),
    Ready(tokio::sync::mpsc::Sender<Zeroizing<String>>),
    Authenticated,
}

/// Messages of one lock. Those of an earlier one are ignored, so that nothing
/// left over can unlock a later lock.
#[derive(Clone)]
struct PamSender {
    lock: u64,
    sender: UnboundedSender<Message>,
}

impl PamSender {
    fn send(&self, message: PamMessage) -> Result<(), pam_client::ErrorCode> {
        self.sender
            .unbounded_send(Message::Pam(self.lock, message))
            .map_err(|err| {
                tracing::error!("failed to send to the lock screen: {err}");
                pam_client::ErrorCode::CONV_ERR
            })
    }
}

struct Conversation {
    sender: PamSender,
    value_rx: tokio::sync::mpsc::Receiver<Zeroizing<String>>,
}

fn utf8(prompt: &CStr) -> Result<String, pam_client::ErrorCode> {
    prompt.to_str().map(str::to_string).map_err(|err| {
        tracing::error!("failed to convert prompt to UTF-8: {:?}", err);
        pam_client::ErrorCode::CONV_ERR
    })
}

impl Conversation {
    fn ask(&mut self, prompt: &CStr, secret: bool) -> Result<CString, pam_client::ErrorCode> {
        self.sender.send(PamMessage::Question {
            text: utf8(prompt)?,
            secret,
        })?;

        let value = self.value_rx.blocking_recv().ok_or_else(|| {
            tracing::error!("failed to receive value: channel closed");
            pam_client::ErrorCode::CONV_ERR
        })?;

        CString::new(value.as_bytes()).map_err(|err| {
            tracing::error!("failed to convert value to C string: {:?}", err);
            pam_client::ErrorCode::CONV_ERR
        })
    }
}

impl pam_client::ConversationHandler for Conversation {
    fn prompt_echo_on(&mut self, prompt: &CStr) -> Result<CString, pam_client::ErrorCode> {
        tracing::info!("prompt_echo_on {:?}", prompt);
        self.ask(prompt, false)
    }
    fn prompt_echo_off(&mut self, prompt: &CStr) -> Result<CString, pam_client::ErrorCode> {
        tracing::info!("prompt_echo_off {:?}", prompt);
        self.ask(prompt, true)
    }
    fn text_info(&mut self, prompt: &CStr) {
        tracing::info!("text_info {:?}", prompt);
        if let Err(err) = utf8(prompt).and_then(|text| self.sender.send(PamMessage::Info(text))) {
            tracing::warn!("failed to send text_info: {:?}", err);
        }
    }
    fn error_msg(&mut self, prompt: &CStr) {
        tracing::info!("error_msg {:?}", prompt);
        if let Err(err) = utf8(prompt).and_then(|text| self.sender.send(PamMessage::Error(text))) {
            tracing::warn!("failed to send error_msg: {:?}", err);
        }
    }
}

/// Asks PAM to check the user, again and again until it agrees.
async fn authenticate(username: String, sender: PamSender) {
    loop {
        let attempt_start = tokio::time::Instant::now();
        let (value_tx, value_rx) = tokio::sync::mpsc::channel(1);
        if sender.send(PamMessage::Ready(value_tx)).is_err() {
            return;
        }

        let pam_res = {
            let username = username.clone();
            let conversation = Conversation {
                sender: sender.clone(),
                value_rx,
            };
            task::spawn_blocking(move || pam_thread(username, conversation)).await
        };

        let error = match pam_res {
            Ok(Ok(())) => {
                tracing::info!("successfully authenticated");
                _ = sender.send(PamMessage::Authenticated);
                return;
            }
            Ok(Err(err)) => {
                tracing::warn!("authentication error: {}", err);
                pam_error_to_message(&err)
            }
            Err(err) => {
                tracing::error!("authentication task failed: {err}");
                fl!("auth-error-default")
            }
        };
        if sender.send(PamMessage::Error(error)).is_err() {
            return;
        }

        tokio::time::sleep_until(attempt_start + PAM_MIN_ATTEMPT_DURATION).await;
    }
}

pub enum Message {
    Status(common::Event),
    Pam(u64, PamMessage),
    Background(BgState),
    TimeApplet(TimeAppletConfig),
    Inhibit(Arc<OwnedFd>),
    Lock,
    Unlock,
}

enum State {
    Unlocked,
    Locking,
    Locked { pam: task::AbortHandle },
}

impl Drop for State {
    fn drop(&mut self) {
        // Abort the locked task when the state is changed.
        if let Self::Locked { pam } = self {
            tracing::info!("dropping lockscreen tasks");
            pam.abort();
        }
    }
}

/// The question on screen, with its input unless it only says something.
struct Prompt {
    text: String,
    field: Option<(Field, Subscription)>,
}

pub struct Locker {
    user_data: UserData,
    user_icon: Option<Arc<RenderImage>>,
    status: Status,
    wallpapers: Wallpapers,
    screens: Screens,
    state: State,
    lock_number: u64,
    prompt: Option<Prompt>,
    error: Option<String>,
    authenticating: bool,
    value_tx: Option<tokio::sync::mpsc::Sender<Zeroizing<String>>>,
    keyboard_menu: bool,
    inhibit: Option<Arc<OwnedFd>>,
    lockfile: Option<PathBuf>,
    logind_available: bool,
    runtime: Handle,
    sender: UnboundedSender<Message>,
    _watches: Vec<Box<dyn std::any::Any>>,
}

/// Sends the config at `name` now and whenever it changes.
fn watch_config<C: CosmicConfigEntry + 'static>(
    config: Result<cosmic_config::Config, cosmic_config::Error>,
    sender: &UnboundedSender<Message>,
    wrap: fn(C) -> Message,
) -> Option<Box<dyn std::any::Any>> {
    let config = config
        .inspect_err(|err| tracing::warn!("not following a setting: {err}"))
        .ok()?;
    let read = move |config: &cosmic_config::Config| {
        C::get_entry(config).unwrap_or_else(|(errors, entry)| {
            tracing::info!("errors loading a setting: {errors:?}");
            entry
        })
    };
    _ = sender.unbounded_send(wrap(read(&config)));
    let sender = sender.clone();
    let watcher = config
        .watch(move |config, _| {
            _ = sender.unbounded_send(wrap(read(config)));
        })
        .inspect_err(|err| tracing::warn!("not following a setting: {err}"))
        .ok()?;
    Some(Box::new(watcher))
}

impl Locker {
    fn new(
        mut user_data: UserData,
        logind_available: bool,
        runtime: Handle,
        sender: UnboundedSender<Message>,
        cx: &mut Context<Self>,
    ) -> Self {
        let status = {
            let mut status = Status::new(&runtime, &sender, Message::Status);
            status.update_layouts(&user_data);
            status
        };
        let mut wallpapers = Wallpapers::default();
        wallpapers.load(&user_data, cx);
        let user_icon = user_data
            .icon_opt
            .take()
            .and_then(|bytes| decode_avatar(&bytes));

        let watches = [
            watch_config::<BgState>(
                cosmic_config::Config::new_state(cosmic_bg_config::NAME, BgState::version()),
                &sender,
                Message::Background,
            ),
            watch_config::<TimeAppletConfig>(
                cosmic_config::Config::new(
                    "com.system76.CosmicAppletTime",
                    TimeAppletConfig::VERSION,
                ),
                &sender,
                Message::TimeApplet,
            ),
        ]
        .into_iter()
        .flatten()
        .collect();

        #[cfg(feature = "logind")]
        if logind_available {
            runtime.spawn(crate::logind::watch(sender.clone()));
        }

        let lockfile = lockfile_opt();
        // Without logind there is nothing to say when to lock, so lock now.
        let recovering = lockfile.as_ref().is_some_and(|lockfile| lockfile.exists());
        if !logind_available || recovering {
            tracing::info!("locking immediately");
            _ = sender.unbounded_send(Message::Lock);
        }

        Self {
            user_data,
            user_icon,
            status,
            wallpapers,
            screens: Screens::default(),
            state: State::Unlocked,
            lock_number: 0,
            prompt: None,
            error: None,
            authenticating: false,
            value_tx: None,
            keyboard_menu: false,
            inhibit: None,
            lockfile,
            logind_available,
            runtime,
            sender,
            _watches: watches,
        }
    }

    fn update(&mut self, message: Message, cx: &mut Context<Self>) {
        match message {
            Message::Status(event) => self.status.handle(event),
            Message::Pam(lock, message) => {
                if lock != self.lock_number || !matches!(self.state, State::Locked { .. }) {
                    return;
                }
                self.pam(message, cx);
            }
            Message::Background(bg_state) => {
                self.user_data.bg_state = bg_state;
                self.user_data.load_wallpapers_as_user();
                self.wallpapers.load(&self.user_data, cx);
            }
            Message::TimeApplet(config) => self.user_data.time_applet_config = config,
            Message::Inhibit(inhibit) => match self.state {
                State::Locked { .. } => {
                    tracing::info!("no need to inhibit sleep when already locked");
                }
                _ => self.inhibit = Some(inhibit),
            },
            Message::Lock => self.lock(cx),
            Message::Unlock => self.unlock(cx),
        }
        cx.notify();
    }

    fn pam(&mut self, message: PamMessage, cx: &mut Context<Self>) {
        match message {
            PamMessage::Ready(value_tx) => self.value_tx = Some(value_tx),
            PamMessage::Question { text, secret } => {
                self.authenticating = false;
                let field = Field::new(text.clone(), secret, cx, Self::submit);
                self.prompt = Some(Prompt {
                    text,
                    field: Some(field),
                });
            }
            PamMessage::Info(text) => {
                self.prompt = Some(Prompt { text, field: None });
            }
            PamMessage::Error(error) => {
                self.error = Some(error);
                self.authenticating = false;
            }
            PamMessage::Authenticated => self.unlock(cx),
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.authenticating {
            return;
        }
        let Some((field, _)) = self
            .prompt
            .as_ref()
            .and_then(|prompt| prompt.field.as_ref())
        else {
            return;
        };
        let value = Zeroizing::new(field.input.read(cx).text().to_string());
        if value.is_empty() {
            return;
        }
        field.input.update(cx, |input, cx| input.clear(cx));
        self.error = None;
        match &self.value_tx {
            Some(value_tx) => match value_tx.try_send(value) {
                Ok(()) => self.authenticating = true,
                Err(err) => tracing::warn!("PAM is not waiting for an answer: {err}"),
            },
            None => tracing::warn!("tried to submit before PAM was ready"),
        }
        cx.notify();
    }

    fn reset_form(&mut self) {
        self.prompt = None;
        self.error = None;
        self.value_tx = None;
        self.authenticating = false;
        self.keyboard_menu = false;
    }

    fn lock(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state, State::Unlocked) {
            tracing::info!("session already locking or locked");
            return;
        }
        tracing::info!("session locking");
        self.state = State::Locking;
        self.reset_form();
        // Try to create lockfile when locking
        if let Some(lockfile) = &self.lockfile
            && let Err(err) = fs::File::create(lockfile)
        {
            tracing::warn!("failed to create lockfile {:?}: {}", lockfile, err);
        }
        let locker = cx.weak_entity();
        let asked = cx.lock_session(move |event, cx| {
            locker
                .update(cx, |locker, cx| locker.lock_event(event, cx))
                .ok();
        });
        match asked {
            // The compositor may wait for the windows before it says "locked".
            Ok(()) => self.sync_screens(cx),
            Err(err) => {
                tracing::error!("failed to lock the session: {err:#}");
                self.not_locked(cx);
            }
        }
    }

    /// The compositor will not lock the session.
    fn not_locked(&mut self, cx: &mut Context<Self>) {
        self.state = State::Unlocked;
        self.screens.close(cx);
        if !self.logind_available {
            cx.quit();
        }
    }

    fn lock_event(&mut self, event: SessionLockEvent, cx: &mut Context<Self>) {
        match event {
            SessionLockEvent::Locked => {
                tracing::info!("session locked");
                if !matches!(self.state, State::Locking) {
                    return;
                }
                self.lock_number += 1;
                let sender = PamSender {
                    lock: self.lock_number,
                    sender: self.sender.clone(),
                };
                let pam = self
                    .runtime
                    .spawn(authenticate(self.user_data.name.clone(), sender))
                    .abort_handle();
                self.state = State::Locked { pam };
                // Allow suspend
                self.inhibit = None;
            }
            SessionLockEvent::Finished => {
                if matches!(self.state, State::Locking) {
                    tracing::error!("the compositor refused to lock the session");
                    self.not_locked(cx);
                } else {
                    // Stay up: only a proven user unlocks.
                    tracing::warn!("the compositor ended the lock");
                }
            }
        }
        cx.notify();
    }

    fn unlock(&mut self, cx: &mut Context<Self>) {
        match self.state {
            State::Locked { .. } => {}
            State::Locking => {
                tracing::info!("session still locking");
                return;
            }
            State::Unlocked => {
                tracing::info!("session already unlocked");
                return;
            }
        }
        tracing::info!("session unlocking");
        if let Err(err) = cx.unlock_session() {
            tracing::error!("failed to unlock the session: {err:#}");
            return;
        }
        self.state = State::Unlocked;
        self.reset_form();
        // Try to delete lockfile when unlocking
        if let Some(lockfile) = &self.lockfile
            && let Err(err) = fs::remove_file(lockfile)
        {
            tracing::warn!("failed to remove lockfile {:?}: {}", lockfile, err);
        }
        self.screens.close(cx);
        // With logind, stay around for more lock signals.
        if !self.logind_available {
            cx.quit();
        }
    }

    fn sync_screens(&mut self, cx: &mut Context<Self>) {
        if matches!(self.state, State::Unlocked) {
            return;
        }
        let mut screens = std::mem::take(&mut self.screens);
        screens.sync(
            |display| WindowOptions {
                titlebar: None,
                display_id: Some(display),
                kind: WindowKind::SessionLock,
                app_id: Some("com.system76.CosmicGreeter".into()),
                ..Default::default()
            },
            LockScreen::new,
            |locker| &mut locker.screens,
            cx,
        );
        self.screens = screens;
    }

    fn form(&self, window: &Window, cx: &App) -> gpui::Div {
        let mut form = ui::form()
            // The bottom of the input lines up with the bottom of the time.
            .pt(gpui::px(
                if self.user_data.time_applet_config.military_time {
                    63.0
                } else {
                    10.0
                },
            ))
            .child(ui::avatar(self.user_icon.clone()))
            .child(cosmic_gpui::title4(self.user_data.full_name.clone()));
        if self.authenticating {
            return form.child(ui::busy(fl!("authenticating"), cx));
        }
        if let Some(prompt) = &self.prompt {
            form = match &prompt.field {
                Some((field, _)) => form.child(field.view(cx)),
                None => form.child(div().text_center().child(prompt.text.clone())),
            };
        }
        if window.capslock().on {
            form = form.child(fl!("caps-lock"));
        }
        if let Some(error) = &self.error {
            form = form.child(ui::error_text(error.clone(), cx));
        }
        form
    }

    fn buttons(&self, locker: &Entity<Self>, cx: &App) -> gpui::Div {
        let layout = self
            .status
            .active_layouts
            .get(self.status.current_layout)
            .map(|layout| layout.name())
            .unwrap_or_default();
        let toggle = locker.clone();
        let layout_button = ui::action_button(
            "keyboard-layout",
            fl!("keyboard-layout"),
            div().max_w(gpui::px(80.0)).truncate().child(layout),
            move |_, _, cx| {
                toggle.update(cx, |locker, cx| {
                    locker.keyboard_menu = !locker.keyboard_menu;
                    cx.notify();
                })
            },
            cx,
        );
        let layouts = self.keyboard_menu.then(|| {
            let items = self
                .status
                .active_layouts
                .iter()
                .enumerate()
                .map(|(index, layout)| {
                    let locker = locker.clone();
                    MenuItem::new(
                        ("layout", index),
                        layout.description.clone(),
                        index == self.status.current_layout,
                        move |_, _, cx| {
                            locker.update(cx, |locker, cx| {
                                locker.status.set_layout(index);
                                locker.keyboard_menu = false;
                                cx.notify();
                            })
                        },
                    )
                })
                .collect();
            ui::menu(items, cx)
        });

        let mut buttons = ui::button_row()
            .child(ui::icon_button(
                "on-screen-keyboard",
                "input-keyboard-symbolic",
                fl!("on-screen-keyboard"),
                |_, _, _| common::toggle_on_screen_keyboard(),
                cx,
            ))
            .child(ui::dropdown(layout_button, layouts));
        #[cfg(feature = "logind")]
        if self.logind_available {
            let runtime = self.runtime.clone();
            buttons = buttons.child(ui::icon_button(
                "suspend",
                "system-suspend-symbolic",
                fl!("suspend"),
                move |_, _, _| {
                    runtime.spawn(async {
                        if let Err(err) = crate::logind::suspend().await {
                            tracing::error!("failed to suspend: {err:?}");
                        }
                    });
                },
                cx,
            ));
        }
        buttons
    }
}

/// The lock window of one display.
struct LockScreen {
    locker: Entity<Locker>,
    display: DisplayId,
    focus: InputFocus,
}

impl LockScreen {
    fn new(
        locker: Entity<Locker>,
        display: DisplayId,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&locker, |_, _, cx| cx.notify()).detach();
        Self {
            locker,
            display,
            focus: InputFocus::default(),
        }
    }
}

impl Render for LockScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let input = self
            .locker
            .read(cx)
            .prompt
            .as_ref()
            .and_then(|prompt| prompt.field.as_ref())
            .map(|(field, _)| field.input.clone());
        self.focus.follow(input.as_ref(), window, cx);

        let locker = self.locker.read(cx);
        let buttons = locker.buttons(&self.locker, cx);
        let military_time = locker.user_data.time_applet_config.military_time;
        let card = ui::card(
            ui::overview(&locker.status, military_time, buttons, cx),
            locker.form(window, cx),
            cx,
        );
        let picture = locker.wallpapers.get(self.display, cx);
        let dismiss = self.locker.clone();
        InputFocus::restore_on_click(ui::screen(picture, card, cx), input)
            .on_modifiers_changed(cx.listener(|_, _, _, cx| cx.notify()))
            .on_action(move |_: &ui::Dismiss, _, cx| {
                dismiss.update(cx, |locker, cx| {
                    locker.keyboard_menu = false;
                    cx.notify();
                })
            })
    }
}
