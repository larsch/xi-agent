mod info;
mod input;
mod layout;
pub(crate) mod log;
mod login;
mod menu;
mod pending;
mod status;

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
use crate::selection_state::MAX_SELECTION_VISIBLE;
use crate::{
    agent_turn_state::VisualUpdate,
    app::{App, InputMode},
    config::DisplayConfig,
    context_window::context_window_for_model,
    log_view_state::PaddingState,
    mouse_select::LineSource,
    selection_state::SelectionKind,
};

use self::{
    info::build_info_line,
    input::wrap_str,
    input::{render_input_panel, split_scrollbar_column, style_textarea},
    layout::{PanelInputs, compute_panel_heights, input_visual_line_count, selection_max_lines},
    log::{ToolBodyConfig, build_log_layout_with_expansion},
    login::build_login_content_lines,
    menu::{build_completion_lines, build_selection_view},
};

#[cfg(test)]
use self::menu::build_selection_lines;

fn halfblock_line(width: usize, ch: char, color: Color) -> Line<'static> {
    Line::from(Span::styled(
        ch.to_string().repeat(width),
        Style::default().fg(color),
    ))
}

/// Sentinel `LineSource` for padding rows that carry no block metadata.
fn empty_line_source() -> LineSource {
    LineSource {
        decoration_width: 0,
        streaming: false,
        block_identity: None,
        foldable: false,
    }
}

fn context_prompt_lines(prompt: Option<&str>, width: usize) -> Vec<Line<'static>> {
    let Some(prompt) = prompt.filter(|text| !text.is_empty()) else {
        return vec![Line::from(Span::styled(
            "System prompt is not loaded yet.",
            Style::default().fg(Color::DarkGray),
        ))];
    };
    let width = width.max(1);
    prompt
        .split('\n')
        .flat_map(|line| wrap_str(line, width))
        .map(Line::from)
        .collect()
}

fn context_view_max_scroll(line_count: usize, viewport_height: usize) -> usize {
    line_count.saturating_sub(viewport_height)
}

fn inventory_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    use std::{collections::HashSet, fs, path::Path};

    let cwd = &app.session.current_cwd;
    let agent = app.resolve_current_agent();
    let mut entries: Vec<(String, bool, String)> = Vec::new();
    let active_skills = crate::agents::select_skills(&app.loaded_skills, agent);
    let active_skill_paths: HashSet<_> = active_skills.iter().map(|s| s.path.clone()).collect();
    for skill in &app.loaded_skills {
        let active = active_skill_paths.contains(&skill.path);
        let reason = if active {
            String::new()
        } else if skill.hidden {
            "hidden, but available".into()
        } else {
            "excluded by selected agent or shadowed by a higher-precedence skill".into()
        };
        entries.push((format!("skill  {}", skill.path.display()), active, reason));
    }

    let active_rules = crate::agent::system_prompt::read_rules(cwd, None);
    let active_rule_paths: HashSet<_> = active_rules.iter().map(|(p, _)| p.clone()).collect();
    let mut rule_roots = Vec::new();
    let mut dir = Path::new(cwd).to_path_buf();
    loop {
        rule_roots.push(dir.join(".xi/rules"));
        rule_roots.push(dir.join(".agents/rules"));
        match dir.parent() {
            Some(parent) if parent != dir => dir = parent.to_path_buf(),
            _ => break,
        }
    }
    if let Some(home) = directories::BaseDirs::new() {
        rule_roots.push(home.home_dir().join(".xi/rules"));
        rule_roots.push(home.home_dir().join(".agents/rules"));
    }
    let mut seen_rule_paths = HashSet::new();
    for root in rule_roots {
        let Ok(files) = fs::read_dir(&root) else {
            continue;
        };
        let mut files: Vec<_> = files
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "md"))
            .collect();
        files.sort();
        for path in files {
            if !seen_rule_paths.insert(path.clone()) {
                continue;
            }
            let active = active_rule_paths.contains(&path);
            let reason = if active {
                String::new()
            } else if active_rule_paths
                .iter()
                .any(|active_path| active_path.file_name() == path.file_name())
            {
                "shadowed by a nearer rule with the same filename".into()
            } else {
                "not included by the rule loader".into()
            };
            entries.push((format!("rule    {}", path.display()), active, reason));
        }
    }

    let active_agent_entries = crate::agent::system_prompt::read_agents_md(
        cwd,
        None,
        agent.and_then(|a| a.agents_md.as_deref()),
    );
    let mut active_agent_paths: HashSet<_> = active_agent_entries
        .iter()
        .filter(|e| e.path.as_os_str() != "(agent AGENTS.md)")
        .map(|e| e.path.clone())
        .collect();
    if let Some(agent) = agent.filter(|a| a.agents_md.is_some()) {
        active_agent_paths.insert(agent.base_dir.join("AGENTS.md"));
    }
    let mut instruction_candidates = Vec::new();
    if let Some(home) = directories::BaseDirs::new() {
        instruction_candidates.push(home.home_dir().to_path_buf());
    }
    let mut dir = Path::new(cwd).to_path_buf();
    loop {
        instruction_candidates.push(dir.clone());
        match dir.parent() {
            Some(parent) if parent != dir => dir = parent.to_path_buf(),
            _ => break,
        }
    }
    instruction_candidates.extend(
        app.agents
            .iter()
            .map(|candidate| candidate.base_dir.clone()),
    );
    let mut seen_instructions = HashSet::new();
    for base in instruction_candidates {
        for rel in [".xi/AGENTS.md", ".agents/AGENTS.md", "AGENTS.md"] {
            let path = base.join(rel);
            if !path.is_file() || !seen_instructions.insert(path.clone()) {
                continue;
            }
            let active = active_agent_paths.contains(&path);
            let reason = if active {
                String::new()
            } else if app
                .agents
                .iter()
                .any(|candidate| candidate.base_dir.join("AGENTS.md") == path)
            {
                "instructions for an unselected agent".into()
            } else if agent.is_some_and(|a| a.agents_md.is_some())
                && directories::BaseDirs::new().is_some_and(|h| path.starts_with(h.home_dir()))
            {
                "replaced by selected agent instructions".into()
            } else {
                "lower-precedence AGENTS.md in this directory".into()
            };
            entries.push((format!("instruction  {}", path.display()), active, reason));
        }
    }
    for candidate in &app.agents {
        let active = agent.is_some_and(|a| a.name == candidate.name);
        entries.push((
            format!("agent  {}", candidate.path.display()),
            active,
            if active {
                String::new()
            } else {
                "not selected".into()
            },
        ));
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));
    if entries.is_empty() {
        return vec![Line::from(Span::styled(
            "No instruction, rule, or skill files discovered.",
            Style::default().fg(Color::DarkGray),
        ))];
    }
    entries
        .into_iter()
        .flat_map(|(path, active, reason)| {
            let (status, color) = if active {
                ("ACTIVE", Color::Green)
            } else if reason == "hidden, but available" {
                ("HIDDEN", Color::Yellow)
            } else {
                ("inactive", Color::DarkGray)
            };
            let suffix = if reason.is_empty() {
                String::new()
            } else {
                format!("  ({reason})")
            };
            let wrapped = wrap_str(&format!("{path}{suffix}"), width.saturating_sub(9).max(1));
            wrapped.into_iter().enumerate().map(move |(i, text)| {
                let mut spans = Vec::new();
                if i == 0 {
                    spans.push(Span::styled(
                        format!("{status:<8} "),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ));
                } else {
                    spans.push(Span::raw("         "));
                }
                spans.push(Span::raw(text));
                Line::from(spans)
            })
        })
        .collect()
}

fn render_context_view(f: &mut ratatui::Frame, app: &mut App, area: Rect) {
    let inventory = app.context_view.kind == crate::context_view_state::ContextViewKind::Inventory;
    let title = if inventory {
        "  Context files  "
    } else {
        "  System prompt  "
    };
    let hints = if inventory {
        "↑↓ / PgUp/PgDn scroll   Home/End jump   Esc/F3 close  "
    } else {
        "↑↓ / PgUp/PgDn scroll   Home/End jump   Esc/F2 close  "
    };
    let header_bg = app
        .theme
        .menu
        .selection
        .header
        .bg
        .unwrap_or(Color::Rgb(20, 45, 20));
    let gap = (area.width as usize).saturating_sub(title.width() + hints.width());
    let header = Line::from(vec![
        Span::styled(
            title,
            Style::default()
                .fg(Color::White)
                .bg(header_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ".repeat(gap), Style::default().bg(header_bg)),
        Span::styled(
            hints,
            Style::default().bg(header_bg).add_modifier(Modifier::DIM),
        ),
    ]);
    let header_area = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1.min(area.height),
    };
    f.render_widget(Paragraph::new(header), header_area);
    if area.height <= 1 {
        app.context_view.clamp_scroll(0);
        return;
    }

    let (content_area, scrollbar_area) = split_scrollbar_column(Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: area.height - 1,
    });
    let prompt_lines = if inventory {
        inventory_lines(app, content_area.width as usize)
    } else {
        context_prompt_lines(
            app.agent_config.system_prompt.as_deref(),
            content_area.width as usize,
        )
    };
    let viewport_height = content_area.height as usize;
    let max_scroll = context_view_max_scroll(prompt_lines.len(), viewport_height);
    app.context_view.clamp_scroll(max_scroll);
    let visible_end = app
        .context_view
        .scroll
        .saturating_add(viewport_height)
        .min(prompt_lines.len());
    let visible =
        prompt_lines[app.context_view.scroll.min(prompt_lines.len())..visible_end].to_vec();
    f.render_widget(Paragraph::new(visible), content_area);
    if max_scroll > 0
        && let Some(scrollbar_area) = scrollbar_area
    {
        let mut state = ScrollbarState::new(max_scroll + 1).position(app.context_view.scroll);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight),
            scrollbar_area,
            &mut state,
        );
    }
}

fn split_panel(
    area: Rect,
    heights: layout::PanelHeights,
    below_input_preview_height: usize,
) -> Vec<Rect> {
    Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(heights.activity_height),
            Constraint::Length(heights.pending_messages_height),
            Constraint::Length(heights.provider_status_height),
            Constraint::Length(heights.completion_height),
            Constraint::Length(heights.selection_header_height),
            Constraint::Length(heights.selection_items_height),
            Constraint::Length(heights.login_header_height),
            Constraint::Length(heights.login_content_height),
            Constraint::Length(heights.halfblock_height),
            Constraint::Length(heights.input_height),
            Constraint::Length(heights.halfblock_height),
            Constraint::Length(below_input_preview_height as u16),
            Constraint::Length(heights.info_height),
        ])
        .split(area)
        .to_vec()
}

/// Sum of the rendered line counts in a visual baseline.
fn total_lines_of(baseline: &[(std::sync::Arc<str>, usize)]) -> usize {
    baseline.iter().map(|(_, lines)| lines).sum()
}

fn build_log_layout_cached(app: &mut App, width: usize, display: &DisplayConfig) -> usize {
    // Flush any pending session-mutation dirty flag into the log cache.
    if app.session.take_dirty() {
        app.log_view.invalidate();
    }
    let step_cursor = app.step_back.cursor;
    let streaming = app.streaming();
    if !matches!(&app.log_view.log_cache.cached_layout, Some((rev, w, sc, _))
        if *rev == app.log_view.log_cache.revision && *w == width && *sc == step_cursor)
    {
        let cfg = ToolBodyConfig {
            full_output: app.log_view.full_output,
            ..ToolBodyConfig::default()
        };
        let layout = if let Some((kept, discarded)) = app.display_messages_split() {
            let mut layout = build_log_layout_with_expansion(
                &[],
                &kept,
                0,
                false,
                width,
                &cfg,
                &app.theme,
                display,
                &app.log_view.expanded_blocks,
                &mut app.log_view.block_cache,
            );
            let mut discarded_layout = build_log_layout_with_expansion(
                &[],
                &discarded,
                0,
                false,
                width,
                &cfg,
                &app.theme,
                display,
                &app.log_view.expanded_blocks,
                &mut app.log_view.block_cache,
            );
            discarded_layout.dim();
            layout.blocks.extend(discarded_layout.blocks);
            layout
        } else {
            let committed = app
                .session
                .session_state
                .as_ref()
                .map(|s| s.display_messages())
                .unwrap_or(&[]);
            let overlay = app.session.live_turn.render_overlay(streaming);
            let committed_generation = app
                .session
                .session_state
                .as_ref()
                .map_or(0, |s| s.display_generation());
            build_log_layout_with_expansion(
                committed,
                &overlay,
                committed_generation,
                streaming,
                width,
                &cfg,
                &app.theme,
                display,
                &app.log_view.expanded_blocks,
                &mut app.log_view.block_cache,
            )
        };
        // A width change reflows every block, so the row counts (and with them
        // the anchor) no longer describe this layout.
        let previous = if app.log_view.visual_baseline_width == Some(width) {
            app.log_view.take_visual_baseline()
        } else {
            ::log::debug!(
                target: "throbber.trace",
                "visual baseline dropped on width change: old_width={:?} new_width={width} baseline_present={} anchor={:?}",
                app.log_view.visual_baseline_width,
                app.log_view.visual_baseline.is_some(),
                app.log_view
                    .last_block_padding
                    .map(|padding| padding.rows()),
            );
            app.log_view.clear_padding();
            app.log_view.visual_baseline_width = Some(width);
            None
        };
        let baseline: Vec<(std::sync::Arc<str>, usize)> = layout
            .blocks
            .iter()
            .map(|block| (block.identity.clone(), block.lines.len()))
            .collect();
        // 1. Rerender the blocks and note the line delta of the whole log. The
        //    delta covers every block, not just the streaming ones: a tool batch
        //    that commits usually shrinks its block (preview replaced by the
        //    result), and that shrink needs padding like any other.
        let previous_lines = previous.as_deref().map_or(0, total_lines_of);
        let delta = if previous.is_some() && streaming && app.log_view.auto_scroll {
            layout.total_lines() as isize - previous_lines as isize
        } else {
            0
        };
        let update = if previous.is_none() {
            VisualUpdate::NonContentLayoutChange
        } else if streaming && app.log_view.auto_scroll {
            VisualUpdate::Delta(delta.max(0))
        } else {
            VisualUpdate::NonContentLayoutChange
        };
        let baseline_blocks = baseline.len();
        let previous_blocks = previous.as_ref().map_or(0, Vec::len);
        ::log::debug!(
            target: "throbber.trace",
            "layout update: revision={} width={} step_cursor={step_cursor:?} streaming={streaming} previous_blocks={previous_blocks} new_blocks={baseline_blocks} previous_lines={previous_lines} current_lines={} update={update:?}",
            app.log_view.log_cache.revision,
            width,
            layout.total_lines(),
        );
        // Streaming geometry, one delta per frame:
        //   1. the rendered blocks changed by `delta` rows (computed above),
        //   2. padding absorbs that delta (shrink adds padding, growth spends
        //      it),
        //   3. growth the padding could not absorb steals the throbber row, and
        //      only what is left over scrolls.
        // The activity row's own space is accounted for in `draw`, which also
        // runs on frames where this layout cache hits.
        let padding_before = app
            .log_view
            .last_block_padding
            .map_or(0, |padding| padding.rows());
        let mut leftover_growth = 0;
        if streaming && app.log_view.auto_scroll && delta != 0 {
            let padding = app
                .log_view
                .last_block_padding
                .get_or_insert_with(PaddingState::new);
            if delta < 0 {
                padding.absorb_shrink(delta.unsigned_abs());
            } else {
                leftover_growth = padding.consume_growth(delta as usize);
                // Growth beyond padding consumes the visible activity row before
                // it can scroll existing content upward.
                if leftover_growth > 0 && app.log_view.last_throbber_visible {
                    leftover_growth -= 1;
                    app.log_view.throbber_row_consumed = true;
                }
            }
        }
        let padding_after = app
            .log_view
            .last_block_padding
            .map_or(0, |padding| padding.rows());
        ::log::debug!(
            target: "throbber.trace",
            "layout padding: update={update:?} delta={delta} padding={padding_before}->{padding_after} leftover_growth={leftover_growth} streaming={streaming}",
        );
        app.log_view.set_visual_baseline(baseline);
        app.agent_turn.update_visual_state_with_padding(
            Some(update),
            padding_before,
            std::time::Instant::now(),
        );

        let rev = app.log_view.log_cache.revision;
        app.log_view.log_cache.cached_layout = Some((rev, width, step_cursor, layout));
    } else {
        app.agent_turn
            .update_visual_state(None, std::time::Instant::now());
    }
    app.log_view
        .log_cache
        .cached_layout
        .as_ref()
        .unwrap()
        .3
        .total_lines()
}

