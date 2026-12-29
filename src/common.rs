// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

//! What the greeter and the lock screen both show: the time, the network, the
//! battery, the keyboard layout and the wallpaper.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use cosmic_config::CosmicConfigEntry;
use cosmic_gpui::{CosmicTheme, lookup_icon, rgba_image};
use cosmic_greeter_daemon::{BgSource, UserData};
use cosmic_protocols::keyboard_layout::v1::client::zcosmic_keyboard_layout_v1::ZcosmicKeyboardLayoutV1;
use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedSender};
use gpui::{App, DisplayId, RenderImage};
use tokio::runtime::Handle;
use uuid::Uuid;
use wayland_client::Connection;

use crate::keyboard_layout_wayland;
use crate::time::Time;

/// Wider or taller pictures than this are scaled down before drawing.
const WALLPAPER_MAX_SIDE: u32 = 3840;
const AVATAR_MAX_SIDE: u32 = 256;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ActiveLayout {
    pub layout: String,
    pub description: String,
    pub variant: String,
}

impl ActiveLayout {
    pub fn name(&self) -> String {
        let mut name = self.layout.clone();
        if !self.variant.is_empty() {
            name.push_str(" (");
            name.push_str(&self.variant);
            name.push(')');
        }
        name
    }
}

#[derive(Clone, Debug)]
pub enum Event {
    Tick,
    Tz(jiff::tz::TimeZone),
    Network(Option<&'static str>),
    Power(Option<(f64, bool, bool)>),
    KeyboardLayout(keyboard_layout_wayland::Event),
}

/// Decodes a picture, scaled down to fit `max_side`.
pub fn decode(bytes: &[u8], max_side: u32) -> Option<Arc<RenderImage>> {
    let mut picture = image::load_from_memory(bytes)
        .inspect_err(|err| tracing::warn!("failed to decode an image: {err}"))
        .ok()?;
    if picture.width() > max_side || picture.height() > max_side {
        picture = picture.resize(max_side, max_side, image::imageops::FilterType::Triangle);
    }
    let pixels = picture.into_rgba8();
    rgba_image(pixels.width(), pixels.height(), pixels.as_raw())
}

pub fn decode_avatar(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    decode(bytes, AVATAR_MAX_SIDE)
}

/// The wallpaper of each output of one user.
#[derive(Default)]
pub struct Wallpapers {
    /// Keyed as GPUI identifies displays.
    outputs: HashMap<Uuid, Arc<RenderImage>>,
    fallback: Option<Arc<RenderImage>>,
}

impl Wallpapers {
    pub fn load(&mut self, user_data: &UserData, cx: &mut App) {
        if self.fallback.is_none() {
            self.fallback = decode(include_bytes!("../res/background.png"), WALLPAPER_MAX_SIDE);
        }
        let mut pictures: HashMap<&PathBuf, Arc<RenderImage>> = HashMap::new();
        let previous = std::mem::take(&mut self.outputs);
        for (output_name, source) in &user_data.bg_state.wallpapers {
            //TODO: support color sources
            let BgSource::Path(path) = source else {
                tracing::warn!("output {output_name}: unsupported source {source:?}");
                continue;
            };
            let picture = pictures.get(path).cloned().or_else(|| {
                let bytes = user_data.bg_path_data.get(path)?;
                decode(bytes, WALLPAPER_MAX_SIDE)
            });
            let Some(picture) = picture else {
                tracing::warn!("output {output_name}: no wallpaper data for {path:?}");
                continue;
            };
            pictures.insert(path, picture.clone());
            let uuid = Uuid::new_v5(&Uuid::NAMESPACE_DNS, output_name.as_bytes());
            self.outputs.insert(uuid, picture);
        }
        // Free the pictures' textures once the windows have drawn the new ones.
        let previous: Vec<_> = previous.into_values().collect();
        cx.defer(move |cx| {
            for picture in previous {
                cx.drop_image(picture, None);
            }
        });
    }

    pub fn get(&self, display: DisplayId, cx: &App) -> Option<Arc<RenderImage>> {
        cx.find_display(display)
            .and_then(|display| display.uuid().ok())
            .and_then(|uuid| self.outputs.get(&uuid))
            .or(self.fallback.as_ref())
            .cloned()
    }
}

/// The state behind the parts of the screen which are not about logging in.
pub struct Status {
    pub time: Time,
    pub network_icon: Option<PathBuf>,
    pub power: Option<(Option<PathBuf>, f64)>,
    layouts: Option<xkb_data::KeyboardLayouts>,
    pub active_layouts: Vec<ActiveLayout>,
    pub current_layout: usize,
    keyboard_layout: Option<ZcosmicKeyboardLayoutV1>,
    wayland: Option<Connection>,
}

impl Status {
    /// Starts following the system, and sends what changes as [`Event`]s.
    pub fn new<M: Send + 'static>(
        runtime: &Handle,
        sender: &UnboundedSender<M>,
        wrap: fn(Event) -> M,
    ) -> Self {
        let layouts = xkb_data::all_keyboard_layouts()
            .inspect_err(|err| tracing::warn!("failed to load keyboard layouts: {}", err))
            .ok();

        macro_rules! follow {
            ($source:path, $event:expr) => {{
                let (tx, mut rx) = mpsc::unbounded();
                let sender = sender.clone();
                runtime.spawn($source(tx));
                runtime.spawn(async move {
                    while let Some(value) = rx.next().await {
                        if sender.unbounded_send(wrap($event(value))).is_err() {
                            break;
                        }
                    }
                });
            }};
        }
        follow!(crate::time::tick, |()| Event::Tick);
        follow!(crate::time::tz_updates, Event::Tz);
        #[cfg(feature = "networkmanager")]
        follow!(crate::networkmanager::watch, Event::Network);
        #[cfg(feature = "upower")]
        follow!(crate::upower::watch, Event::Power);

        let (layout_tx, mut layout_rx) = mpsc::unbounded();
        let wayland = keyboard_layout_wayland::watch(layout_tx);
        let layout_sender = sender.clone();
        runtime.spawn(async move {
            while let Some(event) = layout_rx.next().await {
                let event = wrap(Event::KeyboardLayout(event));
                if layout_sender.unbounded_send(event).is_err() {
                    break;
                }
            }
        });

        Self {
            time: Time::new(),
            network_icon: None,
            power: None,
            layouts,
            active_layouts: Vec::new(),
            current_layout: 0,
            keyboard_layout: None,
            wayland,
        }
    }

