//! Peak Clock: a 24-hour clock face with the configured peak hours marked,
//! a faint ring of when in the day Claude is used (tokens per local hour
//! over the last 28 days, from the transcripts), whether it's peak now, and
//! how long until that changes. Keypad only; a tap redraws it.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use chrono::{Datelike, Local, NaiveDateTime, Timelike};
use openaction::{Action, Instance, OpenActionResult};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::clock_icon::build_clock_icon;
use crate::heatmap::hourly_totals;
use crate::metric::MetricKind;
use crate::peak::{
    DEFAULT_PEAK_DAYS, DEFAULT_PEAK_END, DEFAULT_PEAK_START, PeakDays, PeakSchedule, PeakWindow,
    peak_status,
};
use crate::press::LatestSettings;
use crate::source::logs::LogUsageSource;
use crate::surface::{Frames, Output, Surface, for_each_tracked};
use crate::tasks::{park_while_empty, sleep_to_next_minute};

/// Each field falls back alone (see `settings::lenient`); a *missing* key
/// gets its default from `Default`, so an empty `peak_days` list (every box
/// unticked) is kept.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PeakClockSettings {
    #[serde(deserialize_with = "lenient_or_start")]
    pub peak_start: String,
    #[serde(deserialize_with = "lenient_or_end")]
    pub peak_end: String,
    /// Lowercase three-letter day keys (see `peak::DAY_KEYS`).
    #[serde(deserialize_with = "lenient_or_weekdays")]
    pub peak_days: Vec<String>,
}

impl Default for PeakClockSettings {
    fn default() -> Self {
        Self {
            peak_start: DEFAULT_PEAK_START.to_string(),
            peak_end: DEFAULT_PEAK_END.to_string(),
            peak_days: DEFAULT_PEAK_DAYS.iter().map(|d| d.to_string()).collect(),
        }
    }
}

/// `settings::lenient`, but falling back to the field's real default
/// rather than an empty string or list.
fn lenient_or<'de, D, T>(deserializer: D, fallback: impl FnOnce() -> T) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_else(|_| fallback()))
}

fn lenient_or_start<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    lenient_or(d, || DEFAULT_PEAK_START.to_string())
}

fn lenient_or_end<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    lenient_or(d, || DEFAULT_PEAK_END.to_string())
}

fn lenient_or_weekdays<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    lenient_or(d, || PeakClockSettings::default().peak_days)
}

fn schedule_from(settings: &PeakClockSettings) -> PeakSchedule {
    PeakSchedule {
        window: PeakWindow::from_settings(&settings.peak_start, &settings.peak_end),
        days: PeakDays::from_settings(&settings.peak_days),
    }
}

/// How many local days the usage ring covers.
const PROFILE_DAYS: usize = 28;

/// The tile for `schedule` at local time `now`, with the usage ring from
/// `usage` (tokens per local hour) when there is one. The face itself has
/// no data source, so it's always computed fresh.
fn output_at(schedule: PeakSchedule, now: NaiveDateTime, usage: Option<&[f64; 24]>) -> Output {
    let now_minutes = now.time().num_seconds_from_midnight() / 60;
    let status = peak_status(schedule, now);
    // Dim the arcs on a day the window doesn't apply to, unless a
    // previous day's overnight window is still running.
    let arcs_active = status.is_peak || schedule.days.includes(now.weekday());
    Output::Image(build_clock_icon(
        schedule.window,
        now_minutes,
        arcs_active,
        &status,
        usage,
    ))
}

#[derive(Clone)]
pub struct PeakClockAction {
    registry: Arc<LatestSettings<PeakSchedule>>,
    frames: Arc<Frames>,
    wake: Arc<Notify>,
    logs: Arc<LogUsageSource>,
    /// Tokens per local hour, as of the tick loop's last scan; `None`
    /// until one has run. Events only read this - they never scan, since
    /// openaction handles events one at a time and a first scan takes
    /// seconds.
    usage: Arc<Mutex<Option<[f64; 24]>>>,
}

impl PeakClockAction {
    pub fn new(logs: Arc<LogUsageSource>) -> Self {
        Self {
            registry: Arc::new(LatestSettings::default()),
            frames: Arc::new(Frames::default()),
            wake: Arc::new(Notify::new()),
            logs,
            usage: Arc::new(Mutex::new(None)),
        }
    }

