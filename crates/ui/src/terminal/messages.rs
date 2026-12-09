//! Rendering the transcript.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::message_list::{Message, MessageRole};
use crate::mod_elements::ButtonHit;
use crate::state::UiState;
use crate::themes::Theme;
use codape_core::ui_protocol::UiElement;

use crate::terminal::{
    ModUiBlockSpec, ModUiHitRegion, guess_language, hex_to_color, image_rows,
    message_display_height, message_prefix, render_mod_ui_with_focus_and_hits,
    scroll_slice_bounds, syntax_highlighter, trim_lines_to_viewport, wrap_text,
};
use crate::terminal::welcome::render_welcome_art;

/// Highlight a plain code body, preserving indentation and line breaks.
///
/// Unlike [`highlight_spans`], this does not collapse whitespace: a file body
/// shown under a Read call has to keep its layout.
fn highlighted_code_lines(
    text: &str,
    language: &str,
    prefix: &str,
    prefix_width: usize,
    prefix_style: Style,
    body_style: Style,
) -> Option<Vec<Line<'static>>> {
    let highlighted = syntax_highlighter().highlight(text, language).ok()?;
    let mut out = Vec::with_capacity(highlighted.len());
    for (index, tokens) in highlighted.into_iter().enumerate() {
        let mut spans: Vec<Span<'static>> = vec![if index == 0 {
            Span::styled(prefix.to_string(), prefix_style)
        } else {
            Span::styled(" ".repeat(prefix_width), body_style)
        }];
        let last_token = tokens.len().saturating_sub(1);
        for (token_index, token) in tokens.into_iter().enumerate() {
            let mut token_text = token.text;
            if token_index == last_token {
                while token_text.ends_with('\n') || token_text.ends_with('\r') {
                    token_text.pop();
                }
            }
            let mut style = body_style.fg(hex_to_color(&token.foreground));
            if token.is_bold {
                style = style.add_modifier(Modifier::BOLD);
            }
            if token.is_italic {
                style = style.add_modifier(Modifier::ITALIC);
            }
            spans.push(Span::styled(token_text, style));
        }
        out.push(Line::from(spans));
    }
    Some(out)
}

fn highlight_spans(text: &str, base_style: Style) -> Vec<Span<'_>> {
    let mut spans = Vec::new();
    let mut rest = text;

    while let Some(start) = rest.find("```") {
        // Text before the code block
        if start > 0 {
            spans.push(Span::styled(rest[..start].to_string(), base_style));
        }

        let after_open = &rest[start + 3..];
        // Extract language (first line after ```)
        let lang_end = after_open.find('\n').unwrap_or(after_open.len());
        let lang = after_open[..lang_end].trim();
        let after_lang = &after_open[lang_end..];

        // Find closing ```
        if let Some(close) = after_lang.find("```") {
            let code = &after_lang[..close];
            // Skip leading newline if present
            let code = code.strip_prefix('\n').unwrap_or(code);

            // Try syntax highlighting
            match syntax_highlighter().highlight(code, lang) {
                Ok(lines) => {
                    for (i, line_tokens) in lines.iter().enumerate() {
                        if i > 0 {
                            spans.push(Span::styled("\n".to_string(), base_style));
                        }
                        for token in line_tokens {
                            let mut style = base_style.fg(hex_to_color(&token.foreground));
                            if token.is_bold {
                                style = style.add_modifier(Modifier::BOLD);
                            }
                            if token.is_italic {
                                style = style.add_modifier(Modifier::ITALIC);
                            }
                            spans.push(Span::styled(token.text.clone(), style));
                        }
                    }
                }
                Err(_) => {
                    // Fallback: plain code block
                    spans.push(Span::styled(code.to_string(), base_style));
                }
            }

            rest = &after_lang[close + 3..];
        } else {
            // No closing fence — treat remainder as plain text
            spans.push(Span::styled(rest[start..].to_string(), base_style));
            rest = "";
            break;
        }
    }

    if !rest.is_empty() {
        spans.push(Span::styled(rest.to_string(), base_style));
    }

    spans
}

