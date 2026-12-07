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

/// Most characters of an unknown surface name kept, whatever their width:
/// zero-width marks cost no columns, so without this a name of hundreds of
/// them would pass through whole.
const NAME_CHARS: usize = 32;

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

/// The longest start of `name` that fits in `columns` and `NAME_CHARS`. A
/// wide character that would cross the edge is dropped whole; a zero-width
/// mark right after the last kept character stays with it, but a joiner or
/// selector left with nothing to join or select is trimmed.
fn cut_to_columns(name: &str, columns: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in name.chars().take(NAME_CHARS) {
        used += display_width(c);
        if used > columns {
            break;
        }
        out.push(c);
    }
    trim_dangling_joiners(&mut out);
    out
}

const ZWJ: char = '\u{200D}';

fn is_variation_selector(c: char) -> bool {
    matches!(u32::from(c), 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
}

/// Drops a trailing zero-width joiner (its emoji was cut) and a trailing
/// variation selector with no character of its own before it. A selector
/// on a kept character (`❤️`) stays.
fn trim_dangling_joiners(name: &mut String) {
    loop {
        let mut tail = name.chars().rev();
        let dangling = match (tail.next(), tail.next()) {
            (Some(ZWJ), _) => true,
            (Some(last), before) if is_variation_selector(last) => {
                before.is_none_or(|b| b == ZWJ || is_variation_selector(b))
            }
            _ => false,
        };
        if !dangling {
            return;
        }
        name.pop();
    }
}

/// Columns a character takes, roughly as a terminal would count them: 0
/// for combining marks, joiners, variation selectors and tags, 2 for East
/// Asian wide/fullwidth characters and emoji, 1 otherwise. The key's font
/// is proportional, so this only keeps wide scripts from overflowing; it is
/// a small table rather than a new dependency for a fallback path.
///
/// The wide ranges follow Unicode 18.0 `EastAsianWidth.txt` (W and F) and
/// every `Emoji_Presentation` character in `emoji-data.txt`. In the BMP the
/// emoji are listed one by one, since their neighbours are narrow symbols;
/// elsewhere ranges are rounded out to whole blocks, so a few narrow or
/// unassigned characters inside them count 2, which only cuts a name sooner.
fn display_width(c: char) -> usize {
    match u32::from(c) {
        // Combining marks, zero-width space/joiners, invisible operators,
        // variation selectors, BOM, tags.
        0x0300..=0x036F
        | 0x1AB0..=0x1AFF
        | 0x1DC0..=0x1DFF
        | 0x200B..=0x200F
        | 0x2060..=0x2064
        | 0x20D0..=0x20FF
        | 0xFE00..=0xFE0F
        | 0xFE20..=0xFE2F
        | 0xFEFF
        | 0xE0000..=0xE007F
        | 0xE0100..=0xE01EF => 0,
        // BMP emoji with emoji presentation.
        0x231A..=0x231B
        | 0x23E9..=0x23EC
        | 0x23F0
        | 0x23F3
        | 0x25FD..=0x25FE
        | 0x2614..=0x2615
        | 0x2648..=0x2653
        | 0x267F
        | 0x2693
        | 0x26A1
        | 0x26AA..=0x26AB
        | 0x26BD..=0x26BE
        | 0x26C4..=0x26C5
        | 0x26CE
        | 0x26D4
        | 0x26EA
        | 0x26F2..=0x26F3
        | 0x26F5
        | 0x26FA
        | 0x26FD
        | 0x2705
        | 0x270A..=0x270B
        | 0x2728
        | 0x274C
        | 0x274E
        | 0x2753..=0x2755
        | 0x2757
        | 0x2795..=0x2797
        | 0x27B0
        | 0x27BF
        | 0x2B1B..=0x2B1C
        | 0x2B50
        | 0x2B55
        // Other BMP wide: Hangul Jamo, angle brackets, trigrams, CJK and
        // Japanese/Korean blocks, Hangul Jamo Extended-A, vertical, small
        // and fullwidth forms.
        | 0x1100..=0x115F
        | 0x2329..=0x232A
        | 0x2630..=0x2637
        | 0x268A..=0x268F
        | 0x2E80..=0xA4CF
        | 0xA960..=0xA97F
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE10..=0xFE19
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        // Ideographic symbols, Tangut, Khitan, Kana and Nushu; Tai Xuan
        // Jing and counting rods.
        | 0x16FE0..=0x1B2FF
        | 0x1D300..=0x1D37F
        // Mahjong, domino and playing cards, enclosed alphanumerics and
        // ideographs (🆗, 🈁, regional indicators), pictographs, emoticons,
        // transport, coloured shapes, supplemental symbols and Extended-A
        // (🩷).
        | 0x1F000..=0x1F2FF
        | 0x1F300..=0x1F64F
        | 0x1F680..=0x1F6FF
        | 0x1F7D0..=0x1F7FF
        | 0x1F900..=0x1FAFF
        // CJK extensions B and on.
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

    /// Emoji with emoji presentation are wide wherever they sit, including
    /// the BMP dingbats and the newer supplementary blocks.
    #[test]
    fn emoji_outside_the_main_blocks_are_wide() {
        for c in ['⚡', '✅', '✨', '⌚', '🩷', '🈁', '🆗', 'ꥠ'] {
            assert_eq!(display_width(c), 2, "{c:?} U+{:04X}", u32::from(c));
        }
        assert_eq!(first_name("⚡✅🩷⚡✅"), "⚡✅🩷⚡");
        assert_eq!(first_name("abcdefg✨"), "abcdefg");
    }

    /// Zero-width characters cost no columns, so the name is also capped at
    /// 32 characters: 500 zero-width spaces or a letter buried in combining
    /// marks can't pass through whole.
    #[test]
    fn a_zero_width_flood_is_capped() {
        assert_eq!(first_name(&"\u{200b}".repeat(500)), "\u{200b}".repeat(32));
        let buried = format!("a{}", "\u{301}".repeat(300));
        assert_eq!(first_name(&buried), format!("a{}", "\u{301}".repeat(31)));
    }

    /// A joiner or a lone variation selector left at the end once the emoji
    /// after it is dropped is trimmed; a selector on a kept emoji stays.
    #[test]
    fn no_joiner_dangles_after_the_cut() {
        let family = "ab\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
        assert_eq!(
            first_name(family),
            "ab\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"
        );
        assert_eq!(first_name("abcdefg\u{200d}\u{fe0f}🚀"), "abcdefg");
        assert_eq!(first_name("abcdefg❤\u{fe0f}xyz"), "abcdefg❤\u{fe0f}");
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