    fn usage(&self) -> Option<[f64; 24]> {
        *self.usage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Re-reads the transcripts (off the event loop: only the tick loop
    /// calls this) and recomputes the hour-of-day profile.
    async fn refresh_usage(&self) {
        let entries = self.logs.entries().await;
        let hours = hourly_totals(&entries, MetricKind::Tokens, Local::now(), PROFILE_DAYS);
        *self.usage.lock().unwrap_or_else(PoisonError::into_inner) = Some(hours);
    }

    fn track(&self, instance_id: &str, settings: &PeakClockSettings) {
        self.registry.set(instance_id, &schedule_from(settings));
        self.wake.notify_one();
    }

    fn untrack(&self, instance_id: &str) {
        self.registry.forget(instance_id);
        self.frames.forget(instance_id);
    }

    async fn render<S: Surface + ?Sized>(
        &self,
        surface: &S,
        schedule: PeakSchedule,
    ) -> OpenActionResult<()> {
        let usage = self.usage();
        let output = output_at(schedule, Local::now().naive_local(), usage.as_ref());
        self.frames.push(surface, output).await
    }

    /// Runs forever: just after every minute boundary - the face has
    /// minute resolution - rescans the transcripts once for every clock
    /// (after the first scan that only tails new lines) and redraws every
    /// visible clock. Parks while none is visible. Spawned once from
    /// `main.rs`, supervised; independent of the usage hub.
    pub async fn tick_loop(self) {
        loop {
            park_while_empty(|| self.registry.is_empty(), &self.wake).await;
            sleep_to_next_minute().await;
            self.refresh_usage().await;
            self.render_tracked(openaction::get_instance).await;
        }
    }

    /// Redraws every tracked clock, reading each one's schedule only once
    /// its instance has been looked up (see `for_each_tracked`), so a
    /// schedule saved meanwhile isn't drawn over with the old one.
    async fn render_tracked<S, L, LF>(&self, lookup: L)
    where
        S: Surface,
        L: FnMut(String) -> LF,
        LF: Future<Output = Option<S>>,
    {
        for_each_tracked(
            self.registry.ids(),
            |id| self.registry.get(id),
            lookup,
            |surface, schedule| async move {
                if let Err(e) = self.render(&surface, schedule).await {
                    log::warn!("clock render failed: {e}");
                }
            },
        )
        .await;
    }
}

#[async_trait]
impl Action for PeakClockAction {
    const UUID: &'static str = "com.jfms7s.claudeusage.peakclock";
    type Settings = PeakClockSettings;

    async fn will_appear(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.frames.forget(&instance.instance_id);
        self.track(&instance.instance_id, settings);
        self.render(instance, schedule_from(settings)).await
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.track(&instance.instance_id, settings);
        self.render(instance, schedule_from(settings)).await
    }

    async fn will_disappear(
        &self,
        instance: &Instance,
        _settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.untrack(&instance.instance_id);
        Ok(())
    }

    async fn key_up(&self, instance: &Instance, settings: &Self::Settings) -> OpenActionResult<()> {
        self.render(instance, schedule_from(settings)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::test_support::FakeSurface;
    use crate::test_support::manifest_entry;

    #[test]
    fn default_settings_use_the_default_peak_window() {
        let settings = PeakClockSettings::default();
        assert_eq!(settings.peak_start, "13:00");
        assert_eq!(settings.peak_end, "18:00");
        assert_eq!(settings.peak_days, ["mon", "tue", "wed", "thu", "fri"]);
    }

    #[test]
    fn empty_day_list_is_kept_rather_than_defaulted() {
        // Unticking every box must stick - only a *missing* key gets the
        // weekday default.
        let settings: PeakClockSettings = serde_json::from_str(r#"{"peak_days":[]}"#).unwrap();
        assert!(settings.peak_days.is_empty());
    }

    #[test]
    fn default_matches_missing_key_deserialization() {
        // openaction falls back to Default::default() when settings JSON
        // fails to deserialize at all, not just on missing fields - confirm
        // both paths land on the same value.
        let from_missing_keys: PeakClockSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(from_missing_keys, PeakClockSettings::default());
    }

    /// KI-10 class: a bad value falls back to that field's default alone.
    #[test]
    fn a_bad_field_keeps_the_others() {
        let s: PeakClockSettings =
            serde_json::from_str(r#"{"peak_days":5,"peak_start":"09:30","peak_end":null}"#)
                .unwrap();
        assert_eq!(s.peak_start, "09:30");
        assert_eq!(s.peak_end, "18:00");
        assert_eq!(s.peak_days, PeakClockSettings::default().peak_days);
    }

    fn action() -> PeakClockAction {
        PeakClockAction::new(Arc::new(LogUsageSource::new("/nonexistent".into())))
    }

    #[test]
    fn track_then_untrack_round_trips_through_the_registry() {
        let action = action();
        let settings = PeakClockSettings {
            peak_start: "10:00".to_string(),
            peak_end: "20:00".to_string(),
            ..Default::default()
        };
        action.track("ctx1", &settings);
        assert_eq!(
            action.registry.get("ctx1").unwrap(),
            PeakSchedule {
                window: PeakWindow {
                    start_minutes: 600,
                    end_minutes: 1200
                },
                days: PeakDays::from_settings(&DEFAULT_PEAK_DAYS),
            }
        );

        action.untrack("ctx1");
        assert!(action.registry.get("ctx1").is_none());
    }

    /// The KI-07 race, on the clock: a schedule saved while the tick awaits
    /// the instance lookup is the one drawn.
    #[tokio::test]
    async fn a_schedule_saved_during_the_lookup_is_the_one_drawn() {
        let action = action();
        let old = PeakClockSettings::default();
        let new = PeakClockSettings {
            peak_start: "01:00".to_string(),
            peak_end: "02:00".to_string(),
            ..Default::default()
        };
        action.track("ctx1", &old);
        let key = FakeSurface::new("ctx1", true);
        action
            .render_tracked(|id| {
                action.track(&id, &new); // the PI saves here
                std::future::ready(Some(key.clone()))
            })
            .await;
        let expected = output_at(schedule_from(&new), Local::now().naive_local(), None);
        assert_eq!(key.frames(), vec![expected]);
    }

    /// A projects dir with one transcript line from an hour ago.
    fn one_transcript() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let at = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        std::fs::write(
            project.join("session.jsonl"),
            format!(
                r#"{{"type":"assistant","timestamp":"{at}","message":{{"model":"claude-sonnet-5","usage":{{"input_tokens":2,"output_tokens":3}}}}}}"#
            ),
        )
        .unwrap();
        root
    }

    /// An event never scans: before the tick loop has read the transcripts
    /// the clock is drawn at once without the ring, and the scan is left
    /// for the tick, which adds the ring.
    #[tokio::test]
    async fn an_event_draws_without_scanning_and_the_tick_adds_the_ring() {
        let root = one_transcript();
        let logs = Arc::new(LogUsageSource::new(root.path().to_path_buf()));
        let action = PeakClockAction::new(Arc::clone(&logs));
        let settings = PeakClockSettings::default();
        action.track("ctx1", &settings);
        let key = FakeSurface::new("ctx1", true);
        action.render(&key, schedule_from(&settings)).await.unwrap();
        assert!(!logs.scanned(), "an event scanned the transcripts");
        let plain = output_at(schedule_from(&settings), Local::now().naive_local(), None);
        assert_eq!(key.frames(), vec![plain.clone()]);

        action.refresh_usage().await;
        action
            .render_tracked(|_| std::future::ready(Some(key.clone())))
            .await;
        let frames = key.frames();
        assert_eq!(frames.len(), 2, "the tick did not redraw: {frames:?}");
        let usage = action.usage().unwrap();
        assert_eq!(usage.iter().sum::<f64>(), 5.0);
        assert_eq!(
            frames[1],
            output_at(
                schedule_from(&settings),
                Local::now().naive_local(),
                Some(&usage)
            )
        );
        assert_ne!(frames[1], plain);
    }

    #[test]
    fn action_uuid_matches_the_shipped_manifest() {
        let entry = manifest_entry(<PeakClockAction as Action>::UUID);
        assert_eq!(
            entry["PropertyInspectorPath"],
            "propertyInspector/peakclock.html"
        );
    }

    /// The hand's minute and whether the arcs are lit, for each combination
    /// of "peak now" and "today is a selected day".
    #[test]
    fn output_at_passes_the_minute_and_dims_arcs_only_when_off_peak_and_unselected() {
        let at = |day: u32, h: u32, m: u32| {
            chrono::NaiveDate::from_ymd_opt(2026, 9, day) // 23 = Wednesday
                .unwrap()
                .and_hms_opt(h, m, 0)
                .unwrap()
        };
        let day_window = PeakWindow {
            start_minutes: 540,
            end_minutes: 1020,
        };
        let night_window = PeakWindow {
            start_minutes: 1320,
            end_minutes: 360,
        };
        let weekdays = PeakDays::from_settings(&["mon", "tue", "wed", "thu", "fri"]);
        let only_wed = PeakDays::from_settings(&["wed"]);
        let cases = [
            // (window, days, now, minute of day, arcs lit)
            (
                "peak on a selected day",
                day_window,
                weekdays,
                at(23, 10, 30),
                630,
                true,
            ),
            (
                "off-peak on a selected day",
                day_window,
                only_wed,
                at(23, 8, 0),
                480,
                true,
            ),
            (
                "off-peak, unselected day",
                day_window,
                weekdays,
                at(26, 10, 30),
                630,
                false,
            ),
            (
                "overnight spill-over",
                night_window,
                weekdays,
                at(26, 3, 15),
                195,
                true,
            ),
        ];
        for (name, window, days, now, minutes, lit) in cases {
            let schedule = PeakSchedule { window, days };
            let expected = Output::Image(build_clock_icon(
                window,
                minutes,
                lit,
                &peak_status(schedule, now),
                None,
            ));
            assert_eq!(output_at(schedule, now, None), expected, "{name}");
        }
    }
}
