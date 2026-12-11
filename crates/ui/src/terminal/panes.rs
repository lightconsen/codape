//! The side panes and overlays drawn around the message transcript:
//! the notification bar, the mod panel tabs and content, the statusline, the
//! todo panel, the permission bar, the input rule and footer, the inline
//! palette, and the full-screen overlay.
//!
//! Every entry point here takes the frame, the area it owns, and the shared
//! [`UiState`]; none of them mutates state, so the frame layout in
//! [`super::render_frame`] stays the single place that decides where things go.

use crate::state::UiState;
use crate::statusline::Statusline;
use crate::terminal::{input_wrap_width, wrap_text, wrapped_rows_with_blanks};
use crate::themes::Theme;
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
/// Render a compact notification bar above the statusline.
pub(super) fn render_notification_bar(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    center: &mut crate::notification_center::NotificationCenter,
    theme: &Theme,
) {
    use crate::notification_center::NotificationKind;

    if let Some(notif) = center.latest() {
        let (icon, color) = match notif.kind {
            NotificationKind::Info => ("ℹ", theme.notif_info),
            NotificationKind::Warning => ("⚠", theme.notif_warning),
            NotificationKind::Error => ("✗", theme.notif_error),
            NotificationKind::Success => ("✓", theme.success),
            NotificationKind::Teaser => ("✦", theme.tool),
            NotificationKind::Progress => ("⟳", theme.accent_secondary),
        };
        let text = format!(
            " {} {}  ({} unseen)",
            icon,
            notif.message,
            center.unseen_count()
        );
        let line = Line::from(Span::styled(text, Style::default().fg(color)));
        let paragraph = Paragraph::new(line);
        frame.render_widget(paragraph, area);

        // Mark as seen
        center.mark_seen();
    }
}