pub(super) fn render_messages(
    frame: &mut Frame,
    area: Rect,
    state: &mut UiState,
    mod_ui_blocks: &[ModUiBlockSpec],
    mod_ui_hit_regions: &mut Vec<ModUiHitRegion>,
) {
    let width = area.width as usize;
    let viewport_height = area.height as usize;
    let is_compact = area.height < 10;
    state.messages.viewport_height = viewport_height;
    // Remember the rectangle, not just its height: `ctrl+shift+c` copies the
    // conversation and nothing else, and this is the only place that knows
    // where the conversation was drawn.
    state.messages.area = area;

    // Clean up expired notifications
    state.notifications.cleanup();

    if state.messages.scroll_offset > 0 {
        let signature = message_render_signature(
            &state.messages.messages,
            &state.theme,
            mod_ui_blocks,
            state.image_protocol,
        );
        // A tracked block needs the render spans that the cache does not keep,
        // so only reuse the cache when there is no block to hit-test.
        let cache_valid = mod_ui_blocks.is_empty()
            && state.messages.render_cache.width == width
            && state.messages.render_cache.is_compact == is_compact
            && state.messages.render_cache.signature == signature;
        let block_spans = if cache_valid {
            Vec::new()
        } else {
            let (mut lines, spans) = render_all_message_lines(
                &state.messages.messages,
                width,
                is_compact,
                &state.theme,
                mod_ui_blocks,
                state.image_protocol,
            );
            if lines.is_empty() {
                lines.extend(render_welcome_art(
                    &state.theme,
                    width,
                    viewport_height,
                    &state.statusline.model,
                    &state.statusline.provider,
                    &state.statusline.cwd,
                ));
            }
            state.messages.render_cache.width = width;
            state.messages.render_cache.is_compact = is_compact;
            state.messages.render_cache.signature = signature;
            state.messages.render_cache.lines = lines;
            spans
        };
        state.messages.total_height = state.messages.render_cache.lines.len();
        let max_scroll = state
            .messages
            .render_cache
            .lines
            .len()
            .saturating_sub(viewport_height);
        state.messages.scroll_offset = state.messages.scroll_offset.min(max_scroll);
        let (start, end) = scroll_slice_bounds(
            state.messages.render_cache.lines.len(),
            viewport_height,
            state.messages.scroll_offset,
        );
        let lines = state.messages.render_cache.lines[start..end].to_vec();
        record_mod_ui_regions(area, &block_spans, start, end - start, mod_ui_hit_regions);
        let paragraph = Paragraph::new(lines).block(Block::default().borders(Borders::NONE));
        frame.render_widget(paragraph, area);
        return;
    }

    // Only the bottom/non-cached path needs per-message heights. The scrollback
    // path above slices cached rendered lines directly, keeping wheel/PageUp
    // redraws independent of transcript size.
    let mut heights: Vec<usize> = Vec::with_capacity(state.messages.messages.len());
    for (index, msg) in state.messages.messages.iter().enumerate() {
        if msg.folded {
            heights.push(1);
        } else {
            heights.push(message_render_height(
                msg,
                index,
                width,
                is_compact,
                mod_ui_blocks,
                state.image_protocol,
            ));
        }
    }

    let at_bottom = state.messages.is_at_bottom()
        && (state.messages.visible_count == 0
            || state.messages.start + state.messages.visible_count.max(1)
                >= state.messages.messages.len().saturating_sub(1));

    let (start, mut visible_count, mut accumulated) = if at_bottom {
        bottom_message_window(&heights, viewport_height)
    } else {
        visible_message_window(&heights, state.messages.start, viewport_height)
    };
    state.messages.start = start;

    // Fill remaining viewport space with older messages so history stays visible.
    while !at_bottom && state.messages.start > 0 {
        let h = heights[state.messages.start - 1];
        if accumulated + h > viewport_height {
            break;
        }
        accumulated += h;
        state.messages.start -= 1;
        visible_count += 1;
    }

    state.messages.set_visible_count(visible_count);
    let visible = state.messages.visible();
    let mut lines: Vec<Line> = Vec::new();
    let mut block_spans = Vec::new();

    for (offset, msg) in visible.iter().enumerate() {
        let index = state.messages.start + offset;
        if let Some(span) = append_message_lines(
            &mut lines,
            msg,
            index,
            width,
            is_compact,
            &state.theme,
            mod_ui_blocks,
            state.image_protocol,
        ) {
            block_spans.push(span);
        }
    }

    // If no messages, show the welcome page
    if lines.is_empty() {
        lines.extend(render_welcome_art(
            &state.theme,
            width,
            viewport_height,
            &state.statusline.model,
            &state.statusline.provider,
            &state.statusline.cwd,
        ));
    }

    state.messages.total_height = lines.len();
    let untrimmed_len = lines.len();
    lines = trim_lines_to_viewport(lines, viewport_height);
    let trimmed = untrimmed_len.saturating_sub(lines.len());
    record_mod_ui_regions(area, &block_spans, trimmed, lines.len(), mod_ui_hit_regions);

    let paragraph = Paragraph::new(lines).block(Block::default().borders(Borders::NONE));
    frame.render_widget(paragraph, area);
}

