use futures::{StreamExt, channel::mpsc::UnboundedSender};
use icu::datetime::input::DateTime;
use icu::datetime::options::TimePrecision;
use icu::datetime::{DateTimeFormatter, DateTimeFormatterPreferences, fieldsets};
use icu::locale::Locale;
use icu::locale::preferences::extensions::unicode::keywords::HourCycle;
use jiff::tz::TimeZone;
use jiff_icu::ConvertFrom;
use std::time::Duration;
use tokio::time;

use crate::platform::time::*;

#[derive(Debug, Clone)]
pub struct Time {
    locale: Locale,
    timezone: Option<TimeZone>,
    now: jiff::Zoned,
}

impl Time {
    pub fn new() -> Self {
        fn get_local() -> Locale {
            for var in ["LC_TIME", "LC_ALL", "LANG"] {
                if let Ok(locale_str) = std::env::var(var) {
                    let cleaned_locale = locale_str
                        .split('.')
                        .next()
                        .unwrap_or(&locale_str)
                        .replace('_', "-");

                    if let Ok(locale) = Locale::try_from_str(&cleaned_locale) {
                        return locale;
                    }

                    // Try language-only fallback (e.g., "en" from "en-US")
                    if let Some(lang) = cleaned_locale.split('-').next()
                        && let Ok(locale) = Locale::try_from_str(lang)
                    {
                        return locale;
                    }
                }
            }
            tracing::warn!("No valid locale found in environment, using fallback");
            Locale::try_from_str("en-US").expect("Failed to parse fallback locale 'en-US'")
        }

        let locale = get_local();
        let now = jiff::Zoned::now();

        Self {
            locale,
            timezone: None,
            now,
        }
    }

    pub fn set_tz(&mut self, tz: TimeZone) {
        self.timezone = Some(tz);
        self.tick();
    }

    pub fn tick(&mut self) {
        self.now = self
            .timezone
            .as_ref()
            .map(|tz| jiff::Timestamp::now().to_zoned(tz.clone()))
            .unwrap_or_else(jiff::Zoned::now);
    }

    pub fn format_date(&self) -> String {
        let prefs = DateTimeFormatterPreferences::from(&self.locale);
        let dtf = DateTimeFormatter::try_new(prefs, fieldsets::MDE::long()).unwrap();
        dtf.format(&DateTime::convert_from(self.now.datetime()))
            .to_string()
    }

    pub fn format_time(&self, military_time: bool) -> String {
        let mut prefs = DateTimeFormatterPreferences::from(&self.locale);
        prefs.hour_cycle = Some(if military_time {
            HourCycle::H23
        } else {
            HourCycle::H12
        });
        let dtf = DateTimeFormatter::try_new(
            prefs,
            fieldsets::T::medium().with_time_precision(TimePrecision::Minute),
        )
        .unwrap();
        dtf.format(&DateTime::convert_from(self.now.datetime()))
            .to_string()
    }
}

/// Sends the system's time zone, and again whenever it changes.
pub async fn tz_updates(sender: UnboundedSender<TimeZone>) {
    let zones = async_fn_stream::fn_stream(|emitter| async move {
        loop {
            if let Err(err) = tz_stream(&emitter).await {
                tracing::error!("{err:?}");
            }
            _ = time::sleep(Duration::from_secs(60)).await;
        }
    });
    let mut zones = std::pin::pin!(zones);
    while let Some(zone) = zones.next().await {
        if sender.unbounded_send(zone).is_err() {
            break;
        }
    }
}

/// Sends at the start of every minute.
pub async fn tick(sender: UnboundedSender<()>) {
    let mut timer = time::interval(time::Duration::from_secs(60));
    timer.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

    loop {
        timer.tick().await;
        if sender.unbounded_send(()).is_err() {
            break;
        }

        // Calculate a delta if we're ticking per minute to keep ticks stable
        // Based on i3status-rust
        let current = jiff::Zoned::now().second() as u64 % 60;
        if current != 0 {
            timer.reset_after(time::Duration::from_secs(60 - current));
        }
    }
}