/// One view the left pane remembers.
fn render_pane_tabs(frame: &mut Frame, area: ratatui::layout::Rect, state: &UiState) {
    if area.height == 0 {
        return;
    }
    // Only the title is drawn: the content is what the pane below already
    // shows for the current tab, and a bar that repeated it would be a second
    // place to read.
    let mut spans: Vec<Span> = Vec::new();
    // The pane is half a narrow terminal, so the bar has to fit in what it
    // has: labels are cut to the row and an ellipsis says a tab is there. A
    // hard clip at the edge would leave half a name and no sign there is more.
    let mut used = 0usize;
    let budget = usize::from(area.width);
    for (index, tab) in state.pane_tabs.iter().enumerate() {
        let separator = if index > 0 { " │ " } else { "" };
        let label = format!(" {}:{} ", index + 1, tab.title);
        let width = separator.chars().count() + label.chars().count();
        if used + width > budget {
            let left = budget.saturating_sub(used);
            if left > 3 {
                spans.push(Span::styled(" …", Style::default().fg(state.theme.dim)));
            }
            break;
        }
        used += width;
        if !separator.is_empty() {
            spans.push(Span::styled(
                separator,
                Style::default().fg(state.theme.dim),
            ));
        }
        let selected = index == state.pane_tab_index;
        // `1:` rather than a mark alone, because the number is what the
        // tab-switch keys walk and a bar without it would not say so.
        spans.push(Span::styled(
            label,
            if selected {
                Style::default()
                    .fg(state.theme.selection_fg)
                    .bg(state.theme.selection_bg)
            } else {
                Style::default().fg(state.theme.foreground)
            },
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub(super) fn render_left_pane(frame: &mut Frame, area: ratatui::layout::Rect, state: &UiState) {
    let content = if state.left_pane_content.is_empty() {
        "No file open.\nUse /open <path> to view a file, or /diff to review changes."
    } else {
        &state.left_pane_content
    };

    let title = if state.left_pane_title.is_empty() {
        "File Viewer"
    } else {
        &state.left_pane_title
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .style(Style::default().fg(state.theme.border));

    // The border belongs to the whole pane, so it is drawn once here and both
    // branches below work inside it. A tab bar, when there is one, is the
    // pane's first row inside that border.
    frame.render_widget(block.clone(), area);
    let inner = block.inner(area);
    let body = if state.pane_tabs.len() > 1 {
        // More than one view open gets a tab bar: one line, the open views in
        // the order they were opened, the current one marked. A single view
        // does not, because a bar of one tab costs a line of the file to say
        // nothing.
        let chunks = ratatui::layout::Layout::vertical([
            ratatui::layout::Constraint::Length(1),
            ratatui::layout::Constraint::Min(1),
        ])
        .split(inner);
        render_pane_tabs(frame, chunks[0], state);
        chunks[1]
    } else {
        inner
    };

    // A diff is drawn line by line with its kind's colour and no wrapping: a
    // wrapped diff line is not the line the file has, and the gutter mark has
    // to stay next to the text it marks. Everything else keeps the file
    // viewer's wrapped plain-text rendering.
    if state.left_pane_is_diff {
        let parsed = crate::diff::parse_unified(content);
        // The list and the patch sit inside the border the tab bar was drawn
        // in, so the title still says what the pane is showing.
        let inner = body;
        // A patch of several files gets a file list above the patch. One file
        // does not: the row would repeat the header already on screen and take
        // a line the patch needs.
        let files = crate::diff::files(&parsed);
        let list_height = if files.len() > 1 {
            u16::try_from(files.len() + 1)
                .unwrap_or(u16::MAX)
                .min(inner.height / 2)
        } else {
            0
        };
        let (list_area, patch_area) = if list_height > 0 {
            let chunks = ratatui::layout::Layout::vertical([
                ratatui::layout::Constraint::Length(list_height),
                ratatui::layout::Constraint::Min(1),
            ])
            .split(inner);
            (Some(chunks[0]), chunks[1])
        } else {
            (None, inner)
        };

        let lines: Vec<Line> = parsed
            .into_iter()
            .map(|line| {
                let colour = match line.kind {
                    crate::diff::DiffLineKind::Added => state.theme.success,
                    crate::diff::DiffLineKind::Removed => state.theme.error,
                    crate::diff::DiffLineKind::HunkHeader => state.theme.accent_secondary,
                    // `NoNewline` is a note about the line above it, so it is
                    // dim like a header rather than coloured like content.
                    crate::diff::DiffLineKind::FileHeader
                    | crate::diff::DiffLineKind::NoNewline => state.theme.dim,
                    crate::diff::DiffLineKind::Context => state.theme.foreground,
                };
                Line::from(Span::styled(line.text, Style::default().fg(colour)))
            })
            .collect();

        if let Some(list_area) = list_area {
            // The file the pane is currently showing is the one highlighted,
            // because the list is a map of the patch: the row that says where
            // you are is worth more than a row that says where you started.
            let current = files
                .iter()
                .rev()
                .find(|file| file.start <= state.left_pane_scroll)
                .map_or(0, |file| file.start);
            let rows: Vec<Line> = files
                .iter()
                .map(|file| {
                    let selected = file.start == current;
                    let marker = if selected { "▸ " } else { "  " };
                    Line::from(vec![
                        Span::styled(
                            format!("{marker}{}", file.path),
                            Style::default().fg(if selected {
                                state.theme.accent
                            } else {
                                state.theme.foreground
                            }),
                        ),
                        Span::styled(
                            format!("  +{} -{}", file.added, file.removed),
                            Style::default().fg(state.theme.dim),
                        ),
                    ])
                })
                .collect();
            let list = Paragraph::new(rows).block(
                Block::default()
                    .borders(Borders::BOTTOM)
                    .style(Style::default().fg(state.theme.border)),
            );
            frame.render_widget(list, list_area);
        }

        let paragraph =
            Paragraph::new(lines).scroll((left_pane_scroll(state, patch_area.height), 0));
        frame.render_widget(paragraph, patch_area);
        return;
    }

    let wrapped = wrap_text(content, area.width.saturating_sub(2) as usize);
    let lines: Vec<Line> = wrapped
        .into_iter()
        .map(|s| Line::from(Span::styled(s, Style::default().fg(state.theme.foreground))))
        .collect();

    let paragraph = Paragraph::new(lines);
    frame.render_widget(paragraph, body);
}

/// How many lines the left pane is scrolled down.
///
/// Clamped so a diff longer than the pane stops at its last page instead of
/// scrolling past the end into blank rows.
fn left_pane_scroll(state: &UiState, pane_height: u16) -> u16 {
    let total = state.left_pane_content.lines().count();
    let visible = usize::from(pane_height.saturating_sub(2));
    let max = total.saturating_sub(visible);
    u16::try_from(state.left_pane_scroll.min(max)).unwrap_or(0)
}

pub(super) fn render_statusline(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    statusline: &Statusline,
    theme: &Theme,
) {
    if area.height == 0 {
        return;
    }
    let rendered = statusline.render(area.width as usize);
    let spans = rendered
        .split(" | ")
        .map(|s| Span::raw(s.to_string()))
        .collect::<Vec<_>>();
    let line = Line::from(spans);
    let paragraph = Paragraph::new(line)
        .style(Style::default().fg(theme.statusbar_fg))
        .alignment(Alignment::Left);
    // The pane is three rows tall; the text owns the middle row so the blank
    // space above and below it is the same.
    let text_area = Rect {
        y: area.y + area.height / 2,
        height: 1,
        ..area
    };
    frame.render_widget(paragraph, text_area);
}

/// Draw a mod's panels, top to bottom, directly under the conversation.
///
/// The rows are clipped to `area`, and the store's own height calculation is
/// what asked the layout for them, so in practice nothing is cut. Clipping
/// rather than refusing to draw is what keeps a resize from leaving a stale
/// frame: a panel taller than the terminal shows its top, which is the part a
/// status surface puts first.
pub(super) fn render_mod_panels(frame: &mut Frame, area: ratatui::layout::Rect, state: &UiState) {
    if area.height == 0 || area.width == 0 || state.panels.is_empty() {
        return;
    }
    let lines = state.panels.render(area.width as usize);
    if lines.is_empty() {
        return;
    }
    frame.render_widget(Paragraph::new(lines), area);
}

pub(super) fn render_todo_panel(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    panel: &crate::state::TodoPanel,
    theme: &Theme,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let padding = 2usize.min(area.width as usize);
    let lines: Vec<Line> = panel
        .render_rows()
        .into_iter()
        .enumerate()
        .map(|(index, (marker, text))| {
            // The row the model is on is the one being worked on, which is
            // more useful than its ordinal; the rest recede so the active row
            // reads first.
            let active = panel
                .items()
                .get(index)
                .is_some_and(|item| item.status == crate::state::TodoStatus::InProgress);
            let color = if active { theme.accent } else { theme.dim };
            Line::from(Span::styled(
                format!("{}{marker} {text}", " ".repeat(padding)),
                Style::default().fg(color),
            ))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

pub(super) fn render_permission_bar(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    bar: &crate::permission_bar::PermissionBar,
    theme: &Theme,
) {
    let color = bar.color(theme);
    let left_padding = 2usize.min(area.width as usize);
    let rendered = format!(
        "{}{}",
        " ".repeat(left_padding),
        bar.render((area.width as usize).saturating_sub(left_padding))
    );
    let line = Line::from(Span::styled(rendered, Style::default().fg(color)));
    let paragraph = Paragraph::new(line).alignment(Alignment::Left);
    frame.render_widget(paragraph, area);
}

/// A horizontal rule separating the transcript from the input box.
pub(super) fn render_input_rule(frame: &mut Frame, area: ratatui::layout::Rect, theme: &Theme) {
    render_input_rule_with_hint(frame, area, theme, None);
}

/// The rule above the input, with an optional label on its right end.
///
/// The label sits on the rule itself rather than in a row of its own: a held
/// prompt is a fact about the line below, and a new row would move the input
/// (and the cursor) every time one was set aside. Drawing it here also means
/// the rule keeps its full width, so the box's shape does not change.
pub(super) fn render_input_rule_with_hint(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    theme: &Theme,
    hint: Option<&str>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let border = Style::default().fg(theme.border);
    let width = area.width as usize;
    // `─` is three bytes per cell, so the rule is built by column count
    // rather than by truncating a byte string.
    let rule = |columns: usize| "─".repeat(columns);
    let mut spans = Vec::new();
    match hint {
        // The six cells are the two padding blanks inside the label and the two
        // that separate it from the rule and the edge.
        Some(hint) if unicode_width::UnicodeWidthStr::width(hint) + 6 < width => {
            let text = format!(" {hint} ");
            let used = unicode_width::UnicodeWidthStr::width(text.as_str());
            spans.push(Span::styled(rule(width.saturating_sub(used + 2)), border));
            spans.push(Span::styled(text, Style::default().fg(theme.dim)));
            spans.push(Span::styled("  ", border));
        }
        _ => spans.push(Span::styled(rule(width), border)),
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The badge the rule above the input carries while a prompt is set aside.
///
/// The first line only, clipped: the badge's job is to say "there is one, and
/// roughly what it was", and the whole text is one keypress away. A held
/// prompt of several lines keeps its first line plus an ellipsis, so a
/// wrapped paragraph does not read the same as a one-line question.
pub(super) fn stash_badge(held: &str) -> String {
    let mut preview: String = held
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(32)
        .collect();
    if held.lines().count() > 1 || held.chars().count() > 32 {
        preview.push('…');
    }
    format!("set aside: {preview}")
}

/// The single row a full-screen transcript keeps: how to get out.
pub(super) fn render_fullscreen_footer(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    state: &UiState,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let text = if state.transcript_footer.is_empty() {
        "Transcript — the same key again returns to the prompt".to_string()
    } else {
        state.transcript_footer.clone()
    };
    // Clipped here rather than wrapped: the footer is one row, and a wrapped
    // one would eat a second row out of the transcript.
    let mut clipped = String::new();
    let mut used = 0;
    for character in text.chars() {
        let width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
        if used + width > area.width.saturating_sub(2) as usize {
            break;
        }
        clipped.push(character);
        used += width;
    }
    let line = Line::from(Span::styled(
        format!(" {clipped} "),
        Style::default().fg(state.theme.dim),
    ));
    frame.render_widget(Paragraph::new(line), area);
}

pub(super) fn render_input(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    input: &crate::input::InputBuffer,
    history_search: Option<&crate::history_search::HistorySearch>,
    theme: &Theme,
) {
    // While a reverse search is open the pane shows the search, not the
    // buffer: the buffer is what Esc restores, so painting it would suggest
    // the query is being typed into it.
    if let Some(search) = history_search {
        render_history_search(frame, area, search, theme);
        return;
    }
    // Byte offsets are not columns: a CJK character occupies two cells. The
    // buffer reports its rows and the cursor's row/column in display units, so
    // a wrapped or multi-line buffer places the cursor on the right cell.
    let wrap = input_wrap_width(area.width);
    let rows = input.display_rows(wrap);
    let (cursor_row, cursor_col) = input.display_cursor(wrap);
    let height = (area.height as usize).max(1);
    // Normally every row fits; when the pane is capped, keep the cursor row
    // visible by scrolling the window.
    let first = cursor_row
        .saturating_sub(height - 1)
        .min(rows.len().saturating_sub(height));

    let text_style = Style::default().fg(theme.input_fg);
    let selection_style = Style::default()
        .fg(theme.selection_fg)
        .bg(theme.selection_bg);
    let selection = input.selection_range();

    let mut lines: Vec<Line> = Vec::with_capacity(rows.len());
    for (index, &(start, end)) in rows.iter().enumerate().skip(first).take(height) {
        // The prompt occupies two cells on the first row and is blanked on the
        // continuation rows, so every row's text starts at the same column.
        let prompt = if index == 0 { "❯ " } else { "  " };
        let text = &input.text[start..end];
        let mut spans: Vec<Span> = vec![Span::styled(prompt, Style::default().fg(theme.accent))];
        match selection {
            Some((sel_start, sel_end)) if sel_start < end && sel_end > start => {
                let local_start = sel_start.max(start) - start;
                let local_end = sel_end.min(end) - start;
                if local_start > 0 {
                    spans.push(Span::styled(text[..local_start].to_string(), text_style));
                }
                spans.push(Span::styled(
                    text[local_start..local_end].to_string(),
                    selection_style,
                ));
                if local_end < text.len() {
                    spans.push(Span::styled(text[local_end..].to_string(), text_style));
                }
            }
            _ => spans.push(Span::styled(text.to_string(), text_style)),
        }
        lines.push(Line::from(spans));
    }

    // Trailing annotations go after the last visible row's text so they never
    // shift the text the cursor column was measured against.
    if let Some(last) = lines.last_mut() {
        if let Some(ref sug) = input.suggestion {
            last.spans.push(Span::styled(
                format!("  {sug}"),
                Style::default().fg(theme.dim),
            ));
        }
        // Vim's mode line. `visual_anchor` is set the instant `v`/`V` is
        // pressed, so the badge appears before any motion, matching Vim.
        if input.visual_anchor.is_some() {
            let label = if input.visual_linewise {
                "-- VISUAL LINE --"
            } else {
                "-- VISUAL --"
            };
            last.spans.push(Span::styled(
                format!("  {label}"),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }

    let paragraph = Paragraph::new(lines);
    frame.render_widget(paragraph, area);
    frame.set_cursor_position((
        area.x + 2 + u16::try_from(cursor_col).unwrap_or(u16::MAX),
        area.y + u16::try_from(cursor_row.saturating_sub(first)).unwrap_or(u16::MAX),
    ));
}

/// Paint an open Ctrl+R search into the input pane.
///
/// The matched entries are listed newest first with the highlighted one
/// inverted, and the last row is the one the cursor sits on, so the search
/// reads top-down like the palette above it.
fn render_history_search(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    search: &crate::history_search::HistorySearch,
    theme: &Theme,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            "reverse-search: ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            search.query().to_string(),
            Style::default().fg(theme.input_fg),
        ),
    ]));

    if search.matches().is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no matching history)",
            Style::default().fg(theme.dim),
        )));
    } else {
        // Show the highlighted entry and the ones after it, the way Ctrl+R
        // reports the newest match and its neighbours as the query narrows.
        let visible = area.height.saturating_sub(1) as usize;
        for (index, entry) in search
            .matches()
            .iter()
            .enumerate()
            .skip(search.selected())
            .take(visible.max(1))
        {
            let style = if index == search.selected() {
                Style::default()
                    .fg(theme.selection_fg)
                    .bg(theme.selection_bg)
            } else {
                Style::default().fg(theme.dim)
            };
            // A multi-line history entry has to stay on one row here.
            let single_line: String = entry.replace('\n', " ");
            lines.push(Line::from(Span::styled(format!("  {single_line}"), style)));
        }
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Render the inline command palette just above the statusline / input line.
pub(super) fn render_inline_palette(
    frame: &mut Frame,
    area: ratatui::layout::Rect,
    state: &UiState,
) {
    use crate::overlay::Overlay;
    // Both palettes are the same list with a different heading; a mention
    // inserts text and a command runs it, which is the caller's business.
    let (heading, query, entries, selected) = match state.overlays.top() {
        Some(Overlay::CommandPalette {
            query,
            commands,
            selected,
        }) => ("Commands ", query, commands, *selected),
        Some(Overlay::FileMention {
            query,
            files,
            selected,
        }) => ("Files ", query, files, *selected),
        _ => return,
    };

    let mut lines: Vec<Line> = Vec::new();

    // Header
    lines.push(Line::from(vec![
        Span::styled(
            heading,
            Style::default()
                .fg(state.theme.foreground)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("[{query}]"), Style::default().fg(state.theme.dim)),
    ]));

    let available_rows = area.height.saturating_sub(1) as usize;
    let visible_count = entries.len().min(available_rows);
    if visible_count == 0 {
        lines.push(Line::from(Span::styled(
            "  no matches",
            Style::default().fg(state.theme.dim),
        )));
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }
    let start = selected
        .saturating_sub(visible_count - 1)
        .min(entries.len().saturating_sub(visible_count));

    for (i, command) in entries.iter().enumerate().skip(start).take(visible_count) {
        let style = if i == selected {
            Style::default()
                .fg(state.theme.selection_fg)
                .bg(state.theme.selection_bg)
        } else {
            Style::default().fg(state.theme.foreground)
        };
        lines.push(Line::from(Span::styled(command.clone(), style)));
    }

    let paragraph = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::NONE)
            .style(Style::default().fg(state.theme.foreground)),
    );
    frame.render_widget(paragraph, area);
}

pub(super) fn render_overlay(frame: &mut Frame, area: ratatui::layout::Rect, state: &UiState) {
    use crate::overlay::Overlay;
    let Some(overlay) = state.overlays.top() else {
        return;
    };

    let content = match overlay {
        Overlay::PermissionDialog {
            tool,
            args,
            risk_summary,
            always_option,
        } => {
            format!(
                "Permission Request\nTool: {tool}\nArgs: {args}\nRisk: {risk_summary}\nState: waiting for input\n[a] Allow once  [d] Deny{}{}",
                if *always_option {
                    "  [A] Always allow"
                } else {
                    ""
                },
                if *always_option {
                    ""
                } else {
                    "\n[a] Allow once"
                }
            )
        }
        Overlay::Notification { message, level } => {
            format!("Notification: {message} ({level:?})")
        }
        Overlay::CommandPalette { .. } | Overlay::FileMention { .. } => {
            // Both inline lists are handled separately; skip here.
            return;
        }
        Overlay::Detail { body, .. } => body.clone(),
        Overlay::Confirm { message } => {
            format!("{message}\n[y/n]")
        }
        Overlay::ModelPicker(picker) => picker.render(),
        Overlay::EffortSlider(slider) => slider.render(),
        Overlay::TextInput(field) => field.render(),
        Overlay::List(picker) | Overlay::Settings(picker) => picker.render(14),
    };

    let title = match overlay {
        Overlay::PermissionDialog { .. } => "Permission Details",
        Overlay::Notification { .. } => "Notification",
        Overlay::Detail { title, .. } => title.as_str(),
        Overlay::CommandPalette { .. } => "Commands",
        Overlay::FileMention { .. } => "Files",
        Overlay::Confirm { .. } => "Confirm",
        Overlay::ModelPicker { .. } => "Model",
        Overlay::EffortSlider { .. } => "Effort",
        Overlay::TextInput { .. } => "Rename",
        Overlay::List(picker) | Overlay::Settings(picker) => picker.title.as_str(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .style(Style::default().fg(state.theme.overlay_border));
    // A detail body is the one overlay that can be longer than its box: the
    // help page is several screens' worth of rows in a box that has to fit on
    // one. `scroll` counts *drawn* rows after wrapping, which is what a reader
    // means by a page.
    let detail_scroll = match overlay {
        Overlay::Detail { scroll, .. } => Some(*scroll),
        _ => None,
    };
    let mut paragraph = Paragraph::new(content.clone())
        .style(Style::default().fg(state.theme.foreground))
        .block(block);

    // Center the overlay. A detail body (a provider error, for example) is
    // long: give it the full width and wrap it. Dialog bodies must not wrap —
    // a long Write argument would push the `[a] Allow once` choices out of the
    // box — so they keep their fixed layout and are clipped instead.
    // The picker's body is a list, so it wraps like a detail body rather than
    // clipping like a fixed-layout dialog.
    let is_detail = matches!(
        overlay,
        Overlay::Detail { .. }
            | Overlay::ModelPicker(_)
            | Overlay::EffortSlider(_)
            | Overlay::TextInput(_)
            | Overlay::List(_)
            | Overlay::Settings(_)
    );
    if is_detail {
        paragraph = paragraph.wrap(Wrap { trim: false });
    }
    let w = if is_detail {
        area.width.saturating_sub(4).min(100)
    } else {
        50.min(area.width.saturating_sub(4))
    };
    // Body rows after wrapping, which is also the unit `scroll` counts in.
    let inner_w = usize::from(w.saturating_sub(2)).max(1);
    let body_rows = if is_detail {
        u16::try_from(wrapped_rows_with_blanks(&content, inner_w)).unwrap_or(u16::MAX)
    } else {
        0
    };
    // A detail body gets the box it needs, up to the screen. The old fixed
    // twenty rows was right when every detail was a provider error; the help
    // page is longer than that, and a page that ends mid-sentence is not a
    // page. The body also scrolls from the keyboard, so the box never has to
    // be larger than the screen, and a body larger than the screen is
    // reachable a screenful at a time.
    let max_h = area.height.saturating_sub(4);
    let h = if is_detail {
        body_rows.saturating_add(2).max(8).min(max_h)
    } else {
        10.min(max_h)
    };
    // Now that the box height is known, clamp the scroll: `h - 2` is how many
    // rows it shows, so the last of those bounds where the top may sit. A
    // page-down at the bottom of a body keeps its last line on screen instead
    // of scrolling into the paragraph's blank tail, which read as an overlay
    // that had lost its contents.
    if let Some(rows) = detail_scroll {
        let hold = h.saturating_sub(2);
        paragraph = paragraph.scroll((rows.min(body_rows.saturating_sub(hold)), 0));
    }
    let x = (area.width - w) / 2;
    let y = (area.height - h) / 2;
    let overlay_area = ratatui::layout::Rect {
        x: area.x + x,
        y: area.y + y,
        width: w,
        height: h,
    };
    frame.render_widget(paragraph, overlay_area);
}
