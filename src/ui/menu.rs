use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    completion::CompletionItem,
    selection_state::MAX_SELECTION_VISIBLE,
    theme::{MenuTheme, SelectionTheme},
};

const INDENT: &str = "  ";
const SEP: &str = "  —  ";

// ── Char-level wrapping ───────────────────────────────────────────────────────

/// Splits a stream of styled characters into rows of at most `width` display
/// columns. Prefers breaking at word boundaries (spaces); falls back to
/// hard-breaking runs longer than the width so no character is ever clipped.
fn wrap_chars<S: Clone>(
    chars: impl Iterator<Item = (char, S)>,
    width: usize,
) -> Vec<Vec<(char, S)>> {
    if width == 0 {
        return vec![chars.collect()];
    }
    let mut rows: Vec<Vec<(char, S)>> = Vec::new();
    let mut row: Vec<(char, S)> = Vec::new();
    let mut row_w = 0usize;
    let mut last_space: Option<usize> = None;

    for (ch, style) in chars {
        let w = ch.width().unwrap_or(0);
        if !row.is_empty() && row_w + w > width {
            if let Some(sp) = last_space {
                // Word wrap: emit up to the last space, keep the rest.
                let tail: Vec<(char, S)> = row[sp + 1..].to_vec();
                row.truncate(sp);
                rows.push(std::mem::take(&mut row));
                row = tail;
                row_w = row.iter().map(|(c, _)| c.width().unwrap_or(0)).sum();
                last_space = row.iter().rposition(|(c, _)| *c == ' ');
                if !row.is_empty() && row_w + w > width {
                    // The carried-over word alone is too long; hard-break it.
                    rows.push(std::mem::take(&mut row));
                    row_w = 0;
                    last_space = None;
                }
            } else {
                rows.push(std::mem::take(&mut row));
                row_w = 0;
            }
        }
        if ch == ' ' {
            last_space = Some(row.len());
        }
        row.push((ch, style));
        row_w += w;
    }
    rows.push(row);
    rows
}