/// The height of one message in the transcript.
///
/// A live mod UI block is measured from the same tree rendering used to draw
/// it, so the layout window and the drawn rows cannot disagree.
pub(super) fn message_render_height(
    msg: &Message,
    index: usize,
    width: usize,
    is_compact: bool,
    mod_ui_blocks: &[ModUiBlockSpec],
    image_protocol: crate::transcript_image::ImageProtocol,
) -> usize {
    if !is_compact && let Some(spec) = matching_mod_ui_block(msg, index, mod_ui_blocks) {
        let prefix_width = unicode_width::UnicodeWidthStr::width(message_prefix(msg.role));
        let wrap_width = width.saturating_sub(prefix_width);
        if let Some((lines, _)) = mod_ui_block_lines(spec, wrap_width) {
            return lines.len();
        }
    }
    message_display_height(msg, width, is_compact, image_protocol)
}

fn matching_mod_ui_block<'a>(
    msg: &Message,
    index: usize,
    blocks: &'a [ModUiBlockSpec],
) -> Option<&'a ModUiBlockSpec> {
    if msg.role != MessageRole::System {
        return None;
    }
    blocks.iter().find(|block| {
        block.message_index == index && block.content.as_str() == msg.content.as_str()
    })
}

fn mod_ui_block_lines(
    spec: &ModUiBlockSpec,
    wrap_width: usize,
) -> Option<(Vec<Line<'static>>, Vec<ButtonHit>)> {
    let (lines, hits) = render_mod_ui_with_focus_and_hits(
        &spec.elements,
        wrap_width.max(1),
        spec.focused.as_deref(),
    );
    (!lines.is_empty()).then_some((lines, hits))
}

/// A mod UI block rendered into the transcript, with its place in the line list.
#[derive(Debug)]
pub(super) struct ModUiBlockSpan {
    message_index: usize,
    start: usize,
    end: usize,
    prefix_width: u16,
    hits: Vec<ButtonHit>,
}

/// Translate rendered block spans into absolute screen hit regions.
///
/// `visible_start` is the index of the first line actually painted and
/// `visible_len` how many lines follow it; a block can begin above the pane.
fn record_mod_ui_regions(
    area: Rect,
    spans: &[ModUiBlockSpan],
    visible_start: usize,
    visible_len: usize,
    regions: &mut Vec<ModUiHitRegion>,
) {
    let visible_end = visible_start.saturating_add(visible_len);
    for span in spans {
        let start = span.start.max(visible_start);
        let end = span.end.min(visible_end);
        if start >= end {
            continue;
        }
        regions.push(ModUiHitRegion {
            message_index: span.message_index,
            rect: Rect::new(
                area.x.saturating_add(span.prefix_width),
                area.y
                    .saturating_add(u16::try_from(start - visible_start).unwrap_or(u16::MAX)),
                area.width.saturating_sub(span.prefix_width),
                u16::try_from(end - start).unwrap_or(u16::MAX),
            ),
            scroll_offset: start - span.start,
            hits: span.hits.clone(),
        });
    }
}

pub(super) fn visible_message_window(
    heights: &[usize],
    start: usize,
    viewport_height: usize,
) -> (usize, usize, usize) {
    let start = start.min(heights.len());
    if heights.is_empty() {
        return (start, 0, 0);
    }

    let mut visible_count = 0;
    let mut accumulated = 0;
    for i in start..heights.len() {
        let h = heights[i];
        if accumulated + h > viewport_height {
            // A single long assistant response can be taller than the entire
            // viewport. Include the overflowing final message and let line
            // trimming show its tail instead of dropping it completely.
            if visible_count == 0 || i == heights.len() - 1 {
                accumulated += h;
                visible_count += 1;
            }
            break;
        }
        accumulated += h;
        visible_count += 1;
    }

    (start, visible_count.max(1), accumulated)
}

