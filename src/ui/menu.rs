use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    completion::CompletionItem,
    theme::{MenuTheme, SelectionTheme},
};

const SEP: &str = "  —  ";

/// Splits `text` into rows of at most `width` display columns each. Prefers
/// breaking at word boundaries (spaces); falls back to hard-breaking runs
/// longer than the width so no character is ever clipped by the terminal.
///
/// Returns the display rows plus the byte offset in `text` where each row
/// starts, so callers like match highlighting can map byte ranges across
/// rows without guessing.
fn wrap_text(text: &str, width: usize, reserved: usize) -> (Vec<String>, Vec<usize>) {
    if width == 0 {
        return (vec![text.to_string()], Vec::new());
    }
    // Leave `reserved` columns free on each row so trailing content (e.g.
    // the detail separator) never overflows the width.
    let row_limit = width.saturating_sub(reserved).max(1);
    let mut rows: Vec<String> = Vec::new();
    let mut row_starts: Vec<usize> = vec![0];
    let mut row = String::new();
    let mut row_w = 0usize;
    let mut last_space: Option<usize> = None; // byte offset in `row`
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if row_w + w > row_limit {
            // Byte offset in `text` where the current row starts.
            let row_start = text.len() - row.len();
            if let Some(break_at) = last_space {
                // Word wrap: emit the row up to the last space, keep the rest.
                let head_len = break_at;
                let tail = row[break_at + 1..].to_string();
                rows.push(row[..head_len].to_string());
                row_starts.push(row_start + head_len);
                row = tail;
                row_w = row.width();
                if row_w + w > row_limit {
                    // The remaining word alone exceeds the width; hard-break.
                    rows.push(std::mem::take(&mut row));
                    row_starts.push(row_start + head_len + 1);
                    row_w = 0;
                }
            } else {
                rows.push(std::mem::take(&mut row));
                row_starts.push(row_start);
                row_w = 0;
            }
        }
        if ch == ' ' {
            last_space = Some(row.len());
        }
        row.push(ch);
        row_w += w;
    }
    rows.push(row);
    (rows, row_starts)
}

/// Maps a match range (byte offsets into the unwrapped text) onto per-row
/// byte ranges within each wrapped row, using the row start offsets.
fn split_match_ranges(
    row_starts: &[usize],
    text_len: usize,
    mstart: usize,
    mend: usize,
) -> Vec<Option<(usize, usize)>> {
    let mstart = mstart.min(text_len);
    let mend = mend.clamp(mstart, text_len);
    let mut out = vec![None; row_starts.len()];
    for (i, &start) in row_starts.iter().enumerate() {
        let end = if i + 1 < row_starts.len() {
            row_starts[i + 1]
        } else {
            text_len
        };
        if mstart < end && mend > start {
            let lo = mstart - start;
            let hi = (mend - start).max(lo);
            out[i] = Some((lo, hi));
        }
    }
    out
}

/// A single logical menu entry (label plus optional detail) rendered as
/// physical display lines wrapped to `width`.
struct Entry<'a> {
    label: &'a str,
    /// Styled match highlight (byte offsets into `label`).
    match_range: Option<(usize, usize)>,
    label_style: Style,
    /// Style for the matched portion of the label (completion popup only).
    match_style: Option<Style>,
    detail: Option<&'a str>,
    /// Cursor prefix ("▶ " or "  ") on the first row; continuation rows are
    /// indented by the same width.
    prefix: &'a str,
    bg: Color,
}

impl<'a> Entry<'a> {
    fn render(self, width: usize) -> Vec<Line<'static>> {
        if width == 0 {
            return Vec::new();
        }
        let prefix_width = self.prefix.width();
        let text_width = width.saturating_sub(prefix_width);
        let has_detail = self.detail.is_some_and(|d| !d.is_empty());

        // Wrap label and detail independently so each keeps its own style;
        // the separator is glued to the first row.
        let detail_reserve = if has_detail { SEP.width() } else { 0 };
        let (label_rows, row_starts) = wrap_text(self.label, text_width, detail_reserve);
        let detail_rows: Vec<String> = match self.detail {
            Some(d) if !d.is_empty() => wrap_text(&format!("{SEP}{d}"), text_width, 0).0,
            _ => Vec::new(),
        };

        let match_rows = self
            .match_range
            .map(|(mstart, mend)| split_match_ranges(&row_starts, self.label.len(), mstart, mend))
            .unwrap_or_default();

