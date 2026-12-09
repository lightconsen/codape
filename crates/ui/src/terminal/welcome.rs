//! The welcome page drawn while the transcript is empty: the
//! block-letter wordmark, the session-facts card, and the fallbacks for
//! terminals too small to hold either.

use crate::themes::Theme;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// `CODAPE` in half blocks, four rows tall.
///
/// Seven glyph rows folded in pairs, so the wordmark costs four of the sixteen
/// rows the card has at 80x24. Drawn as ordinary styled spans: the kitty
/// graphics protocol writes outside the cell buffer and fights the virtualised
/// transcript, so every picture in this UI is text.
pub(super) const WELCOME_WORDMARK: &str = r"
▄▀▀▀▄ ▄▀▀▀▄ █▀▀▀▄ ▄▀▀▀▄ █▀▀▀▄ █▀▀▀▀
█     █   █ █   █ █▄▄▄█ █▄▄▄▀ █▄▄▄
█   ▄ █   █ █   █ █   █ █     █
 ▀▀▀   ▀▀▀  ▀▀▀▀  ▀   ▀ ▀     ▀▀▀▀▀
";

/// The welcome page is drawn inside a box no wider than this. Two columns
/// beyond the longest hint keep the text off the right border.
pub(super) const WELCOME_CARD_MAX_WIDTH: usize = 64;
/// Below this width the box cannot hold the block wordmark (35 columns plus
/// its indent) and the page falls back to plain lines.
pub(super) const WELCOME_CARD_MIN_WIDTH: usize = 39;
/// Rows the full welcome card occupies, including its border.
///
/// This is also the message pane's height at 80x24, so growing the card past
/// it would push the wordmark off the top of the page on the most common
/// terminal size. [`the_welcome_card_fits_the_message_pane_at_80x24`] pins it.
pub(super) const WELCOME_CARD_HEIGHT: usize = 16;

/// The welcome page shown while the transcript is empty.
///
/// Modelled on Qwen Code's splash: a block-letter wordmark, a box of session
/// facts, and the resume tip underneath. The page is built from [`Line`]s
/// rather than a boxed widget because the transcript is not a widget, and a
/// terminal too small for the box gets plain centred lines instead of a clipped
/// one.
///
/// One deliberate departure from the reference: the wordmark and the facts are
/// stacked, not side by side. Qwen draws them across a full-width terminal;
/// here the card is capped at [`WELCOME_CARD_MAX_WIDTH`] and a split view
/// halves it again, so a side-by-side layout would clip either the box or the
/// wordmark rather than shrink gracefully.
pub(super) fn render_welcome_art(
    theme: &Theme,
    width: usize,
    viewport_height: usize,
    model: &str,
    provider: &str,
    cwd: &str,
) -> Vec<Line<'static>> {
    let facts = WelcomeFacts {
        model,
        provider,
        cwd,
    };
    if width >= WELCOME_CARD_MIN_WIDTH && viewport_height >= WELCOME_CARD_HEIGHT {
        welcome_card(theme, width, &facts)
    } else {
        welcome_plain(theme, &facts, width)
    }
}

/// What the welcome page reports about the session.
///
/// A struct rather than four positional arguments: every field is a plain
/// string the REPL already pushes, so a `&str` at the wrong position would
/// compile and print the directory where the model belongs.
///
/// The branch is not here. The card is sixteen rows and the facts are its
/// middle; the statusline already reports the branch on every frame, and
/// spending a row on a second copy would push the wordmark off at 80x24.
pub(super) struct WelcomeFacts<'a> {
    model: &'a str,
    provider: &'a str,
    cwd: &'a str,
}

/// The boxed welcome page.
///
/// The card hugs the left edge: the transcript is a log, and a centred card
/// floats away from the text it introduces. Colour carries the hierarchy
/// instead of position: the wordmark is a gradient, the session facts each have
/// their own colour, and the tips are dim.
pub(super) fn welcome_card(
    theme: &Theme,
    width: usize,
    facts: &WelcomeFacts<'_>,
) -> Vec<Line<'static>> {
    let card_width = width.min(WELCOME_CARD_MAX_WIDTH);
    let inner = card_width.saturating_sub(2);
    let indent = "";
    let border = Style::default().fg(theme.border);
    let muted = Style::default().fg(theme.dim);

    let mut lines = Vec::with_capacity(WELCOME_CARD_HEIGHT);
    lines.push(card_border(indent, '╭', '╮', inner, border));
    lines.push(card_row(indent, "", muted, inner, border));

    // The wordmark is a picture: every row is left-aligned at the same column
    // and coloured by column, so centring or re-indenting one row would shear
    // the letters apart.
    for (row, art) in WELCOME_WORDMARK
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
    {
        lines.push(card_row_spans(
            indent,
            wordmark_spans(art, row),
            inner,
            border,
        ));
    }

    lines.push(card_row(indent, "", muted, inner, border));
    lines.push(card_row_spans(indent, title_spans(theme), inner, border));
    // No blank between the title and the facts. The card is exactly as tall
    // as the message pane at 80x24, and the *first* rows are what a taller card
    // loses, so an inserted blank would cost the top border and the wordmark.
    for spans in fact_rows(theme, facts, inner) {
        lines.push(card_row_spans(indent, spans, inner, border));
    }
    lines.push(card_row(indent, "", muted, inner, border));
    for spans in hint_rows(theme) {
        lines.push(card_row_spans(indent, spans, inner, border));
    }
    lines.push(card_row(indent, "", muted, inner, border));
    lines.push(card_border(indent, '╰', '╯', inner, border));
    lines
}

