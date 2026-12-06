use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::level::{ColorSettings, Marks, Palette};
use crate::source::{UsageSnapshot, WindowKind, WindowUsage};

pub const DISABLED_COLOR: &str = "#6b7280";

/// Rounds to the nearest whole percent, matching the existing statusline
/// convention (`printf "%.0f"`).
pub fn format_percent(percent: f64) -> String {
    format!("{:.0}%", percent.round())
}

/// "resets in Xd Yh" / "resets in Xh Ym" / "resets in Ym" /
/// "resets in <1m" / "resets now", taking `now` explicitly so this stays a
/// pure, deterministic function rather than reading the system clock itself.
pub fn format_countdown(resets_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    match format_remaining(resets_at, now) {
        Some(remaining) => format!("resets in {remaining}"),
        None => "resets now".to_string(),
    }
}

/// The bare remaining time - "Xd Yh" / "Xh Ym" / "Ym" / "<1m" - or `None`
/// once `resets_at` has passed.
fn format_remaining(resets_at: DateTime<Utc>, now: DateTime<Utc>) -> Option<String> {
    let remaining = resets_at - now;
    if remaining <= chrono::Duration::zero() {
        return None;
    }
    Some(format_duration_compact(remaining))
}

/// "Xd Yh" / "Xh Ym" / "Ym" / "<1m". Days kick in at 24h so a weekly
/// window reads "6d 10h" rather than "154h 34m". Shared by the reset
/// countdown and Burn Rate's runway.
pub fn format_duration_compact(d: chrono::Duration) -> String {
    let total_minutes = d.num_minutes();
    let days = total_minutes / (24 * 60);
    let hours = total_minutes / 60 % 24;
    let minutes = total_minutes % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        "<1m".to_string()
    }
}

/// Keypad-tile variant of `format_countdown`: the tile has room for about
/// a dozen characters, so it drops the "resets in" prefix.
fn format_countdown_short(resets_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    format_remaining(resets_at, now).unwrap_or_else(|| "now".to_string())
}

/// Everything needed to render one instance's current state, independent of
/// which controller (Encoder touch-strip feedback, Keypad title+icon) ends
/// up drawing it - both surfaces render from the same computed values so
/// they can never drift apart.
pub struct UsageDisplay {
    /// False for the "no data" state - so callers branch on this rather
    /// than on the placeholder text.
    pub has_data: bool,
    pub percent_text: String,
    pub color: String,
    pub detail_text: String,
    /// Shorter `detail_text` for the keypad tile's second line.
    pub tile_detail: String,
    /// Uppercase window name for styles that caption the value.
    pub label: &'static str,
    /// `percent_text` without the `%` sign, for the donut/ring centers.
    pub number_text: String,
    /// Clamped to 0..=100 - a genuine >100% (e.g. an overage) still shows as
    /// "105%" in `percent_text`, but an out-of-range bar/gauge value renders
    /// undefined on the actual hardware.
    pub bar_value: f64,
    /// The key's own marks and palette, so the keypad speedometer draws
    /// its zones where this key's colors actually change.
    pub marks: Marks,
    pub palette: Palette,
}

/// The uppercase caption for `window`.
fn window_label(window: WindowKind) -> &'static str {
    match window {
        WindowKind::Session => "SESSION",
        WindowKind::Weekly => "WEEKLY",
    }
}

/// Computes what to show for one window's current state, independent of
/// which controller ends up rendering it: `feedback_for_display` turns it
/// into a dial's `setFeedback` payload, `styles::build_styled_icon` into a
/// keypad image. Shared by the gauge, combo and styles.
pub fn build_display(
    snapshot: &UsageSnapshot,
    window: WindowKind,
    colors: &ColorSettings,
    now: DateTime<Utc>,
) -> UsageDisplay {
    let details = &snapshot.details;
    match window {
        WindowKind::Session => window_display(
            &snapshot.session,
            details.session_locked.as_deref(),
            window,
            colors,
            now,
        ),
        WindowKind::Weekly => window_display(
            &snapshot.weekly,
            details.weekly_locked.as_deref(),
            window,
            colors,
            now,
        ),
    }
}