pub(super) fn bottom_message_window(
    heights: &[usize],
    viewport_height: usize,
) -> (usize, usize, usize) {
    if heights.is_empty() {
        return (0, 0, 0);
    }

    let mut start = heights.len();
    let mut visible_count = 0;
    let mut accumulated = 0;
    for i in (0..heights.len()).rev() {
        let h = heights[i];
        if accumulated + h > viewport_height {
            start = i;
            accumulated += h;
            visible_count += 1;
            break;
        }
        start = i;
        accumulated += h;
        visible_count += 1;
    }

    (start, visible_count.max(1), accumulated)
}

pub(super) fn render_all_message_lines(
    messages: &[Message],
    width: usize,
    is_compact: bool,
    theme: &Theme,
    mod_ui_blocks: &[ModUiBlockSpec],
    image_protocol: crate::transcript_image::ImageProtocol,
) -> (Vec<Line<'static>>, Vec<ModUiBlockSpan>) {
    let mut lines = Vec::new();
    let mut block_spans = Vec::new();
    for (index, msg) in messages.iter().enumerate() {
        if let Some(span) = append_message_lines(
            &mut lines,
            msg,
            index,
            width,
            is_compact,
            theme,
            mod_ui_blocks,
            image_protocol,
        ) {
            block_spans.push(span);
        }
    }
    (lines, block_spans)
}

pub(super) fn message_render_signature(
    messages: &[Message],
    theme: &Theme,
    mod_ui_blocks: &[ModUiBlockSpec],
    image_protocol: crate::transcript_image::ImageProtocol,
) -> u64 {
    let mut signature = (messages.len() as u64)
        ^ theme.render_signature()
        ^ (u64::from(image_protocol.can_draw()) << 63);
    for (idx, msg) in messages.iter().enumerate() {
        signature = signature
            .wrapping_mul(16_777_619)
            .wrapping_add(idx as u64)
            .wrapping_add(u64::from(msg.role as u8))
            .wrapping_add((msg.content.len() as u64) << 8)
            .wrapping_add(u64::from(msg.streaming) << 48)
            .wrapping_add(u64::from(msg.folded) << 49);
        if let Some(tool) = &msg.tool_name {
            signature = signature
                .wrapping_mul(16_777_619)
                .wrapping_add(tool.len() as u64);
        }
    }
    // Focus and the tree itself are inputs to the block render, so a cache
    // built under different ones must not be reused.
    for block in mod_ui_blocks {
        signature = signature
            .wrapping_mul(16_777_619)
            .wrapping_add(block.message_index as u64);
        mix_text(&mut signature, &block.content);
        if let Some(focused) = &block.focused {
            mix_text(&mut signature, focused);
        }
        signature = mix_elements(signature, &block.elements);
    }
    signature
}

fn mix_text(signature: &mut u64, text: &str) {
    for byte in text.bytes() {
        *signature = signature
            .wrapping_mul(16_777_619)
            .wrapping_add(u64::from(byte));
    }
}

fn mix_elements(mut signature: u64, elements: &[UiElement]) -> u64 {
    for element in elements {
        signature = signature.wrapping_mul(16_777_619);
        match element {
            UiElement::Text { text, .. } => mix_text(&mut signature, text),
            UiElement::Button { label, id } => {
                mix_text(&mut signature, label);
                mix_text(&mut signature, id);
            }
            UiElement::Box { title, children } => {
                if let Some(title) = title {
                    mix_text(&mut signature, title);
                }
                signature = mix_elements(signature, children);
            }
        }
    }
    signature
}