/// Expands styled spans into styled characters for wrapping.
fn spans_to_chars(spans: &[Span<'static>]) -> Vec<(char, Style)> {
    spans
        .iter()
        .flat_map(|span| {
            let style = span.style;
            span.content.chars().map(move |ch| (ch, style))
        })
        .collect()
}

/// Coalesces styled characters back into spans, merging adjacent runs with
/// the same style.
fn chars_to_spans(chars: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cur = String::new();
    let mut cur_style: Option<Style> = None;
    for (ch, style) in chars {
        if cur_style != Some(*style) {
            if let Some(s) = cur_style {
                spans.push(Span::styled(std::mem::take(&mut cur), s));
            }
            cur_style = Some(*style);
        }
        cur.push(*ch);
    }
    if let Some(s) = cur_style {
        spans.push(Span::styled(cur, s));
    }
    spans
}

/// Renders one logical menu entry as physical lines wrapped to `width`.
///
/// `margin` (the cursor/indent prefix) is drawn on the first row and replaced
/// by spaces of the same width on continuation rows. Every row is padded to
/// exactly `width` columns with `bg`.
fn render_entry(
    margin: &str,
    margin_style: Style,
    content: &[Span<'static>],
    width: usize,
    bg: Color,
) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let margin_width = margin.width().min(width);
    let text_width = width.saturating_sub(margin_width).max(1);

    wrap_chars(spans_to_chars(content).into_iter(), text_width)
        .into_iter()
        .enumerate()
        .map(|(row_no, row)| {
            let row_width: usize = row.iter().map(|(c, _)| c.width().unwrap_or(0)).sum();
            let mut spans = Vec::new();
            if row_no == 0 {
                spans.push(Span::styled(margin.to_string(), margin_style));
            } else {
                spans.push(Span::styled(
                    " ".repeat(margin_width),
                    Style::default().bg(bg),
                ));
            }
            spans.extend(chars_to_spans(&row));
            let used = margin_width + row_width;
            if width > used {
                spans.push(Span::styled(
                    " ".repeat(width - used),
                    Style::default().bg(bg),
                ));
            }
            Line::from(spans)
        })
        .collect()
}

/// Number of physical rows `render_entry` produces for the same content.
fn entry_line_count(margin_width: usize, content: &[Span<'static>], width: usize) -> usize {
    if width == 0 {
        return 0;
    }
    let margin_width = margin_width.min(width);
    let text_width = width.saturating_sub(margin_width).max(1);
    wrap_chars(spans_to_chars(content).into_iter(), text_width).len()
}

// ── Completion popup ──────────────────────────────────────────────────────────

struct CompletionPalette {
    bg: Color,
    sel_bg: Color,
    cmd_fg: Color,
    desc_fg: Color,
    match_fg: Color,
}

impl CompletionPalette {
    fn from_theme(theme: &MenuTheme) -> Self {
        let ct = &theme.completion;
        Self {
            bg: ct.bg.unwrap_or(Color::Rgb(22, 22, 38)),
            sel_bg: ct.selected.bg.unwrap_or(Color::Rgb(55, 55, 100)),
            cmd_fg: ct.cmd.fg.unwrap_or(Color::Rgb(120, 200, 255)),
            desc_fg: ct.desc.fg.unwrap_or(Color::Rgb(140, 140, 160)),
            match_fg: ct.r#match.fg.unwrap_or(Color::Rgb(255, 220, 80)),
        }
    }

    fn bg(&self, selected: bool) -> Color {
        if selected { self.sel_bg } else { self.bg }
    }
}

fn completion_entry_spans(
    item: &CompletionItem,
    selected: bool,
    label_col: usize,
    palette: &CompletionPalette,
) -> (String, Style, Vec<Span<'static>>) {
    let bg = palette.bg(selected);
    let margin = INDENT.to_string();
    let margin_style = Style::default().bg(bg);

    if item.loading {
        let fg = if item.error { Color::Red } else { Color::Reset };
        let style = Style::default()
            .fg(fg)
            .bg(bg)
            .add_modifier(Modifier::ITALIC | Modifier::DIM);
        return (
            margin,
            margin_style,
            vec![Span::styled(item.label.clone(), style)],
        );
    }

    if item.hint {
        let style = Style::default()
            .fg(Color::DarkGray)
            .bg(bg)
            .add_modifier(Modifier::DIM);
        return (
            margin,
            margin_style,
            vec![Span::styled(item.label.clone(), style)],
        );
    }

    let cmd_style = Style::default().fg(palette.cmd_fg).bg(bg);
    let mut content: Vec<Span<'static>> = Vec::new();
    if let Some((mstart, mend)) = item.match_range {
        let mstart = mstart.min(item.label.len());
        let mend = mend.clamp(mstart, item.label.len());
        if mstart > 0 {
            content.push(Span::styled(item.label[..mstart].to_string(), cmd_style));
        }
        if mend > mstart {
            content.push(Span::styled(
                item.label[mstart..mend].to_string(),
                Style::default()
                    .fg(palette.match_fg)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if mend < item.label.len() {
            content.push(Span::styled(item.label[mend..].to_string(), cmd_style));
        }
    } else {
        content.push(Span::styled(item.label.clone(), cmd_style));
    }

    // Pad the label column so descriptions align across rows.
    let pad = label_col.saturating_sub(item.label.width());
    if pad > 0 {
        content.push(Span::styled(" ".repeat(pad), cmd_style));
    }

    if !item.detail.is_empty() {
        content.push(Span::styled(
            SEP.to_string(),
            Style::default().bg(bg).add_modifier(Modifier::DIM),
        ));
        content.push(Span::styled(
            item.detail.clone(),
            Style::default().fg(palette.desc_fg).bg(bg),
        ));
    }

    (margin, margin_style, content)
}

pub(super) fn build_completion_lines(
    theme: &MenuTheme,
    completions: &[CompletionItem],
    selected: usize,
    terminal_width: usize,
) -> Vec<Line<'static>> {
    let palette = CompletionPalette::from_theme(theme);
    let raw_label_col = completions
        .iter()
        .filter(|c| !c.loading && !c.hint)
        .map(|c| c.label.width())
        .max()
        .unwrap_or(0);
    // Cap the aligned label column so long labels cannot squeeze the
    // description off the line; wrapping handles the rest.
    let max_label_col = terminal_width
        .saturating_sub(INDENT.width() + SEP.width() + 8)
        .max(8);
    let label_col = raw_label_col.max(8).min(max_label_col);

    completions
        .iter()
        .enumerate()
        .flat_map(|(i, item)| {
            let is_sel = i == selected;
            let (margin, margin_style, content) =
                completion_entry_spans(item, is_sel, label_col, &palette);
            render_entry(
                &margin,
                margin_style,
                &content,
                terminal_width,
                palette.bg(is_sel),
            )
        })
        .collect()
}

// ── Selection menu ────────────────────────────────────────────────────────────

struct SelectionPalette {
    sel_bg: Color,
    item_bg: Color,
    item_fg: Color,
}

impl SelectionPalette {
    fn from_theme(theme: &SelectionTheme) -> Self {
        Self {
            sel_bg: theme.selected.bg.unwrap_or(Color::Rgb(30, 90, 30)),
            item_bg: theme.bg.unwrap_or(Color::Rgb(18, 35, 18)),
            item_fg: theme.item.fg.unwrap_or(Color::Rgb(140, 220, 140)),
        }
    }

    fn bg(&self, selected: bool) -> Color {
        if selected { self.sel_bg } else { self.item_bg }
    }
}

fn selection_entry_spans(
    item: &CompletionItem,
    selected: bool,
    label_col: usize,
    palette: &SelectionPalette,
) -> (String, Style, Vec<Span<'static>>) {
    let bg = palette.bg(selected);

    if item.loading {
        let fg = if item.error {
            Color::Red
        } else if item.complete_to.is_empty() && item.detail.is_empty() {
            Color::Yellow
        } else {
            Color::Reset
        };
        let modifier = if item.complete_to.is_empty() && item.detail.is_empty() {
            Modifier::BOLD
        } else {
            Modifier::ITALIC | Modifier::DIM
        };
        return (
            INDENT.to_string(),
            Style::default().bg(bg),
            vec![Span::styled(
                item.label.clone(),
                Style::default().fg(fg).bg(bg).add_modifier(modifier),
            )],
        );
    }

    let (margin, margin_fg) = if selected {
        (format!("{INDENT}▶ "), Color::White)
    } else {
        (format!("{INDENT}· "), Color::DarkGray)
    };
    let margin_style = Style::default().fg(margin_fg).bg(bg);

    let mut content = vec![Span::styled(
        item.label.clone(),
        Style::default().fg(palette.item_fg).bg(bg),
    )];
    if !item.detail.is_empty() {
        let pad = label_col.saturating_sub(item.label.width());
        if pad > 0 {
            content.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
        }
        content.push(Span::styled(
            SEP.to_string(),
            Style::default().fg(Color::DarkGray).bg(bg),
        ));
        content.push(Span::styled(
            item.detail.clone(),
            Style::default().fg(Color::Gray).bg(bg),
        ));
    }

    (margin, margin_style, content)
}

/// Aligned label column width for a selection window: the widest label among
/// non-loading rows that have a detail, capped so the detail still fits.
fn selection_label_col(items: &[CompletionItem], width: usize) -> usize {
    let raw = items
        .iter()
        .filter(|it| !it.loading && !it.detail.is_empty())
        .map(|it| it.label.width())
        .max()
        .unwrap_or(0);
    let max_label_col = width.saturating_sub(INDENT.width() + 2 + SEP.width() + 8);
    raw.min(max_label_col)
}

/// The visible slice of the selection menu after wrapping every item to the
/// terminal width and clipping to the row budget.
pub(super) struct SelectionView {
    pub(super) lines: Vec<Line<'static>>,
    /// Index of the first visible item.
    pub(super) first_item: usize,
    /// Index one past the last visible item.
    pub(super) last_item: usize,
    pub(super) total_items: usize,
}

impl SelectionView {
    pub(super) fn has_scrollbar(&self) -> bool {
        self.first_item > 0 || self.last_item < self.total_items
    }
}

/// Lays out the selection menu for one frame.
///
/// Each item may wrap onto several rows. The returned view contains the rows
/// to draw, guaranteed to fit within `max_lines` display rows, and the item
/// range they cover. The candidate window is `scroll..scroll+MAX_SELECTION_VISIBLE`
/// (matching the navigation scroll model); when its wrapped rows exceed the
/// budget, the window is trimmed around the selected item so the cursor can
/// never be scrolled out of view.
pub(super) fn build_selection_view(
    theme: &SelectionTheme,
    items: &[CompletionItem],
    selected: usize,
    scroll: usize,
    terminal_width: usize,
    max_lines: usize,
) -> SelectionView {
    let total = items.len();
    let empty = || SelectionView {
        lines: Vec::new(),
        first_item: 0,
        last_item: 0,
        total_items: total,
    };
    if total == 0 || terminal_width == 0 || max_lines == 0 {
        return empty();
    }

    let window_start = scroll.min(total - 1);
    let window_end = (window_start + MAX_SELECTION_VISIBLE).min(total);

    let palette = SelectionPalette::from_theme(theme);
    let label_col = selection_label_col(&items[window_start..window_end], terminal_width);

    let spans_for = |i: usize| selection_entry_spans(&items[i], i == selected, label_col, &palette);
    let count_for = |i: usize| {
        let (margin, _, content) = spans_for(i);
        entry_line_count(margin.width(), &content, terminal_width)
    };
    let counts: Vec<usize> = (window_start..window_end).map(count_for).collect();
    let total_window_lines: usize = counts.iter().sum();

    let (first, last) = if total_window_lines <= max_lines {
        (window_start, window_end)
    } else if selected >= window_start && selected < window_end {
        // Trim the candidate window so the selected item stays fully visible.
        let k = selected - window_start;
        if counts[k] >= max_lines {
            (selected, selected + 1)
        } else {
            let mut budget = max_lines - counts[k];
            let mut first = selected;
            while first > window_start && counts[first - window_start - 1] <= budget {
                first -= 1;
                budget -= counts[first - window_start];
            }
            let mut last = selected + 1;
            while last < window_end && counts[last - window_start] <= budget {
                budget -= counts[last - window_start];
                last += 1;
            }
            (first, last)
        }
    } else {
        // Selected is outside the candidate window: fill from the window start.
        let mut last = window_start;
        let mut used = 0usize;
        while last < window_end && used + counts[last - window_start] <= max_lines {
            used += counts[last - window_start];
            last += 1;
        }
        if last == window_start {
            last = window_start + 1;
        }
        (window_start, last)
    };

    let mut lines = Vec::new();
    for i in first..last {
        let (margin, margin_style, content) = spans_for(i);
        for line in render_entry(
            &margin,
            margin_style,
            &content,
            terminal_width,
            palette.bg(i == selected),
        ) {
            if lines.len() >= max_lines {
                break;
            }
            lines.push(line);
        }
    }

    SelectionView {
        lines,
        first_item: first,
        last_item: last,
        total_items: total,
    }
}

/// Renders the selection menu rows for the scroll window (all wrapped rows).
#[cfg(test)]
pub(super) fn build_selection_lines(
    theme: &SelectionTheme,
    items: &[CompletionItem],
    selected: usize,
    scroll: usize,
    terminal_width: usize,
) -> Vec<Line<'static>> {
    build_selection_view(theme, items, selected, scroll, terminal_width, usize::MAX).lines
}
