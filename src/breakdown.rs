//! Weekly by Surface: the usage response's `seven_day_breakdown` rows -
//! each surface's (Claude Code, Chats, Cowork, Other) share of the weekly
//! limit - shaped for the key. Shares, not parts of the weekly figure:
//! they are never summed or compared with it.

use crate::format::format_percent;
use crate::source::{SurfaceShare, UsageSnapshot};

/// The key has room for four rows; any past the fourth are dropped.
pub const MAX_ROWS: usize = 4;

/// Widest unknown surface name shown, in columns (see `display_width`), so
/// it can't run into the percent.
const NAME_COLUMNS: usize = 8;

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
        _ => cut_to_columns(&share.name, NAME_COLUMNS),
    }
}

/// The longest start of `name` that fits in `columns`. A wide character
/// that would cross the edge is dropped whole; a zero-width mark right
/// after the last kept character stays with it.
fn cut_to_columns(name: &str, columns: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in name.chars() {
        used += display_width(c);
        if used > columns {
            break;
        }
        out.push(c);
    }
    out
}

/// Columns a character takes, roughly as a terminal would count them: 0
/// for combining marks, joiners and variation selectors, 2 for East Asian
/// wide/fullwidth characters and emoji, 1 otherwise. The key's font is
/// proportional, so this only keeps wide scripts from overflowing; it is a
/// small table rather than a new dependency for a fallback path.
fn display_width(c: char) -> usize {
    match u32::from(c) {
        // Combining marks, zero-width space/joiners, variation selectors.
        0x0300..=0x036F
        | 0x1AB0..=0x1AFF
        | 0x1DC0..=0x1DFF
        | 0x200B..=0x200F
        | 0x20D0..=0x20FF
        | 0xFE00..=0xFE0F
        | 0xFE20..=0xFE2F
        | 0xE0100..=0xE01EF => 0,
        // Hangul Jamo, CJK and Japanese/Korean blocks, fullwidth forms.
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        // Emoji and pictographs, then CJK extensions B and on.
        | 0x1F300..=0x1F64F
        | 0x1F680..=0x1F6FF
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// The share as text shows it: a negative share means nothing, so it reads
/// 0 (never `-0%`); over 100 stays, as Anthropic reported it. Compared, not
/// `max`ed, so `-0.0` comes out as `0.0`.
fn share_percent(percent: f64) -> f64 {
    if percent > 0.0 { percent } else { 0.0 }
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
            percent_text: format_percent(share_percent(share.percent)),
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

    fn first_name(name: &str) -> String {
        let shares = vec![share("new_thing", name, 1.0)];
        rows(build_breakdown(Some(&snapshot(shares))))[0]
            .name
            .clone()
    }

    /// Wide characters take two columns, so fewer of them fit.
    #[test]
    fn an_unknown_name_is_cut_by_display_width() {
        assert_eq!(first_name("新しい表面です"), "新しい表");
        assert_eq!(first_name("ＡＢＣＤＥＦ"), "ＡＢＣＤ");
        assert_eq!(first_name("🚀🚀🚀🚀🚀"), "🚀🚀🚀🚀");
        assert_eq!(first_name("ab新しい表面"), "ab新しい");
        // A wide character that would cross the edge is dropped whole.
        assert_eq!(first_name("abcdefg新"), "abcdefg");
        assert_eq!(first_name("Short"), "Short");
    }

    /// Zero-width marks cost nothing and stay with the letter they follow.
    #[test]
    fn a_combining_mark_stays_with_its_letter() {
        let accented = "Cafe\u{301}teria Plus";
        assert_eq!(first_name(accented), "Cafe\u{301}teri");
        assert_eq!(first_name("abcdefgh\u{301}xyz"), "abcdefgh\u{301}");
        assert_eq!(first_name("ab\u{200d}cdefghij"), "ab\u{200d}cdefgh");
    }

    #[test]
    fn display_width_counts_columns() {
        assert_eq!(display_width('a'), 1);
        assert_eq!(display_width('é'), 1);
        assert_eq!(display_width('\u{301}'), 0);
        assert_eq!(display_width('\u{fe0f}'), 0);
        assert_eq!(display_width('新'), 2);
        assert_eq!(display_width('한'), 2);
        assert_eq!(display_width('Ａ'), 2);
        assert_eq!(display_width('🚀'), 2);
    }

    /// A negative share means nothing; it reads 0%, never `-0%`.
    #[test]
    fn a_negative_share_reads_zero() {
        let rows = rows(build_breakdown(Some(&snapshot(vec![
            share("chat", "Chats", -0.4),
            share("other", "Other", -3.0),
            share("cowork", "Cowork", -0.0),
        ]))));
        let texts: Vec<_> = rows.iter().map(|r| r.percent_text.as_str()).collect();
        assert_eq!(texts, ["0%", "0%", "0%"]);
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