/// The short word a locked window shows instead of its countdown. The raw
/// `locked_reason` never goes on a key (unknown length); a reason gets
/// its own word only once a live response has shown it, so for now every
/// reason reads "locked" (the hub logs the raw value when it changes).
fn lock_word(_reason: &str) -> &'static str {
    "locked"
}

fn window_display(
    window: &WindowUsage,
    locked: Option<&str>,
    kind: WindowKind,
    colors: &ColorSettings,
    now: DateTime<Utc>,
) -> UsageDisplay {
    let (detail, tile_detail) = match (locked.map(lock_word), window.resets_at) {
        (Some(word), Some(resets_at)) => (
            format!("{word} \u{b7} {}", format_countdown_short(resets_at, now)),
            word.to_string(),
        ),
        (Some(word), None) => (word.to_string(), word.to_string()),
        (None, Some(resets_at)) => (
            format_countdown(resets_at, now),
            format_countdown_short(resets_at, now),
        ),
        (None, None) => ("no reset info".to_string(), "\u{2014}".to_string()),
    };
    let level = colors.level(window.percent);
    make_display(
        window_label(kind),
        window.percent,
        colors.palette.color(level).to_string(),
        detail,
        tile_detail,
        colors,
    )
}

fn make_display(
    label: &'static str,
    percent: f64,
    color: String,
    detail_text: String,
    tile_detail: String,
    colors: &ColorSettings,
) -> UsageDisplay {
    let percent_text = format_percent(percent);
    UsageDisplay {
        has_data: true,
        number_text: percent_text.trim_end_matches('%').to_string(),
        percent_text,
        color,
        detail_text,
        tile_detail,
        label,
        bar_value: percent.clamp(0.0, 100.0),
        marks: colors.marks,
        palette: colors.palette.clone(),
    }
}

/// The payload for the shared `layouts/usage.json` dial strip (Usage Gauge
/// and Burn Rate): a flat object keyed by each layout item's `key` -
/// "percent" and "detail" are plain strings (Text items), "bar" is an
/// object updating both the fill value and its color in one push (Bar
/// items accept either a bare number/string for just `value`, or an object
/// for `value` plus other fields like `bar_fill_c`). Built in one place so
/// the two actions can't drift apart.
pub fn usage_feedback(bar: f64, color: &str, percent: &str, detail: &str) -> Value {
    json!({
        "bar": { "value": bar, "bar_fill_c": color },
        "percent": percent,
        "detail": detail,
    })
}

/// A gauge's dial feedback (see `usage_feedback`).
pub fn feedback_for_display(display: &UsageDisplay) -> Value {
    usage_feedback(
        display.bar_value,
        &display.color,
        &display.percent_text,
        &display.detail_text,
    )
}