/// `>_ Codape (v0.2.1)`, the card's title: a prompt caret and the version.
pub(super) fn title_spans(theme: &Theme) -> Vec<Span<'static>> {
    vec![
        Span::raw("  "),
        Span::styled(
            ">_",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            " Codape",
            Style::default()
                .fg(theme.foreground)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" (v{})", env!("CARGO_PKG_VERSION")),
            Style::default().fg(theme.dim),
        ),
    ]
}

/// One row per fact, each labelled so the value is readable on its own.
///
/// The reference puts provider and model on one line and the directory under
/// it. At this width a `provider | model` line truncates in the middle of a
/// model name, which is the one fact a user is most likely to check, so each
/// gets its own row here.
pub(super) fn fact_rows(
    theme: &Theme,
    facts: &WelcomeFacts<'_>,
    inner: usize,
) -> Vec<Vec<Span<'static>>> {
    /// Columns the indent and the label take, so a path knows its own budget.
    const PREFIX: usize = 2 + LABEL_WIDTH;

    let label = Style::default().fg(theme.dim);
    let mut rows = Vec::with_capacity(3);
    let mut row = |name: &str, value: String, style: Style| {
        if value.is_empty() {
            return;
        }
        rows.push(vec![
            Span::raw("  "),
            Span::styled(format!("{name:<LABEL_WIDTH$}"), label),
            Span::styled(value, style),
        ]);
    };
    row(
        "Provider",
        facts.provider.to_string(),
        Style::default().fg(theme.accent_secondary),
    );
    row(
        "Model",
        facts.model.to_string(),
        Style::default().fg(theme.assistant),
    );
    row(
        "Directory",
        truncate_path_start(facts.cwd, inner.saturating_sub(PREFIX)),
        Style::default().fg(theme.foreground),
    );
    rows
}

/// Columns the fact labels occupy, including their gap after the indent.
pub(super) const LABEL_WIDTH: usize = 10;

/// Keep the end of a path, marking the cut with `…`.
///
/// The leaf directory is what tells the user which checkout they are in, so a
/// long path loses its start — the same choice a shell prompt makes. The cut
/// prefers a component boundary, because `…/work/codape` reads as a path while
/// `…k/codape` reads as a typo.
pub(super) fn truncate_path_start(path: &str, width: usize) -> String {
    let total = unicode_width::UnicodeWidthStr::width(path);
    if total <= width {
        return path.to_string();
    }
    // One column for the ellipsis itself.
    let Some(room) = width.checked_sub(1) else {
        return String::new();
    };

    // Walk components from the right, keeping as many as fit.
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0;
    for component in path.rsplit('/') {
        if component.is_empty() {
            continue;
        }
        let component_width =
            unicode_width::UnicodeWidthStr::width(component) + usize::from(!kept.is_empty());
        if used + component_width > room {
            break;
        }
        used += component_width;
        kept.push(component);
    }
    if kept.is_empty() {
        // A single component longer than the row: fall back to its tail.
        let tail = truncate_to_width_from_end(path, room);
        return format!("…{tail}");
    }
    kept.reverse();
    format!("…/{}", kept.join("/"))
}

/// The last `width` columns of `text`, cut on a character boundary.
pub(super) fn truncate_to_width_from_end(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars().rev() {
        let character_width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(1);
        if used + character_width > width {
            break;
        }
        out.insert(0, character);
        used += character_width;
    }
    out
}

/// What a new user needs: the command list and, below it, the resume tip.
///
/// `--continue` and `--resume` are the two flags that reconnect a session, and
/// a user who does not know they exist starts over instead of picking up where
/// they left off — the same reason Qwen's splash names them.
pub(super) fn hint_rows(theme: &Theme) -> Vec<Vec<Span<'static>>> {
    let dim = Style::default().fg(theme.dim);
    let key = |color| Style::default().fg(color).add_modifier(Modifier::BOLD);
    vec![
        vec![
            Span::raw("  "),
            Span::styled("Type ", dim),
            Span::styled("/help", key(theme.accent)),
            Span::styled(" for commands", dim),
        ],
        vec![
            Span::raw("  "),
            Span::styled("Resume with ", dim),
            Span::styled("--continue", key(theme.accent_secondary)),
            Span::styled(" or ", dim),
            Span::styled("--resume", key(theme.accent_secondary)),
        ],
    ]
}