        label_rows
            .into_iter()
            .enumerate()
            .flat_map(|(row_no, label_row)| {
                let mut spans = Vec::new();
                if row_no == 0 {
                    spans.push(Span::styled(
                        self.prefix.to_string(),
                        Style::default().fg(Color::White).bg(self.bg),
                    ));
                } else {
                    spans.push(Span::styled(
                        " ".repeat(prefix_width),
                        Style::default().bg(self.bg),
                    ));
                }

                let row_match = match_rows.get(row_no).copied().flatten();
                if let Some((ms, me)) = row_match.filter(|(ms, me)| ms < me) {
                    let ms = ms.min(label_row.len());
                    let me = me.clamp(ms, label_row.len());
                    let ms_style = self
                        .match_style
                        .unwrap_or_else(|| self.label_style.add_modifier(Modifier::BOLD));
                    spans.push(Span::styled(label_row[..ms].to_string(), self.label_style));
                    spans.push(Span::styled(label_row[ms..me].to_string(), ms_style));
                    spans.push(Span::styled(label_row[me..].to_string(), self.label_style));
                } else {
                    spans.push(Span::styled(label_row, self.label_style));
                }

                if row_no == 0 && !detail_rows.is_empty() {
                    spans.push(Span::styled(
                        detail_rows[0].clone(),
                        Style::default()
                            .fg(Color::Gray)
                            .bg(self.bg)
                            .add_modifier(Modifier::DIM),
                    ));
                }

                let used = spans.iter().map(|s| s.content.width()).sum::<usize>();
                spans.push(Span::styled(
                    " ".repeat(width.saturating_sub(used)),
                    Style::default().bg(self.bg),
                ));
                vec![Line::from(spans)]
            })
            .collect()
    }
}

fn item_entry<'a>(item: &'a CompletionItem, show_cursor: bool) -> Entry<'a> {
    Entry {
        label: &item.label,
        match_range: item.match_range,
        label_style: Style::default().fg(Color::Reset),
        match_style: None,
        detail: if item.detail.is_empty() {
            None
        } else {
            Some(item.detail.as_str())
        },
        prefix: if show_cursor { "▶ " } else { "  " },
        bg: Color::Reset,
    }
}

pub(super) fn build_completion_lines(
    theme: &MenuTheme,
    completions: &[CompletionItem],
    selected: usize,
    terminal_width: usize,
) -> Vec<Line<'static>> {
    let ct = &theme.completion;
    let completion_bg = ct.bg.unwrap_or(Color::Rgb(22, 22, 38));
    let sel_bg = ct.selected.bg.unwrap_or(Color::Rgb(55, 55, 100));
    let cmd_fg = ct.cmd.fg.unwrap_or(Color::Rgb(120, 200, 255));
    let match_style = Style::default().fg(ct.r#match.fg.unwrap_or(Color::Rgb(255, 220, 80)));

    completions
        .iter()
        .enumerate()
        .flat_map(|(i, item)| {
            let bg = if i == selected { sel_bg } else { completion_bg };

            let mut entry = item_entry(item, false);
            entry.label_style = if item.loading {
                let fg = if item.error { Color::Red } else { Color::Reset };
                Style::default()
                    .fg(fg)
                    .bg(bg)
                    .add_modifier(Modifier::ITALIC | Modifier::DIM)
            } else if item.hint {
                Style::default()
                    .fg(Color::DarkGray)
                    .bg(bg)
                    .add_modifier(Modifier::DIM)
            } else {
                Style::default().fg(cmd_fg).bg(bg)
            };
            // Loading and hint rows render only the label; their detail and
            // match highlight are dropped.
            if item.loading || item.hint {
                entry.match_range = None;
                entry.detail = None;
            } else if let Some((mstart, mend)) = item.match_range {
                let mstart = mstart.min(item.label.len());
                let mend = mend.clamp(mstart, item.label.len());
                entry.match_range = Some((mstart, mend));
                entry.match_style = Some(match_style);
            }
            entry.render(terminal_width)
        })
        .collect()
}

pub(super) fn build_selection_lines(
    theme: &SelectionTheme,
    items: &[CompletionItem],
    selected: usize,
    scroll: usize,
    terminal_width: usize,
) -> Vec<Line<'static>> {
    let sel_bg = theme.selected.bg.unwrap_or(Color::Rgb(30, 90, 30));
    let item_bg = theme.bg.unwrap_or(Color::Rgb(18, 35, 18));
    let item_fg = theme.item.fg.unwrap_or(Color::Rgb(140, 220, 140));

    items
        .iter()
        .enumerate()
        .skip(scroll)
        .take(crate::selection_state::MAX_SELECTION_VISIBLE)
        .flat_map(|(i, item)| {
            let bg = if i == selected { sel_bg } else { item_bg };
            let mut entry = item_entry(item, i == selected);
            entry.label_style = Style::default().fg(item_fg).bg(bg);
            if item.loading {
                // Loading rows render only the label, not the detail column.
                entry.detail = None;
            }
            entry.render(terminal_width)
        })
        .collect()
}