fn anchored_block_scroll(
    block_top: usize,
    block_len: usize,
    old_screen_top: isize,
    viewport_height: usize,
) -> usize {
    let anchored_scroll = if old_screen_top < 0 {
        block_top
    } else {
        block_top.saturating_sub(old_screen_top as usize)
    };
    let bottom_visible_scroll = block_top
        .saturating_add(block_len)
        .saturating_sub(viewport_height);
    anchored_scroll.max(bottom_visible_scroll).min(block_top)
}

/// Vertical layout of the streaming log.
///
/// The content is bottom-anchored above the rows reserved below it: the padding
/// rows plus the activity row, which keeps a row of its own (appearing consumes
/// a padding row from the counter instead). That is the whole of the padding
/// mechanism — a block that shrinks adds padding rows, which keep the content
/// where it is, and a block that grows spends them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LogWindow {
    /// First content line drawn.
    first_line: usize,
    /// Content rows drawn.
    content_rows: usize,
    /// Blank rows above the content.
    top_padding: usize,
    /// Blank rows below the content, excluding the activity row.
    bottom_padding: usize,
    /// Rows reserved below the content (padding plus the activity row).
    reserved_below: usize,
}

fn log_window(
    inner_height: usize,
    content_len: usize,
    padding: usize,
    throbber: bool,
) -> LogWindow {
    let reserved_below = padding.saturating_add(usize::from(throbber));
    let content_rows = inner_height.saturating_sub(reserved_below).min(content_len);
    LogWindow {
        first_line: content_len.saturating_sub(content_rows),
        content_rows,
        top_padding: inner_height
            .saturating_sub(reserved_below)
            .saturating_sub(content_len),
        bottom_padding: padding,
        reserved_below,
    }
}

#[allow(clippy::too_many_arguments)]
fn panel_inputs<'a>(
    app: &'a App,
    terminal_height: usize,
    width: usize,
    input_line_count: usize,
    resume_hint_visible: bool,
    ask_user_header_lines: usize,
    has_activity: bool,
    selection_rows: usize,
    completion_rows: usize,
) -> PanelInputs<'a> {
    PanelInputs {
        terminal_height,
        width,
        input_line_count,
        show_info: app.show_info,
        login_active: app.login.active,
        selection_mode: app.selection.active,
        selection_items_len: selection_rows,
        completions_len: completion_rows,
        resume_hint_visible,
        ask_user_selection_no_freeform: app.ask_user_selection_no_freeform(),
        ask_user_header_lines,
        login_url: app.login.url.as_deref(),
        has_login_code: app.login.code.is_some(),
        has_activity,
        has_provider_status: app.provider_status_visible(),
        queued_steering_len: app.queue_preview_above_line_count(),
    }
}

/// Lays out the selection menu for the current frame: derives the row budget
/// from the other panels and wraps each item, keeping the selected item in
/// view. Returns `None` when no selection menu is active.
#[allow(clippy::too_many_arguments)]
fn frame_selection_view(
    app: &App,
    terminal_height: usize,
    width: usize,
    input_line_count: usize,
    resume_hint_visible: bool,
    ask_user_header_lines: usize,
    below_input_preview_height: usize,
    has_activity: bool,
) -> Option<menu::SelectionView> {
    if !app.selection.active {
        return None;
    }
    let inputs = panel_inputs(
        app,
        terminal_height,
        width,
        input_line_count,
        resume_hint_visible,
        ask_user_header_lines,
        has_activity,
        0,
        0,
    );
    let max_lines = selection_max_lines(inputs, below_input_preview_height);
    let view = build_selection_view(
        &app.theme.menu.selection,
        &app.selection.items,
        app.selection.selected,
        app.selection.scroll,
        width,
        max_lines,
    );
    if view.has_scrollbar() {
        Some(build_selection_view(
            &app.theme.menu.selection,
            &app.selection.items,
            app.selection.selected,
            app.selection.scroll,
            width.saturating_sub(1),
            max_lines,
        ))
    } else {
        Some(view)
    }
}