fn append_message_lines(
    lines: &mut Vec<Line<'static>>,
    msg: &Message,
    index: usize,
    width: usize,
    is_compact: bool,
    theme: &Theme,
    mod_ui_blocks: &[ModUiBlockSpec],
    image_protocol: crate::transcript_image::ImageProtocol,
) -> Option<ModUiBlockSpan> {
    if !is_compact
        && !lines.is_empty()
        && matches!(
            msg.role,
            MessageRole::User | MessageRole::Assistant | MessageRole::Thinking
        )
    {
        lines.push(Line::from(""));
    }

    // Handle folded messages
    if msg.folded {
        let style = Style::default().fg(theme.dim);
        // A folded reasoning row shows its first line anyway: the point of
        // surfacing thinking is to let someone see *what* the model is
        // considering without expanding a page of it. Other roles keep the
        // plain indicator — a folded tool result is noise, not a preview.
        if msg.role == MessageRole::Thinking {
            let first = msg.content.lines().next().unwrap_or("");
            let preview_width = width.saturating_sub(24);
            let preview: String = first.chars().take(preview_width).collect();
            let more =
                message_display_height(msg, width, is_compact, image_protocol).saturating_sub(1);
            lines.push(Line::from(vec![
                Span::styled(message_prefix(msg.role), style),
                Span::styled(preview, style.add_modifier(Modifier::ITALIC)),
                Span::styled(format!(" [+{more} lines]"), style),
            ]));
            return None;
        }
        let fold_indicator = format!(
            "▸ {} [+{} lines folded]",
            match msg.role {
                MessageRole::User => "User",
                MessageRole::Assistant => "Assistant",
                MessageRole::Thinking => "Thinking",
                MessageRole::ToolResult => "Tool Result",
                MessageRole::ToolCall => "Tool Call",
                MessageRole::System => "System",
            },
            message_display_height(msg, width, is_compact, image_protocol).saturating_sub(1)
        );
        lines.push(Line::from(Span::styled(fold_indicator, style)));
        return None;
    }

    let prefix = message_prefix(msg.role);
    let style = match msg.role {
        MessageRole::User => Style::default().fg(theme.user).add_modifier(Modifier::BOLD),
        MessageRole::Assistant => Style::default()
            .fg(theme.assistant)
            .add_modifier(Modifier::BOLD),
        // Reasoning is deliberately quiet: it sits above the answer and must
        // not compete with it for attention.
        MessageRole::Thinking => Style::default()
            .fg(theme.dim)
            .add_modifier(Modifier::ITALIC),
        MessageRole::ToolResult | MessageRole::ToolCall => Style::default().fg(theme.tool),
        MessageRole::System => Style::default().fg(theme.dim),
    };
    let body_style = Style::default().fg(theme.foreground);

    let prefix_width = unicode_width::UnicodeWidthStr::width(prefix);
    let wrap_width = width.saturating_sub(prefix_width);

    // A picture is drawn in place of its caption when the terminal can show
    // one. It goes through `msg.image`, whose half-block spans are ordinary
    // cells, so the line cache, the viewport slice and the selection snapshot
    // all treat it as text. A terminal that cannot draw it, or an image that
    // failed to decode, falls through to the caption in `content`.
    if !is_compact
        && image_protocol.can_draw()
        && let Some(image) = msg.image.as_ref()
    {
        if let Some(image_lines) = image.lines(wrap_width, theme) {
            // The picture starts on its own row under the role prefix, so a
            // screenshot is not indented by three columns it does not need.
            lines.push(Line::from(Span::styled(prefix, style)));
            for line in image_lines {
                lines.push(line);
            }
            return None;
        }
        // The header reserved rows, but the pixels would not decode — a
        // truncated body reads its size fine. The layout has already committed
        // to that height, so the caption sits on the first of those rows and
        // the rest stay blank; falling through to the one-line text path would
        // pull everything below the picture up by the difference.
        if let Some(reserved) = image_rows(msg, wrap_width, is_compact, image_protocol) {
            lines.push(Line::from(vec![
                Span::styled(prefix, style),
                Span::styled(msg.content.to_string(), style),
            ]));
            for _ in 1..reserved {
                lines.push(Line::default());
            }
            return None;
        }
    }

    // In compact mode, truncate long messages to single line
    if is_compact && message_display_height(msg, width, is_compact, image_protocol) > 3 {
        let truncated = msg
            .content
            .chars()
            .take(width.saturating_sub(prefix_width))
            .collect::<String>();
        lines.push(Line::from(vec![
            Span::styled(prefix, style),
            Span::styled(truncated, style.add_modifier(Modifier::DIM)),
        ]));
        return None;
    }

    // A live mod UI block is re-rendered from its tree at the pane's actual
    // width. That keeps the drawn button columns identical to the hit columns
    // even when the stored text was rendered at a different width.
    if !is_compact
        && let Some(spec) = matching_mod_ui_block(msg, index, mod_ui_blocks)
        && let Some((block_lines, hits)) = mod_ui_block_lines(spec, wrap_width)
    {
        let start = lines.len();
        for (row, line) in block_lines.into_iter().enumerate() {
            let gutter = if row == 0 {
                prefix.to_string()
            } else {
                " ".repeat(prefix_width)
            };
            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            spans.push(Span::styled(gutter, style));
            spans.extend(line.spans);
            lines.push(Line::from(spans));
        }
        return Some(ModUiBlockSpan {
            message_index: index,
            start,
            end: lines.len(),
            prefix_width: u16::try_from(prefix_width).unwrap_or(u16::MAX),
            hits,
        });
    }

    // A Read result is a file body with no fence. Highlight it from a
    // conservative guess at the language, keeping its indentation.
    if msg.role == MessageRole::ToolResult
        && !is_compact
        && msg.tool_name.as_deref() == Some("Read")
        && let Some(language) = guess_language(&msg.content)
        && let Some(code_lines) = highlighted_code_lines(
            &msg.content,
            language,
            prefix,
            prefix_width,
            style,
            body_style,
        )
    {
        lines.extend(code_lines);
        return None;
    }

    // Use syntax highlighting for assistant messages that contain code blocks.
    let use_highlight = msg.role == MessageRole::Assistant && msg.content.contains("```");

    if use_highlight && !msg.streaming {
        let spans = highlight_spans(&msg.content, body_style);
        // Flatten spans into wrapped lines.
        let mut line_spans: Vec<Span> = Vec::new();
        let mut line_width = prefix_width;
        let mut is_first_line = true;

        for span in spans {
            let span_text = span.content.to_string();
            for word in span_text.split_whitespace() {
                let word_width = unicode_width::UnicodeWidthStr::width(word);
                let space = usize::from(!line_spans.is_empty());
                if line_width + space + word_width > width && !line_spans.is_empty() {
                    // Flush current line
                    let mut final_spans = if is_first_line {
                        vec![Span::styled(prefix, style)]
                    } else {
                        vec![Span::styled(" ".repeat(prefix_width), body_style)]
                    };
                    final_spans.extend(std::mem::take(&mut line_spans));
                    lines.push(Line::from(final_spans));
                    line_width = prefix_width;
                    is_first_line = false;
                }
                if !line_spans.is_empty() {
                    line_spans.push(Span::styled(" ", body_style));
                    line_width += 1;
                }
                line_spans.push(Span::styled(word.to_string(), span.style));
                line_width += word_width;
            }
            // Preserve newlines within the span text
            if span_text.ends_with('\n') {
                let mut final_spans = if is_first_line {
                    vec![Span::styled(prefix, style)]
                } else {
                    vec![Span::styled(" ".repeat(prefix_width), body_style)]
                };
                final_spans.extend(std::mem::take(&mut line_spans));
                lines.push(Line::from(final_spans));
                line_width = prefix_width;
                is_first_line = false;
            }
        }

        if !line_spans.is_empty() {
            let mut final_spans = if is_first_line {
                vec![Span::styled(prefix, style)]
            } else {
                vec![Span::styled(" ".repeat(prefix_width), body_style)]
            };
            final_spans.extend(line_spans);
            lines.push(Line::from(final_spans));
        }
    } else {
        let wrapped = wrap_text(&msg.content, wrap_width);
        for (i, text) in wrapped.into_iter().enumerate() {
            if i == 0 {
                lines.push(Line::from(vec![
                    Span::styled(prefix, style),
                    if msg.streaming {
                        Span::styled(text, body_style.add_modifier(Modifier::DIM))
                    } else {
                        Span::styled(text, body_style)
                    },
                ]));
            } else {
                let indent = " ".repeat(prefix_width);
                lines.push(Line::from(vec![
                    Span::styled(indent, style),
                    if msg.streaming {
                        Span::styled(text, body_style.add_modifier(Modifier::DIM))
                    } else {
                        Span::styled(text, body_style)
                    },
                ]));
            }
        }
    }

    // The call row names the tool; the result row keeps the name only so the
    // renderer can choose a highlighter, and does not print a second label.
    if let (Some(tool), MessageRole::ToolCall) = (&msg.tool_name, msg.role) {
        lines.push(Line::from(Span::styled(
            format!("  [{tool}]"),
            Style::default().fg(theme.dim),
        )));
    }
    None
}
