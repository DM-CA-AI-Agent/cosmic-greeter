use cosmic_dbus_networkmanager::device::SpecificDevice;
use cosmic_dbus_networkmanager::nm::NetworkManager;
use futures::{StreamExt, channel::mpsc::UnboundedSender};
use std::cmp;
use std::time::Duration;
use zbus::{Connection, Result};

#[derive(Clone, Copy, Debug)]
pub enum NetworkIcon {
    None,
    Wired,
    Wireless(u8),
}

impl NetworkIcon {
    pub fn name(&self) -> &'static str {
        match self {
            NetworkIcon::None => "network-wired-disconnected-symbolic",
            NetworkIcon::Wired => "network-wired-symbolic",
            NetworkIcon::Wireless(strength) => {
                if *strength < 25 {
                    "network-wireless-signal-weak-symbolic"
                } else if *strength < 50 {
                    "network-wireless-signal-ok-symbolic"
                } else if *strength < 75 {
                    "network-wireless-signal-good-symbolic"
                } else {
                    "network-wireless-signal-excellent-symbolic"
                }
            }
        }
    }
}

pub async fn watch(msg_tx: UnboundedSender<Option<&'static str>>) {
    if let Err(err) = handler(&msg_tx).await {
        tracing::warn!("networkmanager error: {}", err);
    }
    // If reading network status failed, clear network icon
    _ = msg_tx.unbounded_send(None);
}

//TODO: use never type?
pub async fn handler(msg_tx: &UnboundedSender<Option<&'static str>>) -> Result<()> {
    let zbus = Connection::system().await?;
    let nm = NetworkManager::new(&zbus).await?;
    let mut active_conns_changed = nm.receive_active_connections_changed().await;
    let mut interval = tokio::time::interval(Duration::from_secs(1));

    loop {
        let mut icon = NetworkIcon::None;

        for conn in nm.active_connections().await.unwrap_or_default() {
            for dev in conn.devices().await.unwrap_or_default() {
                match dev.downcast_to_device().await.unwrap_or_default() {
                    //TODO: more specific devices
                    Some(SpecificDevice::Wired(_)) => {
                        // Wired only overrides None
                        icon = match icon {
                            NetworkIcon::None => NetworkIcon::Wired,
                            other => other,
                        };
                    }
                    Some(SpecificDevice::Wireless(wireless)) => {
                        if let Ok(ap) = wireless.active_access_point().await
                            && let Ok(strength) = ap.strength().await
                        {
                            // Wireless always overrides with the highest strength
                            icon = match icon {
                                NetworkIcon::Wireless(other_strength) => {
                                    NetworkIcon::Wireless(cmp::max(strength, other_strength))
                                }
                                _ => NetworkIcon::Wireless(strength),
                            };
                        }
                    }
                    _ => {}
                }
            }
        }

        if msg_tx.unbounded_send(Some(icon.name())).is_err() {
            return Ok(());
        }

        // Waits until active connections have changed and at least one second has passed
        if active_conns_changed.next().await.is_none() {
            return Ok(());
        }
        interval.tick().await;
    }
}