    pub fn handle(&mut self, event: Event) {
        match event {
            Event::Tick => self.time.tick(),
            Event::Tz(tz) => self.time.set_tz(tz),
            Event::Network(name) => self.network_icon = name.and_then(lookup_icon),
            Event::Power(Some((percent, on_battery, limited))) => {
                let percent = percent.clamp(0.0, 100.0);
                let icon = lookup_icon(&battery_icon(percent, on_battery, limited));
                self.power = Some((icon, percent));
            }
            Event::Power(None) => {}
            Event::KeyboardLayout(keyboard_layout_wayland::Event::KeyboardLayout(layout)) => {
                self.keyboard_layout = Some(layout);
            }
            Event::KeyboardLayout(keyboard_layout_wayland::Event::Group(group)) => {
                self.current_layout = group;
            }
        }
    }

    pub fn set_layout(&mut self, index: usize) {
        if let Some(keyboard_layout) = &self.keyboard_layout {
            keyboard_layout.set_group(index as u32);
            if let Some(wayland) = &self.wayland
                && let Err(err) = wayland.flush()
            {
                tracing::warn!("failed to set the keyboard layout: {err}");
            }
        }
        self.current_layout = index;
    }

    /// Lists the layouts the user has set up.
    pub fn update_layouts(&mut self, user_data: &UserData) {
        // From cosmic-applet-input-sources
        if let Some(keyboard_layouts) = &self.layouts
            && let Some(xkb_config) = &user_data.xkb_config_opt
        {
            self.active_layouts.clear();
            let config_layouts = xkb_config.layout.split_terminator(',');
            let config_variants = xkb_config
                .variant
                .split_terminator(',')
                .chain(std::iter::repeat(""));
            'outer: for (config_layout, config_variant) in config_layouts.zip(config_variants) {
                for xkb_layout in keyboard_layouts.layouts() {
                    if config_layout != xkb_layout.name() {
                        continue;
                    }
                    if config_variant.is_empty() {
                        let active_layout = ActiveLayout {
                            description: xkb_layout.description().to_owned(),
                            layout: config_layout.to_owned(),
                            variant: config_variant.to_owned(),
                        };
                        self.active_layouts.push(active_layout);
                        continue 'outer;
                    }

                    let Some(xkb_variants) = xkb_layout.variants() else {
                        continue;
                    };
                    for xkb_variant in xkb_variants {
                        if config_variant != xkb_variant.name() {
                            continue;
                        }
                        let active_layout = ActiveLayout {
                            description: xkb_variant.description().to_owned(),
                            layout: config_layout.to_owned(),
                            variant: config_variant.to_owned(),
                        };
                        self.active_layouts.push(active_layout);
                        continue 'outer;
                    }
                }
            }
            tracing::info!("{:?}", self.active_layouts);
        }
    }
}

fn battery_icon(percent: f64, on_battery: bool, limited: bool) -> String {
    let level = if percent > 95.0 && !limited {
        100
    } else if percent > 80.0 && !limited {
        90
    } else if percent > 65.0 {
        80
    } else if percent > 35.0 {
        50
    } else if percent > 20.0 {
        35
    } else if percent > 14.0 {
        20
    } else if percent > 9.0 {
        10
    } else if percent > 5.0 {
        5
    } else {
        0
    };
    let limited = if limited { "limited-" } else { "" };
    let charging = if on_battery { "" } else { "charging-" };
    format!("cosmic-applet-battery-level-{level}-{limited}{charging}symbolic")
}

/// Shows or hides the on-screen keyboard.
pub fn toggle_on_screen_keyboard() {
    use cosmic_osk_config::Config;
    match Config::handler() {
        Ok(handler) => {
            let mut config = match Config::get_entry(&handler) {
                Ok(config) => config,
                Err((errs, config)) => {
                    tracing::warn!("failed to parse OSK config: {:?}", errs);
                    config
                }
            };
            if let Err(err) = config.set_always_shown(&handler, !config.always_shown) {
                tracing::error!("failed to set OSK always_shown config: {}", err);
            }
        }
        Err(err) => {
            tracing::error!("failed to create OSK config handler: {}", err);
        }
    }
}

/// Draws with the user's own theme, where there is one.
pub fn use_theme(theme: cosmic_theme::Theme, cx: &mut App) {
    cx.set_global(CosmicTheme(theme));
    cx.refresh_windows();
}
