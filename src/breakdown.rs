//! Weekly by Surface: the usage response's `seven_day_breakdown` rows -
//! each surface's (Claude Code, Chats, Cowork, Other) share of the weekly
//! limit - shaped for the key. Shares, not parts of the weekly figure:
//! they are never summed or compared with it.

use crate::format::format_percent;
use crate::source::{SurfaceShare, UsageSnapshot};

/// The key has room for four rows; any past the fourth are dropped.
pub const MAX_ROWS: usize = 4;

/// Longest unknown surface name shown, so it can't run into the percent.
const NAME_CHARS: usize = 8;

/// One surface's row on the key.
#[derive(Debug, Clone, PartialEq)]
pub struct ShareRow {
    pub name: String,
    pub percent_text: String,
    /// Clamped to 0..=100, the share of the weekly limit.
    pub bar_value: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BreakdownDisplay {
    /// The usage read failed (or is stale).
    NoData,
    /// The response had no usable breakdown.
    NoBreakdown,
    Rows(Vec<ShareRow>),
}

/// A short name for the key: the known surfaces by their `key`, anything
/// else by its `display_name`, cut to fit.
fn short_name(share: &SurfaceShare) -> String {
    match share.key.as_str() {
        "claude_code" => "Code".to_string(),
        "chat" => "Chat".to_string(),
        "cowork" => "Cowork".to_string(),
        "other" => "Other".to_string(),
        _ => share.name.chars().take(NAME_CHARS).collect(),
    }
}

pub fn build_breakdown(snapshot: Option<&UsageSnapshot>) -> BreakdownDisplay {
    let Some(snapshot) = snapshot else {
        return BreakdownDisplay::NoData;
    };
    let rows: Vec<ShareRow> = snapshot
        .details
        .weekly_shares
        .iter()
        .take(MAX_ROWS)
        .map(|share| ShareRow {
            name: short_name(share),
            percent_text: format_percent(share.percent),
            bar_value: share.percent.clamp(0.0, 100.0),
        })
        .collect();
    if rows.is_empty() {
        BreakdownDisplay::NoBreakdown
    } else {
        BreakdownDisplay::Rows(rows)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::source::{MonthlyUsage, WindowUsage};

    pub fn share(key: &str, name: &str, percent: f64) -> SurfaceShare {
        SurfaceShare {
            key: key.to_string(),
            name: name.to_string(),
            percent,
        }
    }

    pub fn snapshot(shares: Vec<SurfaceShare>) -> UsageSnapshot {
        let mut s = UsageSnapshot {
            session: WindowUsage {
                percent: 33.0,
                resets_at: None,
            },
            weekly: WindowUsage {
                percent: 29.0,
                resets_at: None,
            },
            monthly: MonthlyUsage {
                enabled: false,
                percent: None,
                used_dollars: None,
                limit_dollars: None,
            },
            details: Default::default(),
        };
        s.details.weekly_shares = shares;
        s
    }

    pub fn four() -> Vec<SurfaceShare> {
        vec![
            share("claude_code", "Claude Code", 48.0),
            share("chat", "Chats", 9.0),
            share("cowork", "Cowork", 0.0),
            share("other", "Other", 4.0),
        ]
    }

    fn rows(display: BreakdownDisplay) -> Vec<ShareRow> {
        match display {
            BreakdownDisplay::Rows(rows) => rows,
            other => panic!("expected rows, got {other:?}"),
        }
    }

    #[test]
    fn no_snapshot_is_no_data() {
        assert_eq!(build_breakdown(None), BreakdownDisplay::NoData);
    }

    #[test]
    fn a_snapshot_without_a_breakdown_says_so() {
        assert_eq!(
            build_breakdown(Some(&snapshot(Vec::new()))),
            BreakdownDisplay::NoBreakdown
        );
    }

    #[test]
    fn known_surfaces_get_short_names_in_the_response_order() {
        let rows = rows(build_breakdown(Some(&snapshot(four()))));
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Code", "Chat", "Cowork", "Other"]);
        assert_eq!(rows[0].percent_text, "48%");
        assert_eq!(rows[0].bar_value, 48.0);
        assert_eq!(rows[2].percent_text, "0%");
    }

    #[test]
    fn an_unknown_surface_uses_its_display_name_cut_to_fit() {
        let rows = rows(build_breakdown(Some(&snapshot(vec![share(
            "new_thing",
            "Brand New Surface",
            12.4,
        )]))));
        assert_eq!(rows[0].name, "Brand Ne");
        assert_eq!(rows[0].percent_text, "12%");
    }

    #[test]
    fn rows_past_the_fourth_are_dropped() {
        let mut shares = four();
        shares.push(share("fifth", "Fifth", 1.0));
        assert_eq!(rows(build_breakdown(Some(&snapshot(shares)))).len(), 4);
    }

    #[test]
    fn the_bar_is_clamped_but_the_percent_is_not() {
        let rows = rows(build_breakdown(Some(&snapshot(vec![
            share("chat", "Chats", 130.0),
            share("other", "Other", -3.0),
        ]))));
        assert_eq!(rows[0].percent_text, "130%");
        assert_eq!(rows[0].bar_value, 100.0);
        assert_eq!(rows[1].bar_value, 0.0);
    }
}