/// The wordmark as coloured spans.
///
/// The colour runs blue → purple across the columns and brightens down the
/// rows, so the mark reads as one object rather than six differently coloured
/// letters. Whitespace is emitted unstyled: a styled space would paint over the
/// gap between letters and draw visible bands.
///
/// The ramp is the blue → purple of the reference splash, not the theme's
/// accents: the page is the one place the product names itself, and a wordmark
/// that re-tinted per theme would be a different logo in each one.
pub(super) fn wordmark_spans(art: &str, row: usize) -> Vec<Span<'static>> {
    const RAMP: [Color; 5] = [
        Color::Rgb(96, 165, 250),
        Color::Rgb(129, 140, 248),
        Color::Rgb(167, 139, 250),
        Color::Rgb(192, 132, 252),
        Color::Rgb(244, 114, 182),
    ];

    let columns = art.chars().count().max(1);
    let mut spans = vec![Span::raw("  ")];
    for (column, character) in art.chars().enumerate() {
        if character == ' ' {
            spans.push(Span::raw(" "));
            continue;
        }
        // The column picks the step along the ramp; the row lightens it so the
        // letters do not look flat. Integer arithmetic throughout: a float ramp
        // would need a cast per channel, and the `round` in one is enough to
        // put two neighbouring cells a whole step apart.
        let index = column
            .saturating_mul(RAMP.len())
            .saturating_div(columns)
            .min(RAMP.len() - 1);
        let row_shade = u8::try_from(row.min(3)).unwrap_or(3);
        spans.push(Span::styled(
            character.to_string(),
            Style::default()
                .fg(lighten(RAMP[index], row_shade * 12))
                .add_modifier(Modifier::BOLD),
        ));
    }
    spans
}

/// `color` brightened by `amount` per channel, saturating at 255.
///
/// A non-RGB colour is returned unchanged rather than converted: the ramp is
/// always RGB, so the branch only guards against a future caller handing in an
/// ANSI index the terminal might not have.
pub(super) fn lighten(color: Color, amount: u8) -> Color {
    let Color::Rgb(r, g, b) = color else {
        return color;
    };
    let lift = |channel: u8| channel.saturating_add(amount);
    Color::Rgb(lift(r), lift(g), lift(b))
}

/// Plain welcome lines, used when the box would not fit.
///
/// The wordmark is dropped rather than clipped: half a wordmark is not a
/// wordmark, and the `>_ Codape` title plus the facts are what have to survive.
pub(super) fn welcome_plain(
    theme: &Theme,
    facts: &WelcomeFacts<'_>,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(""),
        Line::from(title_spans(theme)),
        Line::from(""),
    ];
    for spans in fact_rows(theme, facts, width) {
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));
    for spans in hint_rows(theme) {
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  Ctrl+D to exit",
        Style::default().fg(theme.dim),
    )));
    lines.push(Line::from(""));
    lines
}
pub(super) fn card_border(
    indent: &str,
    left: char,
    right: char,
    inner: usize,
    style: Style,
) -> Line<'static> {
    Line::from(Span::styled(
        format!("{indent}{left}{}{right}", "─".repeat(inner)),
        style,
    ))
}

pub(super) fn card_row(
    indent: &str,
    text: &str,
    style: Style,
    inner: usize,
    border: Style,
) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{indent}│"), border),
        Span::styled(center_padded(text, inner), style),
        Span::styled("│", border),
    ])
}

/// A card row built from styled spans, left-aligned and padded to `inner`.
///
/// Content longer than the card is truncated span by span; the row still ends
/// at the border, so a long model name cannot break the box.
pub(super) fn card_row_spans(
    indent: &str,
    spans: Vec<Span<'static>>,
    inner: usize,
    border: Style,
) -> Line<'static> {
    let mut remaining = inner;
    let mut rendered: Vec<Span<'static>> = Vec::new();
    for span in spans {
        if remaining == 0 {
            break;
        }
        let content = span.content.to_string();
        let width = unicode_width::UnicodeWidthStr::width(content.as_str());
        if width <= remaining {
            remaining -= width;
            rendered.push(span);
        } else {
            let truncated = truncate_to_width(&content, remaining);
            let truncated_width = unicode_width::UnicodeWidthStr::width(truncated.as_str());
            remaining = remaining.saturating_sub(truncated_width);
            rendered.push(Span::styled(truncated, span.style));
            break;
        }
    }
    if remaining > 0 {
        rendered.push(Span::raw(" ".repeat(remaining)));
    }

    let mut line = vec![Span::styled(format!("{indent}│"), border)];
    line.extend(rendered);
    line.push(Span::styled("│", border));
    Line::from(line)
}

/// Pad `text` with spaces so it is centred in `width` display columns.
///
/// A string longer than the space is truncated first; the caller passes text
/// that renders as a single line.
pub(super) fn center_padded(text: &str, width: usize) -> String {
    let text = truncate_to_width(text, width);
    let text_width = unicode_width::UnicodeWidthStr::width(text.as_str());
    let total_pad = width.saturating_sub(text_width);
    let left = total_pad / 2;
    format!(
        "{}{}{}",
        " ".repeat(left),
        text,
        " ".repeat(total_pad - left)
    )
}

pub(super) fn truncate_to_width(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let character_width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(1);
        if used + character_width > width {
            break;
        }
        out.push(character);
        used += character_width;
    }
    out
}
