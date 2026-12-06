//! The Weekly by Surface key: `SHARE OF WEEK` over up to four rows of
//! name, percent and a thin bar. Text is drawn inside the SVG (see
//! tile.rs).

use crate::breakdown::{BreakdownDisplay, ShareRow};
use crate::level::DEFAULT_NORMAL;
use crate::tile::{self, Anchor, MUTED_TEXT_COLOR, TEXT_COLOR, TRACK_COLOR};

const TITLE: &str = "SHARE OF WEEK";
const FIRST_ROW_TOP: f64 = 24.0;
const ROW_HEIGHT: f64 = 19.0;
const LEFT: f64 = 6.0;
const RIGHT: f64 = 94.0;
const TRACK_WIDTH: f64 = RIGHT - LEFT;
const TRACK_HEIGHT: f64 = 3.0;

/// Every bar is one colour: a share is not a level against a mark.
const BAR_COLOR: &str = DEFAULT_NORMAL;

fn title() -> String {
    tile::text_line(16.0, 11.0, true, MUTED_TEXT_COLOR, TITLE)
}

fn row(row: &ShareRow, top: f64) -> String {
    let baseline = top + 11.0;
    let name = tile::text_at(
        LEFT,
        baseline,
        Anchor::Start,
        12.0,
        false,
        TEXT_COLOR,
        &row.name,
    );
    let percent = tile::text_at(
        RIGHT,
        baseline,
        Anchor::End,
        12.0,
        true,
        TEXT_COLOR,
        &row.percent_text,
    );
    let track_y = top + 14.0;
    let track = format!(
        r#"<rect x="{LEFT}" y="{track_y}" width="{TRACK_WIDTH}" height="{TRACK_HEIGHT}" rx="1.5" fill="{TRACK_COLOR}" />"#
    );
    let fill = if row.bar_value > 0.0 {
        // At least as wide as it is tall, so 1% still shows.
        let width = (TRACK_WIDTH * row.bar_value / 100.0).max(TRACK_HEIGHT);
        format!(
            r#"<rect x="{LEFT}" y="{track_y}" width="{width:.2}" height="{TRACK_HEIGHT}" rx="1.5" fill="{BAR_COLOR}" />"#
        )
    } else {
        String::new()
    };
    format!("{name}{percent}{track}{fill}")
}

fn render_svg(display: &BreakdownDisplay) -> String {
    let body = match display {
        BreakdownDisplay::NoData => tile::text_line(60.0, 14.0, false, MUTED_TEXT_COLOR, "no data"),
        BreakdownDisplay::NoBreakdown => {
            tile::text_line(60.0, 13.0, false, MUTED_TEXT_COLOR, "no breakdown")
        }
        BreakdownDisplay::Rows(rows) => rows
            .iter()
            .enumerate()
            .map(|(i, r)| row(r, FIRST_ROW_TOP + ROW_HEIGHT * i as f64))
            .collect(),
    };
    tile::svg(&format!("{}{body}", title()))
}

