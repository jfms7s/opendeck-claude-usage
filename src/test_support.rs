//! Helpers shared by several modules' tests.

use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;

use crate::source::{MonthlyUsage, UsageSnapshot, WindowUsage};

/// The SVG inside a `data:image/svg+xml;base64,` image (`tile::data_uri`).
pub fn decode_svg(uri: &str) -> String {
    let prefix = "data:image/svg+xml;base64,";
    assert!(uri.starts_with(prefix), "got: {uri}");
    String::from_utf8(STANDARD.decode(&uri[prefix.len()..]).unwrap()).unwrap()
}

/// A usage window at `percent`, resetting at `resets_at`.
pub fn window(percent: f64, resets_at: Option<DateTime<Utc>>) -> WindowUsage {
    WindowUsage { percent, resets_at }
}

/// Extra usage switched on: 25 % of a $50 cap, $12.50 used.
pub fn monthly_on() -> MonthlyUsage {
    MonthlyUsage {
        enabled: true,
        percent: Some(25.0),
        used_dollars: Some(12.5),
        limit_dollars: Some(50.0),
    }
}

/// A snapshot of these two windows, with extra usage off and no details.
pub fn snapshot(session: WindowUsage, weekly: WindowUsage) -> UsageSnapshot {
    UsageSnapshot {
        session,
        weekly,
        monthly: MonthlyUsage {
            enabled: false,
            percent: None,
            used_dollars: None,
            limit_dollars: None,
        },
        details: Default::default(),
    }
}

/// The usage most render tests draw: session 33 % resetting 2026-09-13
/// 22:40 UTC, weekly 29 % resetting 2026-09-17 06:00 UTC, extra usage off.
pub fn sample_snapshot() -> UsageSnapshot {
    let at = |day, hour, minute| Utc.with_ymd_and_hms(2026, 9, day, hour, minute, 0).unwrap();
    snapshot(
        window(33.0, Some(at(13, 22, 40))),
        window(29.0, Some(at(17, 6, 0))),
    )
}

/// Asserts a dial's feedback and its shipped layout agree both ways: every
/// feedback key has a layout item to land in, and every layout item is fed
/// (an unfed item would show the layout's placeholder forever) - except
/// `static_keys`, fixed labels whose text the layout itself supplies.
pub fn assert_feedback_matches_layout(layout_json: &str, feedback: &Value, static_keys: &[&str]) {
    let layout: Value = serde_json::from_str(layout_json).unwrap();
    let items = layout["items"].as_array().unwrap();
    let feedback_keys: BTreeSet<&str> = feedback
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for k in static_keys {
        let item = items
            .iter()
            .find(|i| i["key"] == *k)
            .unwrap_or_else(|| panic!("layout has no static item keyed {k}"));
        assert!(item["value"].is_string(), "static item {k} has no value");
        assert!(!feedback_keys.contains(k), "feedback overwrites static {k}");
    }
    let fed_keys: BTreeSet<&str> = items
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .filter(|k| !static_keys.contains(k))
        .collect();
    let unplaced: Vec<_> = feedback_keys.difference(&fed_keys).collect();
    assert!(unplaced.is_empty(), "layout has no item keyed {unplaced:?}");
    let unfed: Vec<_> = fed_keys.difference(&feedback_keys).collect();
    assert!(
        unfed.is_empty(),
        "feedback never sets layout items {unfed:?}"
    );
}

/// The shipped manifest.
pub fn manifest() -> Value {
    serde_json::from_str(include_str!("../assets/manifest.json")).unwrap()
}

/// The manifest entry for action `uuid`, found by UUID (not by position,
/// so reordering the manifest's action list breaks nothing) and asserted
/// to be the only one.
pub fn manifest_entry(uuid: &str) -> Value {
    let manifest = manifest();
    let matches: Vec<&Value> = manifest["Actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["UUID"] == uuid)
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "manifest has {} entries for {uuid}",
        matches.len()
    );
    matches[0].clone()
}