/// Computed when `UsageSource::read()` fails - a clearly-labeled "no data"
/// state, never a blank or stale display.
pub fn error_display() -> UsageDisplay {
    UsageDisplay {
        has_data: false,
        percent_text: "\u{2014}".to_string(),
        color: DISABLED_COLOR.to_string(),
        detail_text: "no data".to_string(),
        tile_detail: "no data".to_string(),
        label: "USAGE",
        number_text: "\u{2014}".to_string(),
        bar_value: 0.0,
        marks: Marks::default(),
        palette: Palette::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::level::{ColorSettings, DEFAULT_NORMAL, DEFAULT_WATCH};
    use crate::source::MonthlyUsage;
    use chrono::TimeZone;

    fn dt(hour: u32, minute: u32, second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 13, hour, minute, second)
            .unwrap()
    }

    #[test]
    fn formats_percent_rounded_to_whole_number() {
        assert_eq!(format_percent(32.6), "33%");
        assert_eq!(format_percent(0.0), "0%");
        assert_eq!(format_percent(100.0), "100%");
    }

    #[test]
    fn countdown_with_hours_and_minutes() {
        assert_eq!(
            format_countdown(dt(22, 40, 0), dt(20, 30, 0)),
            "resets in 2h 10m"
        );
    }

    #[test]
    fn countdown_under_an_hour() {
        assert_eq!(
            format_countdown(dt(20, 45, 0), dt(20, 30, 0)),
            "resets in 15m"
        );
    }

    #[test]
    fn countdown_under_a_minute() {
        assert_eq!(
            format_countdown(dt(20, 30, 30), dt(20, 30, 0)),
            "resets in <1m"
        );
    }

    #[test]
    fn countdown_of_a_day_or_more_uses_days() {
        assert_eq!(
            format_countdown(
                dt(20, 30, 0) + chrono::Duration::minutes(154 * 60 + 34),
                dt(20, 30, 0)
            ),
            "resets in 6d 10h"
        );
    }

    #[test]
    fn short_countdown_drops_the_prefix() {
        assert_eq!(
            format_countdown_short(dt(22, 40, 0), dt(20, 30, 0)),
            "2h 10m"
        );
        assert_eq!(format_countdown_short(dt(20, 0, 0), dt(20, 30, 0)), "now");
    }

    #[test]
    fn compact_duration_formats() {
        assert_eq!(
            format_duration_compact(chrono::Duration::minutes(175)),
            "2h 55m"
        );
        assert_eq!(
            format_duration_compact(chrono::Duration::hours(22)),
            "22h 00m"
        );
        assert_eq!(
            format_duration_compact(chrono::Duration::minutes(3 * 24 * 60 + 4 * 60)),
            "3d 4h"
        );
        assert_eq!(
            format_duration_compact(chrono::Duration::minutes(45)),
            "45m"
        );
        assert_eq!(
            format_duration_compact(chrono::Duration::seconds(20)),
            "<1m"
        );
    }

    #[test]
    fn countdown_already_passed() {
        assert_eq!(format_countdown(dt(20, 0, 0), dt(20, 30, 0)), "resets now");
        assert_eq!(format_countdown(dt(20, 30, 0), dt(20, 30, 0)), "resets now");
    }

    fn snapshot() -> UsageSnapshot {
        UsageSnapshot {
            session: WindowUsage {
                percent: 33.0,
                resets_at: Some(dt(22, 40, 0)),
            },
            weekly: WindowUsage {
                percent: 29.0,
                resets_at: Some(Utc.with_ymd_and_hms(2026, 9, 17, 6, 0, 0).unwrap()),
            },
            monthly: MonthlyUsage {
                enabled: true,
                percent: Some(25.0),
                used_dollars: Some(12.5),
                limit_dollars: Some(50.0),
            },
            details: Default::default(),
        }
    }

    // Not production functions - the views go through `UsageDisplay` -
    // these two just compose the same pipeline for the JSON-shape
    // assertions below.
    fn build_feedback(snapshot: &UsageSnapshot, window: WindowKind, now: DateTime<Utc>) -> Value {
        feedback_for_display(&build_display(
            snapshot,
            window,
            &ColorSettings::default(),
            now,
        ))
    }

    fn error_feedback() -> Value {
        feedback_for_display(&error_display())
    }

    #[test]
    fn builds_session_feedback() {
        let feedback = build_feedback(&snapshot(), WindowKind::Session, dt(20, 30, 0));
        assert_eq!(feedback["percent"], "33%");
        assert_eq!(feedback["bar"]["value"], 33.0);
        assert_eq!(feedback["bar"]["bar_fill_c"], DEFAULT_NORMAL);
        assert_eq!(feedback["detail"], "resets in 2h 10m");
    }

    #[test]
    fn builds_weekly_feedback() {
        let feedback = build_feedback(&snapshot(), WindowKind::Weekly, dt(20, 30, 0));
        assert_eq!(feedback["percent"], "29%");
        assert_eq!(feedback["bar"]["bar_fill_c"], DEFAULT_NORMAL);
    }

    #[test]
    fn bar_value_is_clamped_but_percent_text_is_not() {
        let mut s = snapshot();
        s.session.percent = 142.0;
        let feedback = build_feedback(&s, WindowKind::Session, dt(20, 30, 0));
        assert_eq!(feedback["percent"], "142%");
        assert_eq!(feedback["bar"]["value"], 100.0);
    }

    #[test]
    fn error_feedback_is_a_clear_no_data_state() {
        let feedback = error_feedback();
        assert_eq!(feedback["detail"], "no data");
        assert_eq!(feedback["bar"]["value"], 0.0);
    }

    #[test]
    fn display_session() {
        let d = build_display(
            &snapshot(),
            WindowKind::Session,
            &ColorSettings::default(),
            dt(20, 30, 0),
        );
        assert_eq!(d.percent_text, "33%");
        assert_eq!(d.color, DEFAULT_NORMAL);
        assert_eq!(d.detail_text, "resets in 2h 10m");
        assert_eq!(d.tile_detail, "2h 10m");
        assert_eq!(d.bar_value, 33.0);
    }

    #[test]
    fn display_clamps_bar_value_but_not_percent_text() {
        let mut s = snapshot();
        s.session.percent = 142.0;
        let d = build_display(
            &s,
            WindowKind::Session,
            &ColorSettings::default(),
            dt(20, 30, 0),
        );
        assert_eq!(d.percent_text, "142%");
        assert_eq!(d.bar_value, 100.0);
    }

    #[test]
    fn error_display_is_a_clear_no_data_state() {
        let d = error_display();
        assert_eq!(d.detail_text, "no data");
        assert_eq!(d.bar_value, 0.0);
        assert_eq!(d.color, DISABLED_COLOR);
    }

    #[test]
    fn crossing_a_mark_changes_the_color() {
        let mut s = snapshot();
        s.session.percent = 60.0;
        let d = build_display(
            &s,
            WindowKind::Session,
            &ColorSettings::default(),
            dt(20, 30, 0),
        );
        assert_eq!(d.color, DEFAULT_WATCH);
    }

    #[test]
    fn custom_palette_is_used() {
        let mut colors = ColorSettings::default();
        colors.palette.normal = "#123456".to_string();
        let d = build_display(&snapshot(), WindowKind::Session, &colors, dt(20, 30, 0));
        assert_eq!(d.color, "#123456");
        assert_eq!(d.palette.normal, "#123456");
    }

    #[test]
    fn fast_burn_is_colored_by_actual_percent() {
        // Session 17:40-22:40; at 18:55 (25% elapsed) 20% used would project
        // to 80%, but only Burn Rate colors by pace.
        let mut s = snapshot();
        s.session.percent = 20.0;
        let d = build_display(
            &s,
            WindowKind::Session,
            &ColorSettings::default(),
            dt(18, 55, 0),
        );
        assert_eq!(d.color, DEFAULT_NORMAL);
    }

    #[test]
    fn display_labels_each_window() {
        let s = snapshot();
        let c = ColorSettings::default();
        assert_eq!(
            build_display(&s, WindowKind::Session, &c, dt(20, 30, 0)).label,
            "SESSION"
        );
        assert_eq!(
            build_display(&s, WindowKind::Weekly, &c, dt(20, 30, 0)).label,
            "WEEKLY"
        );
        assert_eq!(error_display().label, "USAGE");
    }

    #[test]
    fn a_locked_window_says_locked_instead_of_the_countdown() {
        let mut s = snapshot();
        s.session.percent = 100.0;
        s.details.session_locked = Some("session_limit".to_string());
        let c = ColorSettings::default();
        let d = build_display(&s, WindowKind::Session, &c, dt(20, 30, 0));
        assert_eq!(d.tile_detail, "locked");
        assert_eq!(d.detail_text, "locked \u{b7} 2h 10m");
        assert_eq!(d.percent_text, "100%");
        // The other window is not locked.
        let w = build_display(&s, WindowKind::Weekly, &c, dt(20, 30, 0));
        assert!(w.detail_text.starts_with("resets in "), "{}", w.detail_text);
    }

    #[test]
    fn a_locked_weekly_window_without_a_reset_time_just_says_locked() {
        let mut s = snapshot();
        s.weekly.resets_at = None;
        s.details.weekly_locked = Some("some new reason nobody has seen".to_string());
        let d = build_display(
            &s,
            WindowKind::Weekly,
            &ColorSettings::default(),
            dt(20, 30, 0),
        );
        assert_eq!(d.tile_detail, "locked");
        assert_eq!(d.detail_text, "locked");
    }

    #[test]
    fn an_unknown_reason_never_reaches_the_key() {
        assert_eq!(lock_word("weekly_limit_reached_for_this_org"), "locked");
        assert_eq!(lock_word(""), "locked");
    }

    #[test]
    fn number_text_strips_percent() {
        let c = ColorSettings::default();
        assert_eq!(
            build_display(&snapshot(), WindowKind::Session, &c, dt(20, 30, 0)).number_text,
            "33"
        );
        assert_eq!(error_display().number_text, "\u{2014}");
    }
}