/// Builds the `image` string OpenDeck's `setImage` event expects.
pub fn build_breakdown_icon(display: &BreakdownDisplay) -> String {
    tile::data_uri(&render_svg(display))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::breakdown::build_breakdown;
    use crate::breakdown::tests::{four, snapshot};

    fn rows_svg() -> String {
        render_svg(&build_breakdown(Some(&snapshot(four()))))
    }

    /// The whole image, byte for byte, so a layout change shows up here.
    #[test]
    fn the_full_svg_is_pinned() {
        assert_eq!(rows_svg(), PINNED_SVG);
    }

    const PINNED_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 100\"><rect x=\"0\" y=\"0\" width=\"100\" height=\"100\" fill=\"#111827\" /><text x=\"50\" y=\"16\" text-anchor=\"middle\" font-family=\"sans-serif\" font-size=\"11\" font-weight=\"700\" fill=\"#d1d5db\">SHARE OF WEEK</text><text x=\"6\" y=\"35\" text-anchor=\"start\" font-family=\"sans-serif\" font-size=\"12\" font-weight=\"500\" fill=\"#f9fafb\">Code</text><text x=\"94\" y=\"35\" text-anchor=\"end\" font-family=\"sans-serif\" font-size=\"12\" font-weight=\"700\" fill=\"#f9fafb\">48%</text><rect x=\"6\" y=\"38\" width=\"88\" height=\"3\" rx=\"1.5\" fill=\"#374151\" /><rect x=\"6\" y=\"38\" width=\"42.24\" height=\"3\" rx=\"1.5\" fill=\"#d97757\" /><text x=\"6\" y=\"54\" text-anchor=\"start\" font-family=\"sans-serif\" font-size=\"12\" font-weight=\"500\" fill=\"#f9fafb\">Chat</text><text x=\"94\" y=\"54\" text-anchor=\"end\" font-family=\"sans-serif\" font-size=\"12\" font-weight=\"700\" fill=\"#f9fafb\">9%</text><rect x=\"6\" y=\"57\" width=\"88\" height=\"3\" rx=\"1.5\" fill=\"#374151\" /><rect x=\"6\" y=\"57\" width=\"7.92\" height=\"3\" rx=\"1.5\" fill=\"#d97757\" /><text x=\"6\" y=\"73\" text-anchor=\"start\" font-family=\"sans-serif\" font-size=\"12\" font-weight=\"500\" fill=\"#f9fafb\">Cowork</text><text x=\"94\" y=\"73\" text-anchor=\"end\" font-family=\"sans-serif\" font-size=\"12\" font-weight=\"700\" fill=\"#f9fafb\">0%</text><rect x=\"6\" y=\"76\" width=\"88\" height=\"3\" rx=\"1.5\" fill=\"#374151\" /><text x=\"6\" y=\"92\" text-anchor=\"start\" font-family=\"sans-serif\" font-size=\"12\" font-weight=\"500\" fill=\"#f9fafb\">Other</text><text x=\"94\" y=\"92\" text-anchor=\"end\" font-family=\"sans-serif\" font-size=\"12\" font-weight=\"700\" fill=\"#f9fafb\">4%</text><rect x=\"6\" y=\"95\" width=\"88\" height=\"3\" rx=\"1.5\" fill=\"#374151\" /><rect x=\"6\" y=\"95\" width=\"3.52\" height=\"3\" rx=\"1.5\" fill=\"#d97757\" /></svg>";

    #[test]
    fn draws_the_title_and_every_row() {
        let svg = rows_svg();
        assert!(svg.contains(">SHARE OF WEEK</text>"), "{svg}");
        for text in ["Code", "48%", "Chat", "9%", "Cowork", "0%", "Other", "4%"] {
            assert!(svg.contains(&format!(">{text}</text>")), "{text}: {svg}");
        }
    }

    #[test]
    fn a_zero_share_draws_only_the_track() {
        let svg = rows_svg();
        // Four tracks, three fills (Cowork is 0%).
        assert_eq!(svg.matches(TRACK_COLOR).count(), 4, "{svg}");
        assert_eq!(svg.matches(BAR_COLOR).count(), 3, "{svg}");
    }

    #[test]
    fn rows_stay_inside_the_key() {
        let svg = rows_svg();
        // The fourth row's track is the lowest thing drawn.
        let last_track_y = FIRST_ROW_TOP + ROW_HEIGHT * 3.0 + 14.0;
        assert!(last_track_y + TRACK_HEIGHT <= 100.0);
        assert!(svg.contains(&format!(r#"y="{last_track_y}""#)), "{svg}");
    }

    #[test]
    fn empty_states_keep_the_title() {
        let no_data = render_svg(&BreakdownDisplay::NoData);
        assert!(no_data.contains(">SHARE OF WEEK</text>"), "{no_data}");
        assert!(no_data.contains(">no data</text>"), "{no_data}");
        let none = render_svg(&BreakdownDisplay::NoBreakdown);
        assert!(none.contains(">no breakdown</text>"), "{none}");
    }

    #[test]
    fn the_icon_is_a_data_uri() {
        assert!(
            build_breakdown_icon(&BreakdownDisplay::NoData)
                .starts_with("data:image/svg+xml;base64,")
        );
    }
}