pub fn draw(f: &mut ratatui::Frame, app: &mut App) {
    style_textarea(app);

    let terminal_height = f.area().height as usize;
    let width = f.area().width as usize;
    let resume_hint_visible = app.should_show_resume_hint();

    let active_lines = if app.input_mode == InputMode::Shell {
        app.shell.textarea.lines()
    } else {
        app.textarea.lines()
    };

    let input_line_count = input_visual_line_count(active_lines, width);
    let display = app.display.clone();
    let below_input_preview_height = app.queue_preview_below_line_count();

    let ask_user_header_lines = if app.selection.active { 1 } else { 0 };

    ::log::debug!(
        target: "throbber.trace",
        "panel decision: active={} visible={} full_output={} activity_row_before={} width={} terminal_height={terminal_height}",
        app.streaming(),
        app.throbber_visible(),
        app.log_view.full_output,
        app.log_view.full_output,
        width,
    );
    let mut selection_view = frame_selection_view(
        app,
        terminal_height,
        width,
        input_line_count,
        resume_hint_visible,
        ask_user_header_lines,
        below_input_preview_height,
        app.log_view.full_output,
    );
    let selection_rows = selection_view.as_ref().map_or(0, |v| v.lines.len());
    let completion_popup_lines =
        if !app.selection.active && !app.login.active && !app.completion.completions.is_empty() {
            Some(build_completion_lines(
                &app.theme.menu,
                &app.completion.completions,
                app.completion.completion_selected,
                width,
            ))
        } else {
            None
        };
    let completion_rows = completion_popup_lines.as_ref().map_or(0, |l| l.len());

    let mut layout = compute_panel_heights(panel_inputs(
        app,
        terminal_height,
        width,
        input_line_count,
        resume_hint_visible,
        ask_user_header_lines,
        app.log_view.full_output,
        selection_rows,
        completion_rows,
    ));

    let mut chunks = split_panel(f.area(), layout, below_input_preview_height);

    let mut log_area = chunks[0];
    let mut activity_area = chunks[1];
    let mut pending_messages_area = chunks[2];
    let mut provider_status_area = chunks[3];
    let mut completion_area = chunks[4];
    let mut sel_header_area = chunks[5];
    let mut sel_items_area = chunks[6];
    let mut login_hdr_area = chunks[7];
    let mut login_body_area = chunks[8];
    let mut top_hb_area = chunks[9];
    let mut input_area = chunks[10];
    let mut bot_hb_area = chunks[11];
    let mut pending_below_area = chunks[12];
    let mut info_area = chunks[13];

    let mut inner_height = log_area.height as usize;
    let (mut log_content_area, mut log_scrollbar_area) = split_scrollbar_column(log_area);
    let mut log_width = log_content_area.width as usize;
    let previous_log_height = app.log_view.last_log_height;
    app.log_view.last_log_height = inner_height;

    app.log_view.last_log_width = log_width;

    ::log::debug!(
        target: "throbber.trace",
        "viewport: activity_height={} log_height={} log_width={} previous_log_height={} auto_scroll={} scroll={} padding={:?}",
        layout.activity_height,
        inner_height,
        log_width,
        previous_log_height,
        app.log_view.auto_scroll,
        app.log_view.log_scroll,
        app.log_view
            .last_block_padding
            .as_ref()
            .map(|padding| padding.rows()),
    );

    let content_len = if app.context_view.active {
        if app.log_view.log_cache.cached_layout.is_none() {
            app.log_view.log_cache.cached_layout = Some((
                app.log_view.log_cache.revision,
                log_width,
                app.step_back.cursor,
                log::LogLayout::default(),
            ));
        }
        0
    } else {
        build_log_layout_cached(app, log_width, &display)
    };

    // The logical layout update above may change activity-row visibility. Recompute
    // panel geometry before rendering so the same frame uses the new row height;
    // otherwise the log is drawn once with stale geometry and visibly jumps on
    // the following frame.
    let final_has_activity = app.log_view.full_output;
    selection_view = frame_selection_view(
        app,
        terminal_height,
        width,
        input_line_count,
        resume_hint_visible,
        ask_user_header_lines,
        below_input_preview_height,
        final_has_activity,
    );
    let final_selection_rows = selection_view.as_ref().map_or(0, |v| v.lines.len());
    let final_layout = compute_panel_heights(panel_inputs(
        app,
        terminal_height,
        width,
        input_line_count,
        resume_hint_visible,
        ask_user_header_lines,
        final_has_activity,
        final_selection_rows,
        completion_rows,
    ));
    if final_layout != layout {
        layout = final_layout;
        chunks = split_panel(f.area(), layout, below_input_preview_height);
        log_area = chunks[0];
        activity_area = chunks[1];
        pending_messages_area = chunks[2];
        provider_status_area = chunks[3];
        completion_area = chunks[4];
        sel_header_area = chunks[5];
        sel_items_area = chunks[6];
        login_hdr_area = chunks[7];
        login_body_area = chunks[8];
        top_hb_area = chunks[9];
        input_area = chunks[10];
        bot_hb_area = chunks[11];
        pending_below_area = chunks[12];
        info_area = chunks[13];
        inner_height = log_area.height as usize;
        (log_content_area, log_scrollbar_area) = split_scrollbar_column(log_area);
        log_width = log_content_area.width as usize;
        app.log_view.last_log_height = inner_height;
    }

    // The throbber is rendered as a virtual line appended after the last
    // content line, so it scrolls out of view with the rest of the log.
    let throbber_visible = app.throbber_visible();
    let throbber = throbber_visible.then(|| status::throbber_line(app));
    let total_lines = if app.context_view.active {
        0
    } else {
        content_len + usize::from(throbber_visible)
    };
    if let Some((identity, old_screen_top)) = app.log_view.pending_anchor.take()
        && !app.log_view.auto_scroll
        && let Some((new_top, new_len)) =
            app.log_view
                .log_cache
                .cached_layout
                .as_ref()
                .and_then(|(_, _, _, layout)| {
                    let mut offset = 0;
                    for block in &layout.blocks {
                        let start = offset;
                        offset += block.lines.len();
                        if block.identity.as_ref() == identity.as_str() {
                            return Some((start, block.lines.len()));
                        }
                    }
                    None
                })
    {
        app.log_view.log_scroll =
            anchored_block_scroll(new_top, new_len, old_screen_top, inner_height);
    }
    let max_scroll = total_lines.saturating_sub(inner_height);

    if app.log_view.auto_scroll {
        app.log_view.log_scroll = max_scroll;
    } else if app.step_back.cursor.is_some() && app.log_view.log_scroll == usize::MAX {
        // Centre the step-cursor boundary in the viewport.
        let kept_count = app
            .display_messages_split()
            .map(|(kept, _)| {
                let cfg = ToolBodyConfig {
                    full_output: app.log_view.full_output,
                    ..ToolBodyConfig::default()
                };
                build_log_layout_with_expansion(
                    &[],
                    &kept,
                    0,
                    false,
                    log_width,
                    &cfg,
                    &app.theme,
                    &display,
                    &app.log_view.expanded_blocks,
                    &mut app.log_view.block_cache,
                )
                .total_lines()
            })
            .unwrap_or(0);
        let half_height = inner_height / 2;
        app.log_view.log_scroll = kept_count.saturating_sub(half_height).min(max_scroll);
    } else {
        app.log_view.log_scroll = app.log_view.log_scroll.min(max_scroll);
        if app.log_view.log_scroll >= max_scroll {
            app.log_view.auto_scroll = true;
        }
    }

    let has_scrollbar = total_lines > inner_height && !app.log_view.auto_scroll;
    let log_scroll = app.log_view.log_scroll;

    // The activity row keeps its own row: when it appears it takes a padding
    // row with it, and when it disappears it gives that row back.
    if app.log_view.auto_scroll && app.streaming() {
        let visible = throbber.is_some();
        let was_visible = std::mem::replace(&mut app.log_view.last_throbber_visible, visible);
        match (was_visible, visible) {
            (false, true) => {
                if let Some(padding) = &mut app.log_view.last_block_padding {
                    padding.shrink_by(1);
                }
                app.log_view.throbber_row_consumed = false;
            }
            (true, false) => {
                if !app.log_view.throbber_row_consumed
                    && let Some(padding) = &mut app.log_view.last_block_padding
                {
                    padding.absorb_shrink(1);
                }
                app.log_view.throbber_row_consumed = false;
            }
            _ => {}
        }
    }

    // Rows kept free below the content: the padding rows, plus the activity row
    // when it is visible.
    let padding = if app.log_view.auto_scroll {
        app.log_view
            .last_block_padding
            .map_or(0, |padding| padding.rows())
    } else {
        0
    };
    let window = log_window(inner_height, content_len, padding, throbber.is_some());
    let content_top_row = window.top_padding as isize - window.first_line as isize;
    let (first_line, reserved_below) = if app.log_view.auto_scroll {
        (window.first_line, window.reserved_below)
    } else {
        (log_scroll, 0)
    };

    ::log::debug!(
        target: "throbber.trace",
        "render geometry: total_lines={} content_len={} inner_height={} padding={} reserved_below={} first_line={first_line} content_top_row={content_top_row} throbber_visible={}",
        total_lines,
        content_len,
        inner_height,
        padding,
        reserved_below,
        app.throbber_visible(),
    );

    let (visible_lines, visible_sources): (Vec<Line<'static>>, Vec<LineSource>) = {
        let layout = &app.log_view.log_cache.cached_layout.as_ref().unwrap().3;
        if app.log_view.auto_scroll {
            let mut lines: Vec<Line<'static>> = vec![Line::default(); window.top_padding];
            let mut sources: Vec<LineSource> = vec![empty_line_source(); window.top_padding];
            let (wl, ws) = layout.visible_window(
                window.first_line,
                window
                    .first_line
                    .saturating_add(window.content_rows)
                    .min(content_len),
            );
            lines.extend(wl);
            sources.extend(ws);
            lines.extend(std::iter::repeat_n(Line::default(), window.bottom_padding));
            sources.extend(std::iter::repeat_n(
                empty_line_source(),
                window.bottom_padding,
            ));
            if let Some(throbber) = &throbber {
                lines.push(throbber.clone());
                sources.push(empty_line_source());
            }
            (lines, sources)
        } else if total_lines <= inner_height {
            let padding = inner_height - total_lines;
            let mut lines: Vec<Line<'static>> = vec![Line::default(); padding];
            let mut sources: Vec<LineSource> = vec![empty_line_source(); padding];
            let (wl, ws) = layout.visible_window(0, content_len);
            lines.extend(wl);
            sources.extend(ws);
            if let Some(throbber) = &throbber {
                lines.push(throbber.clone());
                sources.push(empty_line_source());
            }
            (lines, sources)
        } else {
            let start = log_scroll;
            let end = (start + inner_height).min(total_lines);
            let content_end = end.min(content_len);
            let (mut lines, mut sources) = layout.visible_window(start, content_end);
            // The throbber occupies the virtual line at index `content_len`,
            // only included when the visible window reaches the bottom.
            if let Some(throbber) = &throbber
                && content_len >= start
                && content_len < end
            {
                lines.push(throbber.clone());
                sources.push(empty_line_source());
            }
            (lines, sources)
        }
    };

    // ── Mouse selection highlight pass ────────────────────────────────────────
    // Store visible lines on the mouse state for text extraction.
    app.mouse_select.visible_lines = visible_lines.clone();
    app.mouse_select.hit_map = visible_sources;
    app.mouse_select.log_area_top = 0;
    app.mouse_select.log_area_width = log_width as u16;
    app.mouse_select.log_scroll = log_scroll;
    let visible_lines = apply_mouse_highlight(visible_lines, app);

    let hover_source = app
        .mouse_select
        .hover_row
        .saturating_sub(app.mouse_select.log_area_top) as usize;
    let hovered_identity = app
        .mouse_select
        .hit_map
        .get(hover_source)
        .filter(|source| source.foldable && !source.streaming)
        .and_then(|source| source.block_identity.clone());
    let chevron_row = hovered_identity.as_ref().and_then(|identity| {
        let start = app
            .log_view
            .log_cache
            .cached_layout
            .as_ref()
            .and_then(|(_, _, _, layout)| layout.block_start_line(identity))?;
        (start >= log_scroll && start < log_scroll.saturating_add(inner_height))
            .then_some(start.saturating_sub(log_scroll))
    });

    let log_paragraph =
        Paragraph::new(Text::from(visible_lines)).block(Block::default().borders(Borders::NONE));

    f.render_widget(Clear, log_area);
    if app.context_view.active {
        render_context_view(f, app, log_area);
    } else {
        f.render_widget(log_paragraph, log_content_area);
    }
    if let (Some(row), Some(identity)) = (chevron_row, hovered_identity) {
        let glyph = if app.log_view.expanded_blocks.contains(&identity) {
            "⌃"
        } else {
            "⌄"
        };
        let chevron_area = ratatui::layout::Rect {
            x: log_content_area
                .x
                .saturating_add(log_content_area.width.saturating_sub(1)),
            y: log_content_area.y.saturating_add(row as u16),
            width: 1,
            height: 1,
        };
        f.render_widget(
            Paragraph::new(glyph).style(Style::default().fg(Color::DarkGray)),
            chevron_area,
        );
    }

    if has_scrollbar && let Some(scrollbar_area) = log_scrollbar_area {
        let mut scrollbar_state =
            ScrollbarState::new(max_scroll + 1).position(app.log_view.log_scroll);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight),
            scrollbar_area,
            &mut scrollbar_state,
        );
    }

    if layout.completion_height > 0 {
        if let Some(popup_lines) = completion_popup_lines {
            f.render_widget(Paragraph::new(popup_lines), completion_area);
        } else if resume_hint_visible {
            let hint = Line::from(vec![
                Span::styled(
                    "  hint: ",
                    Style::default().add_modifier(ratatui::style::Modifier::DIM),
                ),
                Span::styled("Ctrl+R", Style::default().fg(Color::Yellow)),
                Span::styled(
                    " resumes the latest session for this folder • /resume opens session picker",
                    Style::default().add_modifier(ratatui::style::Modifier::DIM),
                ),
            ]);
            f.render_widget(Paragraph::new(vec![hint]), completion_area);
        }
    }

    if app.selection.active {
        let header_bg = app
            .theme
            .menu
            .selection
            .header
            .bg
            .unwrap_or(Color::Rgb(20, 45, 20));

        let header_lines: Vec<Line<'static>> = {
            // ── Selection header ──────────────────────────────────────────────
            let hints = if app.selection.kind == Some(SelectionKind::AskUser) {
                if app.ask_user_selection_no_freeform() {
                    "↑↓ navigate   Enter select  "
                } else {
                    "↑↓ navigate   Enter select   Esc cancel  "
                }
            } else if app.selection.kind == Some(SelectionKind::KeybindingHelp) {
                "↑↓ navigate   PageUp/PageDown scroll   Esc close  "
            } else if app.in_provider_selection_mode() {
                if app.selection_filter_enabled() {
                    "↑↓ navigate   Enter select   Ctrl+E edit provider   Ctrl+R remove provider   type filter   Esc cancel  "
                } else {
                    "↑↓ navigate   Enter select   Ctrl+E edit provider   Ctrl+R remove provider   Esc cancel  "
                }
            } else if app.in_provider_removal_confirmation_mode() {
                "↑↓ navigate   Enter select   Esc cancel  "
            } else if app.selection_filter_enabled() {
                "↑↓ navigate   type filter   Enter select   Esc cancel  "
            } else {
                "↑↓ navigate   Enter select   Esc cancel  "
            };
            #[cfg(unix)]
            let sudo_prompt = if app.selection.kind == Some(SelectionKind::SudoApproval) {
                app.sudo
                    .prompt
                    .as_deref()
                    .map(|prompt| {
                        let prompt: String = prompt
                            .chars()
                            .map(|ch| if ch.is_control() { ' ' } else { ch })
                            .collect();
                        format!(" — {prompt}")
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            #[cfg(unix)]
            let title = format!("{}{}", app.selection.title, sudo_prompt);
            #[cfg(not(unix))]
            let title = app.selection.title.to_string();
            let gap = width.saturating_sub(title.width() + hints.width());
            let header_line = Line::from(vec![
                Span::styled(
                    title,
                    Style::default()
                        .fg(Color::White)
                        .bg(header_bg)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                ),
                Span::styled(" ".repeat(gap), Style::default().bg(header_bg)),
                Span::styled(
                    hints.to_string(),
                    Style::default()
                        .bg(header_bg)
                        .add_modifier(ratatui::style::Modifier::DIM),
                ),
            ]);
            vec![header_line]
        };

        f.render_widget(Paragraph::new(header_lines), sel_header_area);

        let selection_total = selection_view
            .as_ref()
            .map_or(app.selection.items.len(), |v| v.total_items);
        let selection_scrollbar_needed = selection_view.as_ref().is_some_and(|v| v.has_scrollbar());
        let first_visible_item = selection_view.as_ref().map_or(0, |v| v.first_item);
        let (sel_content_area, sel_scrollbar_area) = if selection_scrollbar_needed {
            split_scrollbar_column(sel_items_area)
        } else {
            (sel_items_area, None)
        };

        let selection_lines = selection_view.take().map(|v| v.lines).unwrap_or_default();
        f.render_widget(Paragraph::new(selection_lines), sel_content_area);

        if selection_scrollbar_needed && let Some(scrollbar_area) = sel_scrollbar_area {
            let mut scrollbar_state =
                ScrollbarState::new(selection_total.max(1)).position(first_visible_item);
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight),
                scrollbar_area,
                &mut scrollbar_state,
            );
        }
    }

    if app.login.active {
        const LOGIN_HINTS: &str = "Enter actions   Esc cancel  ";
        let provider = app.login.provider.as_deref().unwrap_or("provider");
        let title = format!("  Authenticating: {provider}");
        let gap = width.saturating_sub(title.width() + LOGIN_HINTS.width());
        let header_bg = app
            .theme
            .login
            .header
            .bg
            .unwrap_or(ratatui::style::Color::Rgb(20, 30, 60));
        let header_line = Line::from(vec![
            Span::styled(
                title,
                Style::default()
                    .fg(Color::White)
                    .bg(header_bg)
                    .add_modifier(ratatui::style::Modifier::BOLD),
            ),
            Span::styled(" ".repeat(gap), Style::default().bg(header_bg)),
            Span::styled(
                LOGIN_HINTS,
                Style::default()
                    .bg(header_bg)
                    .add_modifier(ratatui::style::Modifier::DIM),
            ),
        ]);
        f.render_widget(Paragraph::new(vec![header_line]), login_hdr_area);

        let content_lines = build_login_content_lines(app, width);
        f.render_widget(Paragraph::new(content_lines), login_body_area);
    }

    if !app.login.active && !app.ask_user_selection_no_freeform() {
        let panel_bg = if app.input_mode == InputMode::Shell {
            app.theme.input.shell.bg.unwrap_or(Color::Rgb(24, 34, 32))
        } else if app.ask_user_freeform_mode() {
            app.theme
                .input
                .ask_user
                .bg
                .unwrap_or(Color::Rgb(50, 30, 15))
        } else {
            app.theme.input.normal.bg.unwrap_or(Color::Rgb(30, 30, 40))
        };
        f.render_widget(
            Paragraph::new(halfblock_line(width, '▄', panel_bg)),
            top_hb_area,
        );
        f.render_widget(
            Paragraph::new(halfblock_line(width, '▀', panel_bg)),
            bot_hb_area,
        );
    }

    if layout.activity_height > 0 {
        status::render_activity(f, activity_area, app);
    }

    if layout.pending_messages_height > 0 {
        pending::render_before(f, pending_messages_area, app);
    }

    if layout.provider_status_height > 0 {
        status::render_provider_status(f, provider_status_area, app);
    }

    if !app.login.active && !app.ask_user_selection_no_freeform() {
        let is_shell = app.input_mode == InputMode::Shell;
        let panel_bg = if is_shell {
            app.theme.input.shell.bg.unwrap_or(Color::Rgb(24, 34, 32))
        } else if app.ask_user_freeform_mode() {
            app.theme
                .input
                .ask_user
                .bg
                .unwrap_or(Color::Rgb(50, 30, 15))
        } else {
            app.theme.input.normal.bg.unwrap_or(Color::Rgb(30, 30, 40))
        };
        render_input_panel(f, input_area, app, panel_bg);
    }

    if below_input_preview_height > 0 {
        pending::render_after(f, pending_below_area, app);
    }

    if app.show_info {
        let context_window = context_window_for_model(&app.provider.current_model);
        let used_tokens = app.latest_usage.and_then(|u| u.used_tokens());
        let cached_tokens = app.latest_usage.and_then(|u| u.cached_tokens);
        let thinking = app
            .provider
            .thinking_supported
            .then_some(app.provider.current_thinking.as_str());
        let info_line = build_info_line(
            &app.theme.info,
            &app.provider.current_instance.id,
            &app.provider.current_model,
            thinking,
            app.active_agent.as_deref(),
            context_window,
            used_tokens,
            cached_tokens,
            app.cache_miss_warning,
            width,
        );
        f.render_widget(Paragraph::new(vec![info_line]), info_area);
    }
}

