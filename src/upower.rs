use futures::{StreamExt, channel::mpsc::UnboundedSender, select};
use std::time::Duration;
use upower_zbus::{BatteryState, BatteryType, UPowerProxy};
use zbus::{Connection, Result};

pub async fn watch(msg_tx: UnboundedSender<Option<(f64, bool, bool)>>) {
    if let Err(err) = handler(&msg_tx).await {
        tracing::warn!("upower error: {}", err);
        // If reading power status failed, clear power icon
        _ = msg_tx.unbounded_send(None);
    }
}

//TODO: use never type?
pub async fn handler(msg_tx: &UnboundedSender<Option<(f64, bool, bool)>>) -> Result<()> {
    let zbus = Connection::system().await?;
    let upower = UPowerProxy::new(&zbus).await?;
    let dev = upower.get_display_device().await?;

    let mut percentage_changed = dev.receive_percentage_changed().await.boxed().fuse();
    let mut state_changed = dev.receive_state_changed().await.boxed().fuse();
    let mut charge_threshold_enabled_changed = dev
        .receive_charge_threshold_enabled_changed()
        .await
        .boxed()
        .fuse();
    let mut interval = tokio::time::interval(Duration::from_secs(1));

    let has_battery = dev.type_().await? == BatteryType::Battery && dev.power_supply().await?;
    if !has_battery {
        return Ok(());
    }
    loop {
        let mut info_opt = None;

        if let Ok(mut percent) = dev.percentage().await
            && let Ok(state) = dev.state().await
        {
            let threshold_enabled = dev.charge_threshold_enabled().await.unwrap_or_default();
            let mut capacity = dev.capacity().await.unwrap_or(100.);
            if capacity <= 1. {
                capacity = 100.;
            }

            // compensate for declining battery capacity
            percent = percent * 100. / capacity;
            if matches!(state, BatteryState::FullyCharged) || percent >= 100. {
                percent = 100.;
            }

            info_opt = Some((
                percent,
                state == BatteryState::Discharging,
                threshold_enabled,
            ));
        }

        if msg_tx.unbounded_send(info_opt).is_err() {
            return Ok(());
        }

        // Waits until icon or percentage have changed, and at least one second has passed.
        let open = select! {
            change = state_changed.next() => change.is_some(),
            change = percentage_changed.next() => change.is_some(),
            change = charge_threshold_enabled_changed.next() => change.is_some(),
        };
        if !open {
            return Ok(());
        }
        interval.tick().await;
    }
}
