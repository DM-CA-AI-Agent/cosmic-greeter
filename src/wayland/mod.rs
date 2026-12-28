// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use cctk::sctk::reexports::calloop;
use cosmic_settings_a11y_manager_subscription::{
    self as thread, AccessibilityEvent, AccessibilityRequest,
};
use futures::channel::mpsc::UnboundedSender;

#[derive(Debug, Clone)]
pub enum WaylandUpdate {
    State(AccessibilityEvent),
    Started(calloop::channel::Sender<AccessibilityRequest>),
    Errored,
}

/// Follows the compositor's accessibility settings.
pub async fn watch_a11y(output: UnboundedSender<WaylandUpdate>) {
    let Ok((tx, mut rx)) = thread::spawn_wayland_connection(1) else {
        _ = output.unbounded_send(WaylandUpdate::Errored);
        return;
    };
    _ = output.unbounded_send(WaylandUpdate::Started(tx));
    while let Some(event) = rx.recv().await {
        if output.unbounded_send(WaylandUpdate::State(event)).is_err() {
            return;
        }
    }
    _ = output.unbounded_send(WaylandUpdate::Errored);
}