/// Apply reverse-video highlighting to lines that are within the mouse
/// drag selection range.
fn apply_mouse_highlight(mut lines: Vec<Line<'static>>, app: &App) -> Vec<Line<'static>> {
    let (start_row, end_row, start_col, end_col) = match app.mouse_select.selection_range() {
        Some(r) => r,
        None => return lines,
    };
    let log_top = app.mouse_select.log_area_top;
    let hit_map = &app.mouse_select.hit_map;

    let highlight_style = Style::default().add_modifier(Modifier::REVERSED);

    for (vi, line) in lines.iter_mut().enumerate() {
        let abs_row = log_top + vi as u16;
        if abs_row < start_row || abs_row > end_row {
            continue;
        }

        let deco = hit_map.get(vi).map(|ls| ls.decoration_width).unwrap_or(0);

        // Clamp column bounds per row (matching extract_selected_text).
        let (col_from, col_to) = if abs_row == start_row && abs_row == end_row {
            (start_col.max(deco), end_col + 1)
        } else if abs_row == start_row {
            (start_col.max(deco), u16::MAX)
        } else if abs_row == end_row {
            (deco, end_col + 1)
        } else {
            (deco, u16::MAX)
        };

        // Walk spans, splitting at column boundaries so only the
        // characters inside [col_from, col_to) get the highlight style.
        let mut col: u16 = 0;
        let mut new_spans: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() * 2);

        for s in &line.spans {
            let content: &str = s.content.as_ref();
            let span_width = unicode_width::UnicodeWidthStr::width(content) as u16;
            let span_end = col + span_width;

            // Entirely before selection or entirely after — pass through.
            if span_end <= col_from || col >= col_to {
                new_spans.push(s.clone());
                col = span_end;
                continue;
            }

            // Split into before / inside / after.
            let mut char_col: u16 = col;
            let mut before = String::new();
            let mut inside = String::new();
            let mut after = String::new();

            for ch in content.chars() {
                let chw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
                let ch_end = char_col + chw;
                if ch_end <= col_from {
                    before.push(ch);
                } else if char_col >= col_to {
                    after.push(ch);
                } else {
                    inside.push(ch);
                }
                char_col = ch_end;
            }

            if !before.is_empty() {
                new_spans.push(Span::styled(before, s.style));
            }
            if !inside.is_empty() {
                new_spans.push(Span::styled(inside, s.style.patch(highlight_style)));
            }
            if !after.is_empty() {
                new_spans.push(Span::styled(after, s.style));
            }

            col = span_end;
        }

        line.spans = new_spans;
    }

    lines
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    #[test]
    fn anchored_block_scroll_preserves_visible_top() {
        assert_eq!(anchored_block_scroll(30, 5, 4, 20), 26);
    }

    #[test]
    fn anchored_block_scroll_moves_above_view_block_to_top() {
        assert_eq!(anchored_block_scroll(10, 5, -3, 20), 10);
    }

    #[test]
    fn anchored_block_scroll_reveals_expanded_bottom_without_losing_top() {
        assert_eq!(anchored_block_scroll(30, 18, 4, 20), 28);
    }

    #[test]
    fn anchored_block_scroll_keeps_tall_block_top_aligned() {
        assert_eq!(anchored_block_scroll(30, 30, 4, 20), 30);
    }

    use super::*;
    use crate::ui::log::append_tool_result_block;
    use crate::{
        agent::AgentLoopConfig,
        auth::AuthFlow,
        completion::CompletionItem,
        llm::{AssistantPhase, Message},
        thinking::ThinkingLevel,
    };
    use serde_json::json;

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    }

    fn make_app() -> App {
        use crate::config::DisplayConfig;
        let instance = crate::provider_instance::ProviderInstance::new(
            "copilot",
            crate::provider_instance::BackendPreset::Copilot,
        );
        App::new(
            instance,
            "gpt-4o",
            ThinkingLevel::Medium,
            AgentLoopConfig {
                tools: HashMap::new(),
                file_tracker: std::sync::Arc::new(std::sync::Mutex::new(
                    crate::agent::FileTracker::new(),
                )),
                tool_output_log: std::sync::Arc::new(std::sync::Mutex::new(
                    crate::agent::ToolOutputLog::new("test"),
                )),
                session_events: vec![],
                current_model: "gpt-4o".to_string(),
                auto_compaction_enabled: true,
                manual_compaction_requested: false,
                manual_compaction_instructions: None,
                executor: std::sync::Arc::new(crate::agent::DefaultToolExecutor::new()),
                system_prompt: None,
                hooks: HashMap::new(),
                hook_ipc: crate::hooks::HookIpcPublisherHandle::disabled(),
                session_id: String::new(),
            },
            DisplayConfig::default(),
            crate::config::ThrobberConfig::default(),
            crate::features::FeatureState::default(),
        )
    }

    fn render_to_plain_lines(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
        terminal.draw(|f| draw(f, app)).expect("draw succeeds");
        buffer_to_plain_lines(terminal.backend().buffer(), width, height)
    }

    fn render_to_buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
        terminal.draw(|f| draw(f, app)).expect("draw succeeds");
        terminal.backend().buffer().clone()
    }

    fn buffer_to_plain_lines(
        buf: &ratatui::buffer::Buffer,
        width: u16,
        height: u16,
    ) -> Vec<String> {
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }
    /// True for a line that consists solely of braille glyphs, which is how the
    /// activity row is rendered.
    fn is_braille_line(line: &str) -> bool {
        !line.trim().is_empty()
            && line
                .trim()
                .chars()
                .all(|c| ('\u{2800}'..='\u{28FF}').contains(&c))
    }

    #[test]
    fn input_wrap_prefers_word_boundaries() {
        let chunks = input::wrap_input_line("hello world from xi", 11);
        assert_eq!(
            chunks,
            vec!["hello world".to_string(), " from xi".to_string()]
        );
    }

    #[test]
    fn input_wrap_splits_long_tokens_at_viewport_boundary() {
        let chunks = input::wrap_input_line("small superlongtokenhere", 10);
        assert_eq!(
            chunks,
            vec![
                "small supe".to_string(),
                "rlongtoken".to_string(),
                "here".to_string()
            ]
        );
    }

    #[test]
    fn input_selection_is_mapped_across_wrapped_lines() {
        let lines = vec!["hello world".to_string()];
        let wrapped = input::wrap_input_for_render(&lines, (0, 11), Some(((0, 3), (0, 9))), 6);

        assert_eq!(wrapped.lines, vec!["hello ", "world"]);
        assert_eq!(wrapped.selection, Some(((0, 3), (1, 3))));
    }

    #[test]
    fn input_selection_is_rendered_with_textarea_selection_style() {
        use ratatui::style::Color;
        use ratatui_textarea::CursorMove;

        let mut app = make_app();
        app.textarea.insert_str("select me");
        app.textarea.move_cursor(CursorMove::Head);
        app.textarea.start_selection();
        app.textarea.move_cursor(CursorMove::Forward);
        app.textarea
            .set_selection_style(Style::default().bg(Color::Red));

        let buffer = render_to_buffer(&mut app, 40, 12);
        assert!(
            buffer
                .content
                .iter()
                .any(|cell| { cell.symbol() == "s" && cell.style().bg == Some(Color::Red) })
        );
    }

    #[test]
    fn stashed_draft_preview_renders_below_composer() {
        let mut app = make_app();
        app.textarea.insert_str("composer marker");
        app.session.drafts.push("first stashed draft".to_string());

        let lines = render_to_plain_lines(&mut app, 80, 20);
        let composer_row = lines
            .iter()
            .position(|line| line.contains("composer marker"))
            .expect("composer is visible");
        let draft_row = lines
            .iter()
            .position(|line| line.contains("first stashed draft"))
            .expect("draft preview is visible");
        let separator_row = lines
            .iter()
            .position(|line| line.contains('▀'))
            .expect("lower separator is visible");
        assert_eq!(separator_row, composer_row + 1);
        assert!(draft_row > separator_row, "stash preview follows separator");
    }

    #[test]
    fn pending_steering_and_stashed_draft_use_distinct_icons() {
        let mut app = make_app();
        app.runtime
            .queued_steering
            .push("pending steering".to_string());
        app.session.drafts = vec![
            "saved for later".to_string(),
            "older draft one".to_string(),
            "older draft two".to_string(),
            "older draft three".to_string(),
        ];
        let lines = render_to_plain_lines(&mut app, 80, 20);

        let pending = lines
            .iter()
            .find(|line| line.contains("pending steering"))
            .expect("pending steering preview is visible");
        let stashed = lines
            .iter()
            .find(|line| line.contains("saved for later"))
            .expect("stashed draft preview is visible");
        assert!(pending.contains("📣"));
        assert!(stashed.contains("📌"));
        assert!(!stashed.contains("stashed"));
        let hidden_stash = lines
            .iter()
            .find(|line| line.contains("2 more..."))
            .expect("hidden stash count is visible");
        assert!(hidden_stash.contains("📌"));
    }

    #[test]
    fn input_visual_line_count_wraps_long_lines() {
        let lines = vec!["short".to_string(), "12345 67890".to_string()];
        let count = input_visual_line_count(&lines, 6);
        assert_eq!(count, 3);
    }

    #[test]
    fn layout_uses_visual_input_line_count_for_wrapped_input() {
        let wrapped_lines = input_visual_line_count(&["a very long single line".to_string()], 8);
        assert!(wrapped_lines > 1);

        let heights = compute_panel_heights(PanelInputs {
            terminal_height: 20,
            width: 8,
            input_line_count: wrapped_lines,
            show_info: false,
            login_active: false,
            selection_mode: false,
            selection_items_len: 0,
            completions_len: 0,
            resume_hint_visible: false,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: None,
            has_login_code: false,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });

        assert_eq!(heights.input_height as usize, wrapped_lines);
    }

    #[test]
    fn layout_hides_input_and_halfblocks_when_login_active() {
        let heights = compute_panel_heights(PanelInputs {
            terminal_height: 40,
            width: 100,
            input_line_count: 8,
            show_info: false,
            login_active: true,
            selection_mode: false,
            selection_items_len: 0,
            completions_len: 3,
            resume_hint_visible: false,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: None,
            has_login_code: false,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });

        assert_eq!(heights.input_height, 0);
        assert_eq!(heights.halfblock_height, 0);
        assert_eq!(heights.login_header_height, 1);
        assert!(heights.login_content_height >= 2);
    }

    #[test]
    fn layout_hides_completion_when_login_or_selection_active() {
        let login = compute_panel_heights(PanelInputs {
            terminal_height: 40,
            width: 100,
            input_line_count: 2,
            show_info: false,
            login_active: true,
            selection_mode: false,
            selection_items_len: 0,
            completions_len: 5,
            resume_hint_visible: false,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: None,
            has_login_code: false,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });
        let selection = compute_panel_heights(PanelInputs {
            terminal_height: 40,
            width: 100,
            input_line_count: 2,
            show_info: false,
            login_active: false,
            selection_mode: true,
            selection_items_len: 4,
            completions_len: 5,
            resume_hint_visible: false,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: None,
            has_login_code: false,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });

        assert_eq!(login.completion_height, 0);
        assert_eq!(selection.completion_height, 0);
    }

    #[test]
    fn layout_shows_resume_hint_row_when_applicable() {
        let heights = compute_panel_heights(PanelInputs {
            terminal_height: 30,
            width: 100,
            input_line_count: 1,
            show_info: false,
            login_active: false,
            selection_mode: false,
            selection_items_len: 0,
            completions_len: 0,
            resume_hint_visible: true,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: None,
            has_login_code: false,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });
        assert_eq!(heights.completion_height, 1);
    }

    #[test]
    fn layout_selection_item_rows_are_clamped_to_max_visible() {
        let heights = compute_panel_heights(PanelInputs {
            terminal_height: 40,
            width: 100,
            input_line_count: 1,
            show_info: false,
            login_active: false,
            selection_mode: true,
            selection_items_len: MAX_SELECTION_VISIBLE + 10,
            completions_len: 0,
            resume_hint_visible: false,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: None,
            has_login_code: false,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });

        assert_eq!(heights.selection_header_height, 1);
        assert_eq!(
            heights.selection_items_height as usize,
            MAX_SELECTION_VISIBLE
        );
    }

    #[test]
    fn layout_input_height_is_capped_at_40_percent_of_terminal() {
        let heights = compute_panel_heights(PanelInputs {
            terminal_height: 20,
            width: 80,
            input_line_count: 99,
            show_info: false,
            login_active: false,
            selection_mode: false,
            selection_items_len: 0,
            completions_len: 0,
            resume_hint_visible: false,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: None,
            has_login_code: false,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });
        assert_eq!(heights.input_height, 8);
        assert_eq!(heights.halfblock_height, 1);
    }

    #[test]
    fn layout_info_bar_height_follows_toggle() {
        let hidden = compute_panel_heights(PanelInputs {
            terminal_height: 20,
            width: 80,
            input_line_count: 1,
            show_info: false,
            login_active: false,
            selection_mode: false,
            selection_items_len: 0,
            completions_len: 0,
            resume_hint_visible: false,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: None,
            has_login_code: false,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });
        let shown = compute_panel_heights(PanelInputs {
            terminal_height: 20,
            width: 80,
            input_line_count: 1,
            show_info: true,
            login_active: false,
            selection_mode: false,
            selection_items_len: 0,
            completions_len: 0,
            resume_hint_visible: false,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: None,
            has_login_code: false,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });

        assert_eq!(hidden.info_height, 0);
        assert_eq!(shown.info_height, 1);
    }

    #[test]
    fn layout_handles_small_terminals_without_underflow() {
        let heights = compute_panel_heights(PanelInputs {
            terminal_height: 1,
            width: 2,
            input_line_count: 0,
            show_info: true,
            login_active: true,
            selection_mode: true,
            selection_items_len: 0,
            completions_len: 0,
            resume_hint_visible: true,
            ask_user_selection_no_freeform: false,
            ask_user_header_lines: 0,
            login_url: Some("https://example.com/very/long/url"),
            has_login_code: true,
            has_activity: false,
            has_provider_status: false,
            queued_steering_len: 0,
        });

        assert!(heights.input_height <= 1);
        assert_eq!(heights.selection_header_height, 1);
        assert_eq!(heights.selection_items_height, 1);
        assert!(heights.login_content_height >= 2);
    }

    #[test]
    fn draw_login_mode_renders_auth_header_and_hides_input_textarea() {
        let mut app = make_app();
        app.login.active = true;
        app.login.provider = Some("copilot".to_string());
        app.login.info = "Waiting for browser".to_string();

        app.textarea.insert_char('x');

        let lines = render_to_plain_lines(&mut app, 80, 20);
        let joined = lines.join("\n");
        assert!(joined.contains("Authenticating: copilot"), "{joined}");
        assert!(!joined.contains('x'), "{joined}");
    }

    #[test]
    fn draw_selection_mode_renders_title_and_visible_items() {
        let mut app = make_app();
        app.selection.active = true;
        app.selection.title = "  Pick item  ";
        app.selection.items = vec![
            CompletionItem {
                label: "alpha".to_string(),
                detail: String::new(),
                complete_to: String::new(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            },
            CompletionItem {
                label: "beta".to_string(),
                detail: String::new(),
                complete_to: String::new(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            },
        ];

        let lines = render_to_plain_lines(&mut app, 80, 20);
        let joined = lines.join("\n");
        assert!(joined.contains("Pick item"), "{joined}");
        assert!(joined.contains("alpha"), "{joined}");
        assert!(joined.contains("beta"), "{joined}");
    }

    #[test]
    fn draw_info_bar_renders_provider_model_context_sections() {
        let mut app = make_app();
        app.show_info = true;

        let lines = render_to_plain_lines(&mut app, 120, 20);
        let joined = lines.join("\n");
        assert!(joined.contains("provider copilot"), "{joined}");
        assert!(joined.contains("model gpt-4o"), "{joined}");
        assert!(joined.contains("context"), "{joined}");
    }

    #[test]
    fn thinking_shrink_keeps_viewport_anchored() {
        let mut app = make_app();
        app.session.ensure_event_log_for_submit();
        for i in 0..20 {
            app.session
                .append_user_message(format!("user message {i:02}"), 0);
        }
        app.begin_agent_turn();
        // Keep the activity row out of the geometry: this test is about the
        // padding rule only.
        app.agent_turn.activity_visible = false;
        app.log_view.last_throbber_visible = false;

        // First streaming frame: no thinking yet. This freezes the anchor
        // total at the committed-history height.
        app.session.live_turn.assistant_thinking = Some(String::new());
        let _first = render_to_plain_lines(&mut app, 80, 20);

        // Thinking grows to fill the five-line tail window.
        app.session.live_turn.assistant_thinking = Some("c0\nc1\n\nc2\nc3\nc4".to_string());
        let grown = render_to_plain_lines(&mut app, 80, 20);
        let grown_think = grown.iter().position(|l| l.contains("c1")).unwrap();

        // Appending one more line makes the leading empty line enter the tail
        // window and get trimmed, shrinking the thinking block by one row.
        app.session.live_turn.assistant_thinking = Some("c0\nc1\n\nc2\nc3\nc4\nc5".to_string());
        let shrunk = render_to_plain_lines(&mut app, 80, 20);
        let shrunk_think = shrunk.iter().position(|l| l.contains("c2")).unwrap();

        // Everything above the thinking block must stay put.
        let grown_user = grown
            .iter()
            .position(|l| l.contains("user message 19"))
            .unwrap();
        let shrunk_user = shrunk
            .iter()
            .position(|l| l.contains("user message 19"))
            .unwrap();
        assert_eq!(
            grown_user, shrunk_user,
            "content above the block must stay static"
        );

        // The first visible thinking line must stay on the same screen row.
        assert_eq!(
            grown_think, shrunk_think,
            "thinking block top should stay anchored"
        );

        // The shrunk line is absorbed as a blank row at the bottom of the log.
        let shrunk_last = shrunk.iter().position(|l| l.contains("c5")).unwrap();
        assert!(
            shrunk
                .get(shrunk_last + 1)
                .is_some_and(|l| l.trim().is_empty()),
            "bottom padding should fill the shrunk row, got {:?}",
            shrunk.get(shrunk_last + 1)
        );
    }

    #[test]
    fn thinking_shrink_keeps_viewport_anchored_in_a_short_log() {
        let mut app = make_app();
        app.session.ensure_event_log_for_submit();
        app.session
            .append_user_message("short log prompt".to_string(), 0);
        app.begin_agent_turn();
        // Keep the activity row out of the geometry so rows are comparable.
        app.agent_turn.activity_visible = false;

        app.session.live_turn.assistant_thinking = Some("t0\nt1\nt2".to_string());
        let short = render_to_plain_lines(&mut app, 80, 20);
        let short_top = short.iter().position(|l| l.contains("t0")).unwrap();

        // Growing the block scrolls the content up by the added row.
        app.session.live_turn.assistant_thinking = Some("t0\nt1\nt2\nt3".to_string());
        let tall = render_to_plain_lines(&mut app, 80, 20);
        let tall_top = tall.iter().position(|l| l.contains("t0")).unwrap();
        assert_eq!(
            short_top,
            tall_top + 1,
            "growth of one row scrolls the content up by one row"
        );

        // Shrinking back must not pull the content down again: the freed row
        // is absorbed as bottom padding.
        app.session.live_turn.assistant_thinking = Some("t0\nt1\nt2".to_string());
        let shrunk = render_to_plain_lines(&mut app, 80, 20);
        let shrunk_top = shrunk.iter().position(|l| l.contains("t0")).unwrap();
        assert_eq!(
            shrunk_top, tall_top,
            "a shrinking block must keep the content on the same rows"
        );
        let t2_row = shrunk.iter().position(|l| l.contains("t2")).unwrap();
        assert!(
            shrunk.get(t2_row + 1).is_some_and(|l| l.trim().is_empty()),
            "the freed row should be blank, got {:?}",
            shrunk.get(t2_row + 1)
        );
    }

    #[test]
    fn anchor_padding_survives_a_frame_without_a_detected_shrink() {
        // Regression: padding used to be re-derived from per-frame shrink
        // deltas, so any frame that rebuilt the layout without a height change
        // (reflow, cache invalidation, repeated identical content) lost the
        // padding and dropped the whole transcript by the shrunk rows.
        let mut app = make_app();
        app.session.ensure_event_log_for_submit();
        app.session
            .append_user_message("short log prompt".to_string(), 0);
        app.begin_agent_turn();
        app.agent_turn.activity_visible = false;

        let marker_row = |lines: &[String]| {
            lines
                .iter()
                .position(|l| l.contains("short log prompt"))
                .unwrap()
        };

        app.session.live_turn.assistant_thinking = Some("t0\nt1\nt2".to_string());
        let short_row = marker_row(&render_to_plain_lines(&mut app, 80, 20));

        app.session.live_turn.assistant_thinking = Some("t0\nt1\nt2\nt3\nt4".to_string());
        let tall_row = marker_row(&render_to_plain_lines(&mut app, 80, 20));
        assert_eq!(short_row, tall_row + 2, "growth scrolls the content up");

        app.session.live_turn.assistant_thinking = Some("t0\nt1\nt2".to_string());
        let shrunk_row = marker_row(&render_to_plain_lines(&mut app, 80, 20));
        assert_eq!(shrunk_row, tall_row, "the shrink is padded");

        // Rebuild the layout without any height change: the padding must stay.
        app.log_view.invalidate();
        let repeated_row = marker_row(&render_to_plain_lines(&mut app, 80, 20));
        assert_eq!(
            repeated_row, shrunk_row,
            "padding must not depend on a per-frame shrink delta"
        );
    }

    #[test]
    fn padding_tour_deltas_keep_the_content_row_stable() {
        // Abstract delta script for padding arithmetic. Positive = rows added
        // by streaming, negative = rows a block gave up, 0 = layout rebuilt
        // without a size change. This is intentionally not a frame-for-frame
        // replay of the timing-sensitive provider tour.
        let script: [isize; 37] = [
            1, 1, 1, 1, 1, 1, // step 1: shell body grows a line at a time
            0, // step 1 tail: idle, activity row returns with no padding
            1, -1, 1, -1, 1, -1, 1, -1, -1, // step 2: streaming thinking grows and
            // trims its trailing row, leaving one padding row behind
            1, 1, 1, // step 3: growth spends the padding, then steals the row
            1, 1, 7, // step 4: thinking drift plus a taller read_file body
            0, // step 4 tail: idle, activity row returns onto the padding
            1, 1, -1, // step 5: partial consumption, then another trim
            0,  // step 5 tail: idle again
            1, 7, -6, 1, 1, 1, 1, 1, // step 6: async multi-tool interleaving
            0, // step 7: local work, no output
            2, // step 8: answer text
        ];

        let inner_height = 40;
        let mut content_len = 20usize;
        let mut padding = PaddingState::new();
        let row = |content_len: usize, padding: &PaddingState| {
            let window = log_window(inner_height, content_len, padding.rows(), false);
            window.top_padding as isize - window.first_line as isize
        };

        let mut previous_row = row(content_len, &padding);
        for (i, delta) in script.into_iter().enumerate() {
            content_len = (content_len as isize + delta) as usize;

            // Step 2/3: padding absorbs the delta, then reports what is left.
            let leftover = if delta < 0 {
                padding.absorb_shrink(delta.unsigned_abs());
                0
            } else {
                padding.consume_growth(delta as usize)
            };

            let current_row = row(content_len, &padding);
            assert_eq!(
                current_row,
                previous_row - leftover as isize,
                "frame {i}: delta {delta} with padding {} must move the content by {leftover} rows",
                padding.rows()
            );
            assert!(
                current_row <= previous_row,
                "frame {i}: the content must never move down"
            );
            previous_row = current_row;
        }
    }

    #[test]
    fn activity_row_keeps_its_own_space() {
        // Appearing consumes one padding row from the counter and gets a row of
        // its own, so the reserved space - and the content position - is
        // unchanged.
        let inner_height = 40;
        let content_len = 20;
        let without = log_window(inner_height, content_len, 5, false);
        let with = log_window(inner_height, content_len, 4, true);
        assert_eq!(without.reserved_below, 5);
        assert_eq!(with.reserved_below, 5);
        assert_eq!(without.top_padding, with.top_padding);
        assert_eq!(without.first_line, with.first_line);
        assert_eq!(without.bottom_padding, 5);
        assert_eq!(with.bottom_padding, 4);
    }

    #[test]
    fn throbber_takes_a_padding_row_when_it_appears() {
        let mut app = make_app();
        app.session.ensure_event_log_for_submit();
        for i in 0..20 {
            app.session
                .append_user_message(format!("user message {i:02}"), 0);
        }
        app.begin_agent_turn();
        app.agent_turn.activity_visible = false;
        render_to_plain_lines(&mut app, 80, 20);
        app.log_view.last_block_padding = Some(PaddingState { padding: 2 });
        app.log_view.last_throbber_visible = false;
        let before = render_to_plain_lines(&mut app, 80, 20);

        // Appearing consumes a padding row, so the activity row gets its own
        // space without moving the content.
        app.agent_turn.activity_visible = true;
        let after = render_to_plain_lines(&mut app, 80, 20);
        assert_eq!(
            app.log_view
                .last_block_padding
                .map(|padding| padding.rows()),
            Some(1),
            "the activity row takes one padding row with it"
        );
        let row = app.log_view.last_log_height - 1;
        assert!(before[row].is_empty());
        assert!(
            after[row]
                .chars()
                .any(|ch| ('\u{2800}'..='\u{28ff}').contains(&ch))
        );
        assert_eq!(&after[..row], &before[..row]);
    }

    #[test]
    fn growth_consumes_visible_throbber_row_without_returning_padding() {
        let mut app = make_app();
        app.session.ensure_event_log_for_submit();
        for i in 0..20 {
            app.session
                .append_user_message(format!("user message {i:02}"), 0);
        }
        app.begin_agent_turn();
        app.agent_turn.activity_visible = true;
        app.session.live_turn.assistant_thinking = Some("t0".to_string());
        let before = render_to_plain_lines(&mut app, 80, 20);
        let marker = |lines: &[String]| {
            lines
                .iter()
                .position(|line| line.contains("user message 19"))
                .unwrap()
        };
        let before_row = marker(&before);

        // The first new row consumes the only padding row; the second must
        // consume the visible activity row rather than returning it as padding.
        app.log_view.last_block_padding = Some(PaddingState { padding: 1 });
        app.log_view.last_throbber_visible = true;
        app.session.live_turn.assistant_thinking = Some("t0\nt1\nt2".to_string());
        let after = render_to_plain_lines(&mut app, 80, 20);

        assert_eq!(marker(&after), before_row - 1);
        assert_eq!(
            app.log_view
                .last_block_padding
                .map(|padding| padding.rows()),
            Some(0)
        );
        assert!(!app.agent_turn.activity_visible);
    }

    #[test]
    fn growth_with_no_padding_consumes_visible_throbber_row() {
        let mut app = make_app();
        app.session.ensure_event_log_for_submit();
        for i in 0..20 {
            app.session
                .append_user_message(format!("user message {i:02}"), 0);
        }
        app.begin_agent_turn();
        app.agent_turn.activity_visible = true;
        app.session.live_turn.assistant_thinking = Some("t0".to_string());
        let before = render_to_plain_lines(&mut app, 80, 20);
        let marker = |lines: &[String]| {
            lines
                .iter()
                .position(|line| line.contains("user message 19"))
                .unwrap()
        };
        let before_row = marker(&before);

        app.log_view.last_block_padding = Some(PaddingState { padding: 0 });
        app.log_view.last_throbber_visible = true;
        app.session.live_turn.assistant_thinking = Some("t0\nt1".to_string());
        let after = render_to_plain_lines(&mut app, 80, 20);

        assert_eq!(marker(&after), before_row);
        assert_eq!(
            app.log_view
                .last_block_padding
                .map(|padding| padding.rows()),
            Some(0)
        );
        assert!(!app.agent_turn.activity_visible);
    }

    #[test]
    fn ask_user_continuation_keeps_throbber_through_tool_result_layout_update() {
        let mut app = make_app();
        app.session.ensure_event_log_for_submit();
        app.session
            .append_user_message("run ask_user".to_string(), 0);
        app.begin_agent_turn();
        app.apply_agent_event(crate::agent::types::AgentEvent::ToolCallIntent {
            id: "ask-1".to_string(),
            name: "ask_user".to_string(),
            streaming_field: None,
        });
        app.apply_agent_event(crate::agent::types::AgentEvent::ToolCallStart {
            id: "ask-1".to_string(),
            name: "ask_user".to_string(),
            args: json!({"question": "Choose an option", "options": ["Continue"]}),
        });
        let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
        app.receive_ask_request(crate::agent::types::AskRequest {
            question: "Choose an option".to_string(),
            context: None,
            options: vec![crate::agent::types::AskUserOption {
                title: "Continue".to_string(),
                description: None,
            }],
            allow_multiple: false,
            allow_freeform: false,
            reply: reply_tx,
        });

        // Capture the layout while the prompt is open and the tool has not yet
        // returned. The continuation result will change this layout.
        let waiting = render_to_plain_lines(&mut app, 80, 20);
        assert!(!waiting.iter().any(|line| is_braille_line(line)));

        app.select_pending_ask_option("Continue".to_string());
        assert!(matches!(
            reply_rx.try_recv(),
            Ok(crate::agent::types::AskUserResponse::Answer(answer)) if answer == "Continue"
        ));
        assert!(
            app.throbber_visible(),
            "the answer should reveal the anticipatory throbber before continuation events"
        );
        let answered = render_to_plain_lines(&mut app, 80, 20);
        assert!(
            answered.iter().any(|line| is_braille_line(line)),
            "the immediate answer frame should retain the throbber: {answered:?}"
        );
        assert!(
            answered.iter().any(|line| line.contains("Continue")),
            "the submitted answer should appear in the tool result immediately: {answered:?}"
        );
        app.apply_agent_event(crate::agent::types::AgentEvent::ToolCallEnd {
            id: "ask-1".to_string(),
            result: crate::agent::types::ToolResult::ok_str("Continue"),
        });
        let confirmed = render_to_plain_lines(&mut app, 80, 20);
        assert_eq!(
            confirmed, answered,
            "the asynchronous tool result should confirm, not visibly replace, the optimistic result"
        );
        app.apply_agent_event(crate::agent::types::AgentEvent::TurnEnd);
        app.apply_agent_event(crate::agent::types::AgentEvent::TurnStart { continuation: true });

        let continuation = render_to_plain_lines(&mut app, 80, 20);
        assert!(
            continuation.iter().any(|line| is_braille_line(line)),
            "the continuation throbber should remain visible during layout reconciliation: {continuation:?}"
        );

        app.apply_agent_event(crate::agent::types::AgentEvent::TextToken {
            text: "The continuation response started.\n".to_string(),
            phase: AssistantPhase::Final,
        });
        let streaming = render_to_plain_lines(&mut app, 80, 20);
        assert!(
            !streaming.iter().any(|line| is_braille_line(line)),
            "subsequent model-output growth should still consume the throbber row: {streaming:?}"
        );
    }

    #[test]
    fn throbber_renders_on_the_first_frame_of_a_model_request() {
        let mut app = make_app();
        app.session.ensure_event_log_for_submit();
        for i in 0..20 {
            app.session
                .append_user_message(format!("user message {i:02}"), 0);
        }

        let before = render_to_plain_lines(&mut app, 80, 20);
        assert!(
            !before.iter().any(|l| is_braille_line(l)),
            "no throbber before the request starts, got {before:?}"
        );

        // No manual `activity_visible` forcing: the row must come from the
        // model-request start alone.
        app.begin_agent_turn();
        let after = render_to_plain_lines(&mut app, 80, 20);
        assert!(
            after.iter().any(|l| is_braille_line(l)),
            "expected the throbber on the first frame of the request, got {after:?}"
        );
    }

    #[test]
    fn throbber_scrolls_out_of_view_when_scrolling_up() {
        let mut app = make_app();
        app.session.ensure_event_log_for_submit();
        for i in 0..20 {
            app.session
                .append_user_message(format!("user message {i:02}"), 0);
        }
        app.begin_agent_turn();
        // Force the throbber visible immediately for this layout test.
        app.agent_turn.activity_visible = true;

        // Auto-scrolled to the bottom: the throbber is rendered within the log.
        let bottom = render_to_plain_lines(&mut app, 80, 20);
        assert!(
            bottom.iter().any(|l| is_braille_line(l)),
            "expected the throbber braille line when auto-scrolled, got {bottom:?}"
        );

        // Scrolling up a page moves the throbber out of the viewport like the
        // rest of the content instead of leaving it pinned at the bottom.
        app.log_view.scroll_up();
        let scrolled = render_to_plain_lines(&mut app, 80, 20);
        assert!(
            !scrolled.iter().any(|l| is_braille_line(l)),
            "throbber should scroll out of view, got {scrolled:?}"
        );
    }

    #[test]
    fn login_content_uses_device_flow_instruction() {
        let mut app = make_app();
        app.login.auth_flow = Some(AuthFlow::DeviceCode);
        app.login.info = "Waiting".to_string();

        let lines = build_login_content_lines(&mut app, 80);
        let row0 = line_text(&lines[0]);
        assert!(row0.contains("enter the code shown"), "{row0}");
    }

    #[test]
    fn login_content_uses_redirect_flow_instruction() {
        let mut app = make_app();
        app.login.auth_flow = Some(AuthFlow::RedirectCallback);
        app.login.info = "Waiting".to_string();

        let lines = build_login_content_lines(&mut app, 80);
        let row0 = line_text(&lines[0]);
        assert!(row0.contains("redirect back automatically"), "{row0}");
    }

    #[test]
    fn login_content_wraps_url_for_narrow_width() {
        let mut app = make_app();
        app.login.info = "Waiting".to_string();
        app.login.url = Some("https://example.com/very/long/path/that/should/wrap".to_string());

        let lines = build_login_content_lines(&mut app, 20);
        assert!(
            lines.len() >= 5,
            "expected wrapped URL rows, got {}",
            lines.len()
        );
        assert!(lines.iter().any(|l| line_text(l).contains("URL:")));
    }

    #[test]
    fn login_content_shows_code_row_only_when_present() {
        let mut without_code = make_app();
        without_code.login.info = "Waiting".to_string();
        let lines_without = build_login_content_lines(&mut without_code, 80);
        assert!(!lines_without.iter().any(|l| line_text(l).contains("Code:")));

        let mut with_code = make_app();
        with_code.login.info = "Waiting".to_string();
        with_code.login.code = Some("ABCD-1234".to_string());
        let lines_with = build_login_content_lines(&mut with_code, 80);
        assert!(lines_with.iter().any(|l| line_text(l).contains("Code:")));
    }

    #[test]
    fn completion_rows_omit_separator_when_detail_empty() {
        let items = vec![CompletionItem {
            label: "/model gpt-4o".to_string(),
            detail: String::new(),
            complete_to: "/model gpt-4o".to_string(),
            loading: false,
            error: false,
            hint: false,
            match_range: None,
        }];
        let lines = build_completion_lines(&crate::theme::MenuTheme::default(), &items, 0, 80);
        assert!(!line_text(&lines[0]).contains('—'));
    }

    #[test]
    fn completion_loading_rows_render_without_detail_column() {
        let items = vec![CompletionItem {
            label: "loading models…".to_string(),
            detail: "ignored".to_string(),
            complete_to: String::new(),
            loading: true,
            error: false,
            hint: false,
            match_range: None,
        }];
        let lines = build_completion_lines(&crate::theme::MenuTheme::default(), &items, 0, 80);
        let row = line_text(&lines[0]);
        assert!(row.contains("loading models…"));
        assert!(!row.contains('—'));
    }

    #[test]
    fn completion_label_column_alignment_is_structurally_consistent() {
        let items = vec![
            CompletionItem {
                label: "/m".to_string(),
                detail: "first".to_string(),
                complete_to: "/m".to_string(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            },
            CompletionItem {
                label: "/very-long-command".to_string(),
                detail: "second".to_string(),
                complete_to: "/very-long-command".to_string(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            },
        ];

        let lines = build_completion_lines(&crate::theme::MenuTheme::default(), &items, 0, 120);
        let first = line_text(&lines[0]);
        let second = line_text(&lines[1]);
        assert_eq!(first.find('—'), second.find('—'));
    }

    #[test]
    fn selection_window_respects_scroll_and_max_visible() {
        let items: Vec<CompletionItem> = (0..30)
            .map(|i| CompletionItem {
                label: format!("item-{i}"),
                detail: String::new(),
                complete_to: String::new(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            })
            .collect();

        let lines =
            build_selection_lines(&crate::theme::SelectionTheme::default(), &items, 0, 5, 80);
        assert_eq!(lines.len(), MAX_SELECTION_VISIBLE);
        assert!(line_text(&lines[0]).contains("item-5"));
        assert!(line_text(lines.last().expect("expected last line")).contains("item-16"));
    }

    #[test]
    fn selection_rows_wrap_instead_of_clipping_long_labels() {
        // Options longer than the terminal width must wrap onto continuation
        // rows so no text is clipped away.
        let long = "alpha beta gamma delta epsilon zeta eta theta iota kappa";
        let items = vec![CompletionItem {
            label: long.to_string(),
            detail: String::new(),
            complete_to: String::new(),
            loading: false,
            error: false,
            hint: false,
            match_range: None,
        }];
        let lines =
            build_selection_lines(&crate::theme::SelectionTheme::default(), &items, 0, 0, 40);
        assert!(
            lines.len() > 1,
            "expected wrapped rows, got {}",
            lines.len()
        );
        let visible: String = lines.iter().map(|l| line_text(l)).collect();
        for word in long.split(' ') {
            assert!(
                visible.contains(word),
                "word {word:?} should stay visible across wrapped rows"
            );
        }
        for line in &lines {
            assert!(
                line_text(line).chars().count() <= 40,
                "row should not exceed terminal width: {:?}",
                line_text(line)
            );
        }
    }

    #[test]
    fn selection_selected_row_contains_cursor_prefix() {
        let items: Vec<CompletionItem> = (0..8)
            .map(|i| CompletionItem {
                label: format!("item-{i}"),
                detail: String::new(),
                complete_to: String::new(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            })
            .collect();

        let lines =
            build_selection_lines(&crate::theme::SelectionTheme::default(), &items, 6, 5, 80);
        assert!(line_text(&lines[1]).contains("▶ item-6"));
        assert!(!line_text(&lines[0]).contains('▶'));
    }

    #[test]
    fn selection_loading_row_renders_label_only() {
        let items = vec![CompletionItem {
            label: "fetching…".to_string(),
            detail: "unused".to_string(),
            complete_to: String::new(),
            loading: true,
            error: false,
            hint: false,
            match_range: None,
        }];

        let lines =
            build_selection_lines(&crate::theme::SelectionTheme::default(), &items, 0, 0, 80);
        let row = line_text(&lines[0]);
        assert!(row.contains("fetching…"));
        assert!(!row.contains("▶ "));
    }

    #[test]
    fn selection_detail_column_is_vertically_aligned() {
        let items = vec![
            CompletionItem {
                label: "short".to_string(),
                detail: "Alpha".to_string(),
                complete_to: String::new(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            },
            CompletionItem {
                label: "a-much-longer-label".to_string(),
                detail: "Beta".to_string(),
                complete_to: String::new(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            },
        ];

        // Use selected = usize::MAX so neither row gets the ▶ cursor prefix,
        // avoiding multi-byte offset skew in the byte-position comparison.
        let lines = build_selection_lines(
            &crate::theme::SelectionTheme::default(),
            &items,
            usize::MAX,
            0,
            80,
        );
        let first = line_text(&lines[0]);
        let second = line_text(&lines[1]);
        assert_eq!(first.find('—'), second.find('—'));
    }

    #[test]
    fn hidden_user_messages_are_not_rendered() {
        let mut hidden = Message::user("secret");
        hidden.hidden = true;
        let lines = log::build_log_layout(
            &[hidden, Message::assistant("shown")],
            false,
            80,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        assert_eq!(lines.len(), 1);
        assert_eq!(line_text(&lines[0]), "💬 shown");
    }

    #[test]
    fn streaming_empty_assistant_message_is_not_rendered() {
        let lines = log::build_log_layout(
            &[Message::assistant("")],
            true,
            80,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        assert!(lines.is_empty());
    }

    #[test]
    fn stream_suffix_is_only_on_final_visible_chunk() {
        let lines = log::build_log_layout(
            &[Message::assistant("abcdefghijklmnopqrstuvwxyz")],
            true,
            8,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        let rows_with_cursor: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter_map(|(idx, l)| line_text(l).contains('▋').then_some(idx))
            .collect();

        assert_eq!(rows_with_cursor.len(), 1);
        assert_eq!(rows_with_cursor[0], lines.len() - 1);
    }

    #[test]
    fn user_message_renders_block_edges() {
        let lines = log::build_log_layout(
            &[Message::user("hi")],
            false,
            10,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        assert_eq!(line_text(&lines[0]), "▄▄▄▄▄▄▄▄▄▄");
        assert_eq!(line_text(&lines[1]), "hi        ");
        assert_eq!(line_text(&lines[2]), "▀▀▀▀▀▀▀▀▀▀");
    }

    #[test]
    fn read_file_tool_call_annotates_range_from_next_result_display_range() {
        let messages = vec![
            Message::tool_call("1", "read_file", json!({"path": "src/main.rs"})),
            Message::tool_result("1", "alpha\nbeta", false).with_display_range(
                crate::llm::DisplayRange {
                    first_line: 10,
                    last_line: 20,
                    total_lines: 300,
                },
            ),
        ];

        let lines = log::build_log_layout(
            &messages,
            false,
            120,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        assert!(line_text(&lines[0]).contains("[10-20/300]"));
    }

    #[test]
    fn read_file_result_display_shows_content_without_header() {
        let messages = vec![
            Message::tool_call("1", "read_file", json!({"path": "src/main.rs"})),
            Message::tool_result("1", "alpha\nbeta", false).with_display_range(
                crate::llm::DisplayRange {
                    first_line: 10,
                    last_line: 20,
                    total_lines: 300,
                },
            ),
        ];

        let lines = log::build_log_layout(
            &messages,
            false,
            120,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        let rendered = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(!rendered.contains("[lines 10-20 of 300]"));
        assert!(rendered.contains("╭ alpha"));
    }

    #[test]
    fn tool_result_preview_truncates_with_line_count_marker() {
        // A bash result with many lines should be tail-truncated with ... (N lines total)
        let long_output = (1..=20)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let messages = vec![
            Message::tool_call("1", "bash", json!({"command": "echo hi"})),
            Message::tool_result("1", &long_output, false),
        ];

        let lines = log::build_log_layout(
            &messages,
            false,
            300,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        let rendered = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("20 total lines"), "{rendered}");
    }

    #[test]
    fn shell_tool_call_preserves_multiline_command_display() {
        let messages = vec![Message::tool_call(
            "1",
            "bash",
            json!({"command": "echo one\necho two\necho three"}),
        )];

        let lines = log::build_log_layout(
            &messages,
            false,
            120,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        let rendered = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(
            rendered.contains("💻 echo one\n │ echo two\n ╰ echo three"),
            "{rendered}"
        );
    }

    #[test]
    fn shell_tool_call_truncates_above_five_lines_with_line_count_marker() {
        let messages = vec![Message::tool_call(
            "1",
            "bash",
            json!({"command": "l1\nl2\nl3\nl4\nl5\nl6"}),
        )];

        let lines = log::build_log_layout(
            &messages,
            false,
            120,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        let rendered = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(
            rendered.contains("💻 l1\n │ l2\n │ l3\n │ l4\n │ l5\n ┆ … 6 total lines"),
            "{rendered}"
        );
        assert!(!rendered.contains("l6"), "{rendered}");
    }

    #[test]
    fn assistant_lines_are_prefixed_with_speech_bubble() {
        let messages = vec![Message::assistant("hello")];
        let lines = log::build_log_layout(
            &messages,
            false,
            80,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        assert_eq!(line_text(&lines[0]), "💬 hello");
    }

    #[test]
    fn assistant_provisional_phase_uses_thought_bubble() {
        let mut msg = Message::assistant("working");
        msg.assistant_phase = Some(AssistantPhase::Provisional);
        let lines = log::build_log_layout(
            &[msg],
            false,
            80,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        assert_eq!(line_text(&lines[0]), "💭 working");
    }

    #[test]
    fn assistant_unknown_phase_streaming_uses_thought_bubble() {
        let mut msg = Message::assistant("streaming");
        msg.assistant_phase = Some(AssistantPhase::Unknown);
        let lines = log::build_log_layout(
            &[msg],
            true,
            80,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        assert_eq!(line_text(&lines[0]), "💭 streaming▋");
    }

    #[test]
    fn static_assistant_notice_does_not_get_streaming_cursor() {
        let msg = Message::assistant(
            "[Agent is working. Press Ctrl-D again to quit and abort the agent loop]",
        );
        let lines = log::build_log_layout(
            &[msg],
            true,
            120,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        assert_eq!(
            line_text(&lines[0]),
            "💬 [Agent is working. Press Ctrl-D again to quit and abort the agent loop]"
        );
    }

    #[test]
    fn assistant_thinking_is_prefixed_with_brain() {
        let mut msg = Message::assistant("answer");
        msg.thinking = Some("planning".to_string());
        let messages = vec![msg];
        let lines = log::build_log_layout(
            &messages,
            false,
            80,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        assert_eq!(line_text(&lines[0]), "🧠 planning");
        assert_eq!(line_text(&lines[1]), "💬 answer");
    }

    #[test]
    fn wrap_str_splits_at_width() {
        // "hello world" at width 5 should produce at least two chunks.
        let chunks = input::wrap_str("hello world", 5);
        assert!(
            chunks.len() >= 2,
            "expected at least 2 chunks, got: {:?}",
            chunks
        );
    }

    #[test]
    fn wrap_str_handles_empty_input() {
        let chunks = input::wrap_str("", 80);
        assert_eq!(chunks, vec![String::new()]);
    }

    #[test]
    fn wrap_str_handles_width_zero() {
        // width=0 is the degenerate case; the whole string is returned as-is.
        let chunks = input::wrap_str("some text", 0);
        assert_eq!(chunks, vec!["some text".to_string()]);
    }

    #[test]
    fn wrap_str_short_text_fits_in_one_chunk() {
        let chunks = input::wrap_str("hi", 80);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], "hi");
    }

    #[test]
    fn normalize_terminal_segment_expands_tabs_from_current_column() {
        assert_eq!(input::normalize_terminal_segment("\talpha", 0), "    alpha");
        assert_eq!(input::normalize_terminal_segment("\talpha", 1), "   alpha");
    }

    #[test]
    fn normalize_terminal_segment_replaces_control_chars_with_spaces() {
        assert_eq!(
            input::normalize_terminal_segment("a\rb\u{1b}[31m", 0),
            "a b [31m"
        );
    }

    #[test]
    fn tool_result_block_prefixes_each_line() {
        let mut out = Vec::new();
        append_tool_result_block(&mut out, "line one\nline two", 80, Color::Green);
        assert_eq!(out.len(), 2);
        assert_eq!(line_text(&out[0]), " │ line one");
        assert_eq!(line_text(&out[1]), " │ line two");
    }

    #[test]
    fn tool_result_block_omits_trailing_blank_line() {
        let mut out = Vec::new();
        append_tool_result_block(&mut out, "uptime output\n", 80, Color::Green);
        assert_eq!(out.len(), 1);
        assert_eq!(line_text(&out[0]), " │ uptime output");
    }

    #[test]
    fn tool_result_block_wraps_and_keeps_prefix() {
        let mut out = Vec::new();
        append_tool_result_block(&mut out, "abcdef", 4, Color::Green);
        assert!(out.len() >= 2);
        for line in out {
            let text = line_text(&line);
            assert!(text.starts_with(" │ "));
            assert!(unicode_width::UnicodeWidthStr::width(text.as_str()) <= 4);
        }
    }

    #[test]
    fn tool_result_block_expands_leading_tabs_after_prefix() {
        let mut out = Vec::new();
        append_tool_result_block(&mut out, "\talpha", 20, Color::Green);
        assert_eq!(line_text(&out[0]), " │  alpha");
    }

    #[test]
    fn redraw_clears_stale_tool_output_cells() {
        let backend = ratatui::backend::TestBackend::new(40, 10);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
        let mut app = make_app();
        app.session.live_turn.notices.clear();
        app.session
            .live_turn
            .notices
            .extend(vec![Message::tool_result(
                "1",
                "tool output that used to be much longer",
                false,
            )]);

        terminal
            .draw(|f| draw(f, &mut app))
            .expect("first draw succeeds");

        app.session.live_turn.notices.clear();
        app.session
            .live_turn
            .notices
            .extend(vec![Message::tool_result("1", "short", false)]);

        terminal
            .draw(|f| draw(f, &mut app))
            .expect("second draw succeeds");

        let joined = buffer_to_plain_lines(terminal.backend().buffer(), 40, 10).join("\n");
        assert!(joined.contains("· short"), "{joined}");
        assert!(!joined.contains("much longer"), "{joined}");
    }

    #[test]
    fn log_user_background_does_not_extend_into_scrollbar_column() {
        let backend = ratatui::backend::TestBackend::new(20, 8);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
        let mut app = make_app();
        app.session.live_turn.notices.extend(vec![
            Message::user("one"),
            Message::user("two"),
            Message::user("three"),
            Message::user("four"),
        ]);
        // Scrolled up: scrollbar should be visible, reserving the rightmost column.
        app.log_view.auto_scroll = false;
        app.log_view.log_scroll = 0;

        terminal.draw(|f| draw(f, &mut app)).expect("draw succeeds");

        let buf = terminal.backend().buffer();
        let rightmost_x = 19;
        for y in 0..8 {
            assert_ne!(buf[(rightmost_x, y)].bg, Color::Rgb(50, 50, 64));
        }
    }

    #[test]
    fn scrollbar_hidden_when_at_bottom() {
        // When auto_scroll is true (pinned to bottom) the scrollbar must not
        // be rendered.  Verify by checking that no scrollbar glyph appears in
        // the rightmost column of the log rows (rows 0..last_log_height).
        let backend = ratatui::backend::TestBackend::new(20, 8);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
        let mut app = make_app();
        app.session.live_turn.notices.extend(vec![
            Message::user("one"),
            Message::user("two"),
            Message::user("three"),
            Message::user("four"),
        ]);
        // Default: auto_scroll = true (pinned to bottom).
        assert!(app.log_view.auto_scroll);

        terminal.draw(|f| draw(f, &mut app)).expect("draw succeeds");

        // auto_scroll should still be true — content fits, no scrollbar needed.
        assert!(
            app.log_view.auto_scroll,
            "auto_scroll should remain true when content fits"
        );

        // Verify no scrollbar glyph in the last column of the log rows.
        let buf = terminal.backend().buffer().clone();
        let width = buf.area.width;
        let log_height = app.log_view.last_log_height;
        let scrollbar_col_has_glyph = (0..log_height as u16).any(|row| {
            let cell = buf.cell((width - 1, row)).unwrap();
            !cell.symbol().trim().is_empty()
        });
        assert!(
            !scrollbar_col_has_glyph,
            "scrollbar should be hidden at bottom — no glyph expected in log scrollbar column"
        );
    }

    #[test]
    fn selection_background_does_not_extend_into_scrollbar_column() {
        let backend = ratatui::backend::TestBackend::new(30, 20);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
        let mut app = make_app();
        app.selection.active = true;
        app.selection.items = (0..30)
            .map(|i| CompletionItem {
                label: format!("item-{i}"),
                detail: String::new(),
                complete_to: String::new(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            })
            .collect();

        terminal.draw(|f| draw(f, &mut app)).expect("draw succeeds");

        let buf = terminal.backend().buffer();
        let rightmost_x = 29;
        let sel_bg = crate::theme::SelectionTheme::default()
            .bg
            .unwrap_or(ratatui::style::Color::Reset);
        let sel_sel_bg = crate::theme::SelectionTheme::default()
            .selected
            .bg
            .unwrap_or(ratatui::style::Color::Reset);
        for y in 0..20 {
            let bg = buf[(rightmost_x, y)].bg;
            assert_ne!(bg, sel_bg);
            assert_ne!(bg, sel_sel_bg);
        }
    }

    #[test]
    fn info_context_value_without_usage_shows_window_only() {
        assert_eq!(
            info::format_context_value(Some(128_000), None, None, false),
            "128k"
        );
    }

    #[test]
    fn info_context_value_with_usage_shows_ratio_and_percent() {
        assert_eq!(
            info::format_context_value(Some(128_000), Some(32_000), None, false),
            "32k / 128k (25%)"
        );
    }

    #[test]
    fn info_context_value_unknown_window_stays_unknown() {
        assert_eq!(
            info::format_context_value(None, Some(123), None, false),
            "unknown"
        );
    }

    #[test]
    fn info_context_value_shows_cached_suffix() {
        assert_eq!(
            info::format_context_value(Some(128_000), Some(32_000), Some(16_000), false),
            "32k / 128k (25%) [16k⚡]"
        );
    }

    #[test]
    fn info_context_value_cached_zero_omits_suffix() {
        assert_eq!(
            info::format_context_value(Some(128_000), Some(32_000), Some(0), false),
            "32k / 128k (25%)"
        );
    }

    #[test]
    fn info_context_value_unknown_window_with_cached() {
        assert_eq!(
            info::format_context_value(None, None, Some(4_000), false),
            "unknown [4k⚡]"
        );
    }

    #[test]
    fn info_context_value_shows_warning_on_cache_miss() {
        assert_eq!(
            info::format_context_value(Some(128_000), Some(32_000), Some(0), true),
            "32k / 128k (25%) ⚠️"
        );
    }

    #[test]
    fn info_context_value_warning_overrides_cached_suffix() {
        // Warning takes precedence over cached suffix when both are set.
        assert_eq!(
            info::format_context_value(Some(128_000), Some(64_000), Some(16_000), true),
            "64k / 128k (50%) ⚠️"
        );
    }

    #[test]
    fn info_line_renders_context_utilization_when_available() {
        let line = info::build_info_line(
            &crate::theme::InfoTheme::default(),
            "copilot",
            "gpt-4o",
            Some("medium"),
            None,
            Some(128_000),
            Some(64_000),
            None,
            false,
            200,
        );
        let text = line_text(&line);
        assert!(text.contains("context 64k / 128k (50%)"), "{text}");
    }

    #[test]
    fn info_line_omits_thinking_when_unavailable() {
        let line = info::build_info_line(
            &crate::theme::InfoTheme::default(),
            "openai",
            "gpt-4o",
            None,
            None,
            Some(128_000),
            None,
            None,
            false,
            200,
        );
        let text = line_text(&line);
        assert!(!text.contains("thinking"), "{text}");
    }

    #[test]
    fn info_line_shows_agent_when_set() {
        let line = info::build_info_line(
            &crate::theme::InfoTheme::default(),
            "copilot",
            "gpt-4o",
            None,
            Some("explorer"),
            Some(128_000),
            None,
            None,
            false,
            200,
        );
        let text = line_text(&line);
        assert!(text.contains("agent explorer"), "{text}");
    }

    #[test]
    fn info_line_omits_agent_when_none() {
        let line = info::build_info_line(
            &crate::theme::InfoTheme::default(),
            "copilot",
            "gpt-4o",
            None,
            None,
            Some(128_000),
            None,
            None,
            false,
            200,
        );
        let text = line_text(&line);
        assert!(!text.contains("agent"), "{text}");
    }

    #[test]
    fn sanitize_for_display_strips_trailing_whitespace_per_line() {
        assert_eq!(
            log::sanitize_for_display("hello   \nworld  "),
            "hello\nworld"
        );
        assert_eq!(log::sanitize_for_display("  indented   "), "  indented");
    }

    #[test]
    fn sanitize_for_display_strips_leading_and_trailing_newlines() {
        assert_eq!(log::sanitize_for_display("\n\nhello\n\n"), "hello");
        // Leading spaces on the first line are preserved.
        assert_eq!(log::sanitize_for_display("\n\n  hello\n\n"), "  hello");
    }

    #[test]
    fn sanitize_for_display_preserves_up_to_two_consecutive_newlines() {
        assert_eq!(log::sanitize_for_display("a\nb"), "a\nb");
        assert_eq!(log::sanitize_for_display("a\n\nb"), "a\n\nb");
    }

    #[test]
    fn sanitize_for_display_collapses_three_or_more_newlines_to_two() {
        assert_eq!(log::sanitize_for_display("a\n\n\nb"), "a\n\nb");
        assert_eq!(log::sanitize_for_display("a\n\n\n\n\nb"), "a\n\nb");
        assert_eq!(
            log::sanitize_for_display("a\n\n\nb\n\n\n\nc"),
            "a\n\nb\n\nc"
        );
    }

    #[test]
    fn sanitize_for_display_handles_multibyte_chars_without_panic() {
        // ─ is a 3-byte UTF-8 character; trailing-newline stripping must not
        // slice into the middle of it.
        assert_eq!(log::sanitize_for_display("─\n"), "─");
        assert_eq!(log::sanitize_for_display("\n─"), "─");
        assert_eq!(log::sanitize_for_display("hello ─\n"), "hello ─");
        assert_eq!(log::sanitize_for_display("a\n\n\n─ b"), "a\n\n─ b");
    }

    #[test]
    fn sanitize_for_display_trailing_whitespace_counts_as_blank_line() {
        // A line with only spaces between two newlines becomes an empty line;
        // three or more such separators still collapse to two newlines.
        assert_eq!(log::sanitize_for_display("a\n   \n\nb"), "a\n\nb");
        assert_eq!(log::sanitize_for_display("a\n \n \n \nb"), "a\n\nb");
    }

    #[test]
    fn tool_result_display_strips_leading_and_trailing_newlines_only() {
        let messages = vec![
            Message::tool_call("1", "bash", json!({"command": "echo hi"})),
            Message::tool_result("1", "\n\n  output line  \n\n", false),
        ];

        let lines = log::build_log_layout(
            &messages,
            false,
            80,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        // Leading/trailing newlines are stripped; leading spaces (indentation)
        // on the first content line are preserved.
        let result_lines: Vec<_> = lines
            .iter()
            .map(line_text)
            .filter(|l| {
                l.starts_with(" ╭ ")
                    || l.starts_with(" │ ")
                    || l.starts_with(" ╰ ")
                    || l.starts_with(" · ")
                    || l.starts_with(" ┆ ")
            })
            .collect();
        assert_eq!(result_lines.len(), 1, "should be exactly one result line");
        assert!(
            result_lines[0].contains("  output line"),
            "indent should be preserved: {:?}",
            result_lines[0]
        );
    }

    #[test]
    fn tool_result_display_preserves_indentation_on_first_line() {
        let messages = vec![
            Message::tool_call("1", "bash", json!({"command": "cat f"})),
            Message::tool_result("1", "    indented output", false),
        ];

        let lines = log::build_log_layout(
            &messages,
            false,
            80,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        let result_lines: Vec<_> = lines
            .iter()
            .map(line_text)
            .filter(|l| {
                l.starts_with(" ╭ ")
                    || l.starts_with(" │ ")
                    || l.starts_with(" ╰ ")
                    || l.starts_with(" · ")
                    || l.starts_with(" ┆ ")
            })
            .collect();
        assert!(!result_lines.is_empty());
        assert!(
            result_lines[0].contains("    indented output"),
            "indent stripped: {:?}",
            result_lines[0]
        );
    }

    #[test]
    fn tool_result_display_trims_trailing_newline() {
        let messages = vec![
            Message::tool_call("1", "bash", json!({"command": "uptime"})),
            Message::tool_result("1", "load: 1.0\n", false),
        ];

        let lines = log::build_log_layout(
            &messages,
            false,
            80,
            &log::ToolBodyConfig::default(),
            &crate::theme::Theme::default(),
            &crate::config::DisplayConfig::default(),
        )
        .flatten()
        .0;
        let rendered = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("· load: 1.0"), "{rendered}");
        // No extra blank line after the content.
        assert!(!rendered.contains("· load: 1.0\n│"), "{rendered}");
    }

    #[test]
    fn input_panel_scrolls_when_text_exceeds_viewport() {
        let mut app = make_app();
        // Insert 20 short lines — no wrapping, but they exceed the input
        // panel height (capped at 40% of terminal = ~9 rows in 24-row term).
        for i in 1..=20 {
            app.textarea.insert_str(format!("Line {i}\n"));
        }
        // Render into a typical terminal. Input height = min(20, 24*40%) = 9.
        render_to_plain_lines(&mut app, 80, 24);

        assert!(
            app.input_scroll > 0,
            "input_scroll should be > 0 when 20 lines exceed ~9-line viewport, got {}",
            app.input_scroll
        );
    }

    #[test]
    fn input_panel_last_line_shows_cursor_line_when_scrolled() {
        let mut app = make_app();
        for i in 1..=20 {
            app.textarea.insert_str(format!("Line {i}\n"));
        }
        let buf = render_to_buffer(&mut app, 80, 24);

        let input_rows: Vec<(u16, String)> = (0..24u16)
            .filter_map(|y| {
                let row_text: String = (0..80u16)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string();
                if row_text.contains("Line ") && !row_text.contains("💬") {
                    Some((y, row_text))
                } else {
                    None
                }
            })
            .collect();

        assert!(
            !input_rows.is_empty(),
            "expected to find input lines containing 'Line '"
        );

        let last_input_row = input_rows.last().unwrap();
        assert!(
            !last_input_row.1.contains("Line 1"),
            "last visible input row should not be 'Line 1' when scrolled down; got: {}",
            last_input_row.1
        );
        assert!(
            last_input_row.1.contains("Line ") && !last_input_row.1.contains("Line 1"),
            "last visible input row should show a scrolled-to line number (not Line 1); got: {}",
            last_input_row.1
        );
    }

    #[test]
    fn ask_user_freeform_typing_uses_ask_user_input_bg() {
        use crate::agent::types::{AskRequest, AskUserOption, AskUserResponse};
        let mut app = make_app();
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel::<AskUserResponse>();
        app.receive_ask_request(AskRequest {
            question: "What next?".to_string(),
            context: None,
            options: vec![AskUserOption {
                title: "Option A".to_string(),
                description: None,
            }],
            allow_multiple: false,
            allow_freeform: true,
            reply: reply_tx,
        });

        // Before typing: input should have ask_user bg (Rgb(50, 30, 15)).
        let buf_before = render_to_buffer(&mut app, 40, 12);
        // After typing: input should have ask_user bg.
        app.begin_ask_freeform_typing();
        app.textarea.insert_char('x');
        let buf_after = render_to_buffer(&mut app, 40, 12);

        // Find the input row — the row where 'x' appears with the ask_user
        // input background (not in the header where "next" contains 'x').
        let ask_user_bg = ratatui::style::Color::Rgb(50, 30, 15);
        let input_row = (0..12u16)
            .find(|&y| {
                (0..40u16).any(|x| {
                    buf_after[(x, y)].symbol() == "x" && buf_after[(x, y)].bg == ask_user_bg
                })
            })
            .expect("should find input row");

        // The cell background on the input row should be the ask_user bg.
        let bg_after = buf_after[(0, input_row)].bg;
        let bg_before = buf_before[(0, input_row)].bg;
        assert_eq!(
            bg_after, ask_user_bg,
            "input bg after typing should be ask_user bg (Rgb(50, 30, 15)), got {bg_after:?}"
        );
        assert_ne!(
            bg_after, bg_before,
            "input bg should change when freeform typing begins (before={bg_before:?}, after={bg_after:?})"
        );
    }

    #[test]
    fn ask_user_long_options_wrap_and_stay_visible() {
        use crate::agent::types::{AskRequest, AskUserOption, AskUserResponse};

        let mut app = make_app();
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel::<AskUserResponse>();
        let long_a = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi";
        let long_b = "one two three four five six seven eight nine ten eleven twelve";
        app.receive_ask_request(AskRequest {
            question: "Pick one".to_string(),
            context: None,
            options: vec![
                AskUserOption {
                    title: long_a.to_string(),
                    description: None,
                },
                AskUserOption {
                    title: long_b.to_string(),
                    description: None,
                },
                AskUserOption {
                    title: "Short".to_string(),
                    description: None,
                },
            ],
            allow_multiple: false,
            allow_freeform: false,
            reply: reply_tx,
        });

        // Every option must be fully visible: the panel height has to account
        // for wrapped rows, not just item count, or the tail of the first
        // option hides the remaining options entirely.
        let lines = render_to_plain_lines(&mut app, 60, 20);
        let text = lines.join("\n");
        for expected in [
            "alpha",
            "lambda mu nu xi",
            "one two three",
            "twelve",
            "Short",
        ] {
            assert!(
                text.contains(expected),
                "expected {expected:?} to be visible; screen:\n{text}"
            );
        }
        for line in &lines {
            assert!(
                line.chars().count() <= 60,
                "row exceeds terminal width: {line:?}"
            );
        }

        // Navigating to the last option keeps the marker on screen.
        app.selection_select_next();
        app.selection_select_next();
        let lines = render_to_plain_lines(&mut app, 60, 20);
        let marker_row = lines
            .iter()
            .position(|line| line.contains('▶'))
            .unwrap_or_else(|| panic!("selection marker should be visible: {lines:?}"));
        assert!(
            lines[marker_row].contains("Short"),
            "marker should be on the Short row, got {:?}",
            lines[marker_row]
        );
    }

    #[test]
    fn selection_view_keeps_selected_item_visible_with_row_budget() {
        use crate::completion::CompletionItem;

        let items: Vec<CompletionItem> = [
            "first option that is quite long and wraps over multiple rows for sure",
            "second option that is also long enough to wrap over several display rows",
            "third option wraps too and needs multiple lines to be shown completely",
        ]
        .iter()
        .map(|label| CompletionItem {
            label: (*label).to_string(),
            detail: String::new(),
            complete_to: String::new(),
            loading: false,
            error: false,
            hint: false,
            match_range: None,
        })
        .collect();

        // A budget smaller than the whole menu must still include the
        // selected item in full.
        let view = super::menu::build_selection_view(
            &crate::theme::SelectionTheme::default(),
            &items,
            2,
            0,
            40,
            4,
        );
        assert!(view.lines.len() <= 4);
        let text: String = view
            .lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("third option wraps too"),
            "selected item should be visible: {text:?}"
        );
        assert!(view.has_scrollbar());
    }

    // ── Rendering benchmark harness ───────────────────────────────────────────
    //
    // These tests are not part of the correctness suite: they measure how long
    // a full frame takes to render with the ratatui `TestBackend`. They are
    // gated behind `#[ignore]` so the normal `cargo test` run stays fast.
    //
    // Run with:
    //   cargo test --release -- --ignored --nocapture bench_render
    //
    // The goal is a cheap, dependency-free way to (a) get a baseline, (b) spot
    // a hot path, and (c) compare two git revisions to locate a regression.
    // For continuous regression tracking, a `criterion` bench that drives the
    // same `draw` entry point is preferable (see notes in the report).

    /// A single markdown-heavy assistant message: prose, a fenced code block,
    /// a table, and a nested list. These are the expensive paths in
    /// `markdown::render_with_theme`.
    fn bench_assistant_body() -> &'static str {
        r#"Here's how to solve that problem.

```rust
fn main() {
    let xs: Vec<u32> = (0..100).collect();
    let total: u32 = xs.iter().sum();
    println!("total = {total}");
}
```

Some prose with **bold**, *italic*, and `inline code`. Here is a table:

| Name | Value | Notes |
|------|-------|-------|
| alpha | 1 | first item in the table |
| beta  | 2 | second item in the table |
| gamma | 3 | third item in the table |

- first bullet point with some text
- second bullet point
  - nested bullet that should indent correctly
  - another nested bullet
- third bullet point wrapping onto multiple lines to exercise the wrapping path
"#
    }

    /// Build an app whose log contains `turns` user/assistant pairs.
    fn bench_app(turns: usize) -> App {
        let mut app = make_app();
        let body = bench_assistant_body();
        for i in 0..turns {
            app.push_notice(Message::user(format!(
                "Question number {i}: please explain the following code and give me a table."
            )));
            app.push_notice(Message::assistant(body));
        }
        app
    }

    /// Build an app whose log contains `turns` user/assistant pairs committed
    /// to session state (the durable committed history), plus nothing in the
    /// live overlay. Exercises the committed-heavy streaming path.
    fn bench_app_committed(turns: usize) -> App {
        use crate::event_log::EventLog;
        use crate::session_event::SessionEvent;
        use crate::session_state::SessionState;

        let mut app = make_app();
        let body = bench_assistant_body();
        let path =
            std::env::temp_dir().join(format!("xi-bench-committed-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut state = SessionState::from_event_log(EventLog::load(&path).expect("event log"));
        for i in 0..turns {
            state
                .append_immediate(SessionEvent::UserMessage {
                    content: format!("Question number {i}: explain this code and give a table."),
                    timestamp: (i * 2) as u64,
                })
                .expect("append user");
            state
                .append_batch(&[SessionEvent::AssistantMessage {
                    content: body.to_string(),
                    thinking: None,
                    phase: AssistantPhase::Final,
                    usage: None,
                    timestamp: (i * 2 + 1) as u64,
                }])
                .expect("append assistant");
        }
        app.session.session_state = Some(state);
        app
    }

    /// Measure three frame-cost scenarios across a sweep of terminal sizes and
    /// message counts:
    ///
    /// - `full`: a true cold rebuild (block cache emptied) — every message's
    ///   markdown + wrapping re-runs.
    /// - `stream`: the streaming path — each frame bumps the revision and
    ///   grows the tail message, so prior messages are cache hits and only the
    ///   tail re-renders.
    /// - `warm`: idle redraw with no change — the whole-log cache hits and the
    ///   markdown path is skipped entirely.
    ///
    /// Prints a table of per-frame timings; asserts nothing.
    #[test]
    #[ignore]
    fn bench_render() {
        use std::time::Instant;

        const ITERS: usize = 20;
        let sizes: [(u16, u16); 3] = [(80, 24), (120, 40), (200, 60)];

        println!("\n=== xi-agent render benchmark (TestBackend) ===");
        println!("turns | size        | full (us) | stream (us) | warm (us)");
        println!("------+-------------+-----------+-------------+----------");

        for &turns in &[20usize, 50, 200] {
            for &(w, h) in &sizes {
                // Full rebuild: clear the block cache so every message re-renders.
                let mut app = bench_app(turns);
                let backend = ratatui::backend::TestBackend::new(w, h);
                let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
                let mut full = std::time::Duration::ZERO;
                for _ in 0..ITERS {
                    app.log_view.invalidate();
                    app.log_view.block_cache.clear();
                    let t = Instant::now();
                    terminal.draw(|f| draw(f, &mut app)).unwrap();
                    full += t.elapsed();
                }

                // Streaming: grow the tail message each frame; prior messages
                // must be cache hits.
                let mut app = bench_app(turns);
                app.push_notice(Message::assistant("initial streaming response"));
                let backend = ratatui::backend::TestBackend::new(w, h);
                let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
                terminal.draw(|f| draw(f, &mut app)).unwrap(); // warm the caches
                let mut stream = std::time::Duration::ZERO;
                for _ in 0..ITERS {
                    app.session
                        .live_turn
                        .notices
                        .last_mut()
                        .unwrap()
                        .content
                        .push_str(" streaming word ");
                    let t = Instant::now();
                    terminal.draw(|f| draw(f, &mut app)).unwrap();
                    stream += t.elapsed();
                }

                // Warm: idle redraw, no change.
                let mut app = bench_app(turns);
                let backend = ratatui::backend::TestBackend::new(w, h);
                let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
                terminal.draw(|f| draw(f, &mut app)).unwrap(); // warm the caches
                let mut warm = std::time::Duration::ZERO;
                for _ in 0..ITERS {
                    let t = Instant::now();
                    terminal.draw(|f| draw(f, &mut app)).unwrap();
                    warm += t.elapsed();
                }

                let full_us = full.as_micros() as f64 / ITERS as f64;
                let stream_us = stream.as_micros() as f64 / ITERS as f64;
                let warm_us = warm.as_micros() as f64 / ITERS as f64;
                println!(
                    "{:>5} | {:>3}x{:<3}     | {:>9.1} | {:>11.1} | {:>8.1}",
                    turns, w, h, full_us, stream_us, warm_us
                );
            }
        }
        println!();
    }

    /// Same three scenarios, but with `turns` messages committed to session
    /// state (the durable history) and the streaming tail in the live overlay.
    /// This is the long-session shape the incremental rendering optimizes for:
    /// committed messages should be cache hits, so `stream`/`warm` should not
    /// scale with `turns`.
    #[test]
    #[ignore]
    fn bench_render_committed() {
        use std::time::Instant;

        const ITERS: usize = 20;
        let sizes: [(u16, u16); 3] = [(80, 24), (120, 40), (200, 60)];

        println!("\n=== xi-agent render benchmark (committed history) ===");
        println!("turns | size        | full (us) | stream (us) | warm (us)");
        println!("------+-------------+-----------+-------------+----------");

        for &turns in &[20usize, 50, 200] {
            for &(w, h) in &sizes {
                // Full rebuild: clear the block cache so every committed message
                // re-renders.
                let mut app = bench_app_committed(turns);
                let backend = ratatui::backend::TestBackend::new(w, h);
                let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
                let mut full = std::time::Duration::ZERO;
                for _ in 0..ITERS {
                    app.log_view.invalidate();
                    app.log_view.block_cache.clear();
                    let t = Instant::now();
                    terminal.draw(|f| draw(f, &mut app)).unwrap();
                    full += t.elapsed();
                }

                // Streaming: grow the overlay assistant each frame; committed
                // messages must be cache hits (generation-keyed, no re-hash).
                let mut app = bench_app_committed(turns);
                app.session.live_turn.assistant_content = "initial".to_string();
                let backend = ratatui::backend::TestBackend::new(w, h);
                let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
                terminal.draw(|f| draw(f, &mut app)).unwrap(); // warm the caches
                let mut stream = std::time::Duration::ZERO;
                for _ in 0..ITERS {
                    app.session
                        .live_turn
                        .assistant_content
                        .push_str(" streaming word ");
                    let t = Instant::now();
                    terminal.draw(|f| draw(f, &mut app)).unwrap();
                    stream += t.elapsed();
                }

                // Warm: idle redraw, no change.
                let mut app = bench_app_committed(turns);
                let backend = ratatui::backend::TestBackend::new(w, h);
                let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
                terminal.draw(|f| draw(f, &mut app)).unwrap(); // warm the caches
                let mut warm = std::time::Duration::ZERO;
                for _ in 0..ITERS {
                    let t = Instant::now();
                    terminal.draw(|f| draw(f, &mut app)).unwrap();
                    warm += t.elapsed();
                }

                let full_us = full.as_micros() as f64 / ITERS as f64;
                let stream_us = stream.as_micros() as f64 / ITERS as f64;
                let warm_us = warm.as_micros() as f64 / ITERS as f64;
                println!(
                    "{:>5} | {:>3}x{:<3}     | {:>9.1} | {:>11.1} | {:>8.1}",
                    turns, w, h, full_us, stream_us, warm_us
                );
            }
        }
        println!();
    }

    #[test]
    fn context_prompt_wraps_and_shows_unavailable_state() {
        let lines = context_prompt_lines(Some("abcd\nefghij"), 4);
        assert_eq!(
            lines.iter().map(line_text).collect::<Vec<_>>(),
            ["abcd", "efgh", "ij"]
        );

        let unavailable = context_prompt_lines(None, 20);
        assert_eq!(
            line_text(&unavailable[0]),
            "System prompt is not loaded yet."
        );
        assert_eq!(context_view_max_scroll(6, 4), 2);
        assert_eq!(context_view_max_scroll(2, 4), 0);
    }

    #[test]
    fn inventory_marks_hidden_skills_as_available() {
        let mut app = make_app();
        app.loaded_skills.push(crate::skills::SkillMeta {
            name: "xi-config-hooks".to_string(),
            scope: crate::skills::SkillScope::Standard,
            description: "Hook guide".to_string(),
            hidden: true,
            path: std::path::PathBuf::from("__embedded__/xi-config-hooks/SKILL.md"),
            base_dir: std::path::PathBuf::from("__embedded__/xi-config-hooks"),
            embedded_body: Some("# Hooks".to_string()),
        });

        let lines = inventory_lines(&app, 120);
        let rendered = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");

        assert!(rendered.contains("HIDDEN"));
        assert!(rendered.contains("xi-config-hooks"));
        assert!(rendered.contains("(hidden, but available)"));
    }

    #[test]
    fn context_reader_replaces_transcript_and_restores_chat_viewport_and_draft() {
        let mut app = make_app();
        app.agent_config.system_prompt =
            Some("Available tools:\n- bash: run commands\n# AGENTS.md\nskill: plan".into());
        app.textarea.insert_str("draft stays");
        app.log_view.log_scroll = 5;
        app.log_view.auto_scroll = false;
        app.push_notice(Message::assistant("transcript-only"));
        app.open_context_view();

        let buffer = render_to_buffer(&mut app, 60, 14);
        let lines = buffer_to_plain_lines(&buffer, 60, 14).join("\n");
        assert!(lines.contains("System prompt"));
        assert!(lines.contains("Available tools:"));
        assert!(lines.contains("# AGENTS.md"));
        assert!(lines.contains("skill: plan"));
        assert!(!lines.contains("transcript-only"));

        app.close_context_view();
        assert_eq!(app.log_view.log_scroll, 5);
        assert!(!app.log_view.auto_scroll);
        assert_eq!(app.textarea.lines().join("\n"), "draft stays");
    }
}
