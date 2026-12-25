use std::sync::Arc;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui_textarea::CursorMove;

use crate::{
    agent::types::CancelLevel,
    app::{App, InputMode, SelectionResult, StreamingStatus},
    commands::CommandAction,
    config::XiConfig,
    keybindings::{self, KeyBindingId},
    llm::{LlmProvider, Message},
    provider::{ThinkingSupport, thinking_support_for_instance},
    provider_instance::{AuthMode, BackendPreset, EndpointBehavior, ProviderInstance},
    provider_manager::{PendingProviderSetup, ProviderSetupStep},
    provider_setup::resolve_default_provider_instance,
    thinking::ThinkingLevel,
};

// ── Result types ─────────────────────────────────────────────────────────────

pub(crate) enum RunResult {
    Quit,
    Suspend,
    RefreshScreen,
    RebuildProvider,
    ReloadContext,
    /// Start a fresh session: clear session state, reset the file tracker,
    /// and reload skills/tools/system-prompt.
    NewSession,
    ChangeModel {
        name: String,
        prompt_thinking_selection: bool,
    },
    ChangeProvider(String),
    AddProvider(ProviderInstance),
    UpdateProvider {
        original_id: Option<String>,
        instance: ProviderInstance,
    },
    RemoveProvider(String),
    ChangeThinking(ThinkingLevel),
    /// Switch to (or stay on) a specific provider instance with optional new base URL and API key.
    ConfigureProvider {
        instance: ProviderInstance,
        url: Option<String>,
        api_key: Option<String>,
    },
    /// Terminate the process in response to an OS signal, passing the exit code.
    /// Used for clean shutdown on SIGTERM / SIGINT / SIGHUP / SIGQUIT.
    #[cfg(unix)]
    Terminate(i32),
    /// Re-exec the running binary and resume the active session, requested by
    /// the `restart_host` tool.
    #[cfg(all(feature = "restart", unix))]
    Restart,
}

pub(crate) enum KeyDispatch {
    NotHandled,
    Continue,
    Return(RunResult),
}

// ── Windows-only paste heuristic ─────────────────────────────────────────────

/// Timing threshold (milliseconds) used to distinguish paste-injected Enter
/// events from real Enter keypresses on Windows terminals that don't support
/// bracketed paste.  Paste events arrive in sub-millisecond bursts while human
/// typing always has gaps >20 ms.
///
/// Set to `Some(10)` to enable the heuristic, or `None` to disable it.
/// `ENABLE_VIRTUAL_TERMINAL_INPUT` has no effect on crossterm's Windows event
/// source because it uses `ReadConsoleInputW` (raw INPUT_RECORDs), not
/// `ReadFile`/`ReadConsole` (VT sequences).  The timing heuristic is therefore
/// the correct fallback for terminals that deliver paste as individual key events.
#[cfg(windows)]
const PASTE_ENTER_THRESHOLD_MS: Option<u128> = Some(10);

// ── Helper functions ──────────────────────────────────────────────────────────

pub(crate) fn normalize_paste_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn provider_setup_requires_endpoint(instance: &ProviderInstance) -> bool {
    matches!(
        instance.backend_preset.def().endpoint_behavior,
        EndpointBehavior::UserSupplied
    )
}

pub(crate) fn provider_setup_requires_api_key(instance: &ProviderInstance) -> bool {
    instance.backend_preset.def().auth_mode == AuthMode::ApiKey
}

fn enter_provider_endpoint_input(app: &mut App, _instance: &ProviderInstance) {
    app.enter_provider_endpoint_input_mode();
}

fn resolve_current_run_instance(app: &App, config: &XiConfig) -> ProviderInstance {
    config
        .resolve_provider(&app.provider.current_instance.id)
        .unwrap_or_else(|| resolve_default_provider_instance(config))
}

fn thinking_supported_for_current_provider(app: &App, config: &XiConfig) -> bool {
    config
        .resolve_provider(&app.provider.current_instance.id)
        .map(|inst| {
            thinking_support_for_instance(&inst, &app.provider.current_model)
                == ThinkingSupport::Applied
        })
        .unwrap_or(false)
}

fn should_insert_markdown_code_fence(textarea: &ratatui_textarea::TextArea<'_>) -> bool {
    let cursor = textarea.cursor();
    let row = cursor.0;
    let col = cursor.1;
    let Some(line) = textarea.lines().get(row) else {
        return false;
    };
    let prefix: String = line.chars().take(col).collect();
    prefix.ends_with("```")
        && prefix
            .chars()
            .nth_back(3)
            .is_none_or(|character| character != '`')
}

/// True when the fence ending at the cursor follows visible text on its line, so
/// it has to be moved onto a line of its own to form a proper block.
fn markdown_code_fence_needs_leading_newline(textarea: &ratatui_textarea::TextArea<'_>) -> bool {
    let cursor = textarea.cursor();
    let Some(line) = textarea.lines().get(cursor.0) else {
        return false;
    };
    let before_fence = cursor.1.saturating_sub(3);
    line.chars()
        .take(before_fence)
        .any(|character| !character.is_whitespace())
}

/// Remove whitespace immediately before the cursor on its line.
fn trim_trailing_whitespace(textarea: &mut ratatui_textarea::TextArea<'_>) {
    let cursor = textarea.cursor();
    let Some(line) = textarea.lines().get(cursor.0) else {
        return;
    };
    let prefix: String = line.chars().take(cursor.1).collect();
    let trailing = prefix
        .chars()
        .rev()
        .take_while(|character| character.is_whitespace())
        .count();
    for _ in 0..trailing {
        textarea.move_cursor(CursorMove::Back);
    }
    textarea.delete_str(trailing);
}

fn insert_markdown_code_fence(textarea: &mut ratatui_textarea::TextArea<'_>) {
    // The third backtick is already in the buffer. Step back over it so the
    // typed fence becomes the closing fence, then insert the opening fence in
    // front of it — preceded by a newline only when it would otherwise share a
    // line with text, which would stop it from opening a code block.
    let leading_newline = markdown_code_fence_needs_leading_newline(textarea);
    for _ in 0..3 {
        textarea.move_cursor(CursorMove::Back);
    }
    if leading_newline {
        trim_trailing_whitespace(textarea);
    }
    textarea.insert_str(if leading_newline {
        "\n```\n\n"
    } else {
        "```\n\n"
    });
    // Leave the cursor on the blank line between the opening and closing fences.
    textarea.move_cursor(CursorMove::Back);
}

pub(crate) fn cancel_ask_freeform_if_off_sentinel(app: &mut App) {
    if app.ask_user_freeform_mode() {
        let on_sentinel = app
            .selection
            .items
            .get(app.selection.selected)
            .map(|i| i.complete_to == "/ask_user_freeform")
            .unwrap_or(false);
        if !on_sentinel {
            app.cancel_ask_freeform_typing();
        }
    }
}

pub(crate) fn apply_paste(
    app: &mut App,
    provider: &Arc<dyn LlmProvider + Send + Sync>,
    text: &str,
) {
    let normalized = normalize_paste_text(text);
    if app.selection.active {
        app.exit_selection_mode();
    }
    if app.input_mode == InputMode::Shell {
        app.shell.textarea.insert_str(normalized);
    } else {
        app.textarea.insert_str(normalized);
        app.update_completions();
        if app.should_fetch_models() {
            app.start_model_fetch(provider);
        }
    }
}

// ── Key dispatch ──────────────────────────────────────────────────────────────

pub(crate) fn handle_key_event(
    app: &mut App,
    provider: &Arc<dyn LlmProvider + Send + Sync>,
    config: &XiConfig,
    key: KeyEvent,
    #[cfg(windows)] last_key_at: &mut Option<std::time::Instant>,
) -> Option<RunResult> {
    // On Windows with keyboard enhancement flags enabled,
    // Crossterm can emit both Press and Release key events.
    // Ignore Release so one shortcut maps to one action.
    if key.kind == KeyEventKind::Release {
        return None;
    }

    // Record the time of every non-Enter key press so we
    // can detect paste-injected Enter events below.
    #[cfg(windows)]
    if key.code != KeyCode::Enter {
        *last_key_at = Some(std::time::Instant::now());
    }

    match handle_global_key_shortcuts(
        app,
        provider,
        key,
        #[cfg(windows)]
        last_key_at,
    ) {
        KeyDispatch::NotHandled => {}
        KeyDispatch::Continue => return None,
        KeyDispatch::Return(result) => return Some(result),
    }

    if app.context_view.active {
        return match handle_context_view_key(app, key) {
            KeyDispatch::NotHandled | KeyDispatch::Continue => None,
            KeyDispatch::Return(result) => Some(result),
        };
    }

    #[cfg(unix)]
    if app.sudo.password_entry {
        match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => app.submit_sudo_password(),
            KeyCode::Esc => app.deny_sudo_password(),
            _ => {
                app.textarea.input(Event::Key(key));
            }
        }
        return None;
    }

    if app.input_mode == InputMode::Shell {
        return match handle_shell_mode_key(
            app,
            key,
            #[cfg(windows)]
            last_key_at.as_ref(),
        ) {
            KeyDispatch::NotHandled | KeyDispatch::Continue => None,
            KeyDispatch::Return(result) => Some(result),
        };
    }

    if app.selection.active {
        return match handle_selection_mode_key(app, config, key) {
            KeyDispatch::NotHandled | KeyDispatch::Continue => None,
            KeyDispatch::Return(result) => Some(result),
        };
    }

    match handle_chat_mode_key(
        app,
        provider,
        config,
        key,
        #[cfg(windows)]
        last_key_at.as_ref(),
    ) {
        KeyDispatch::NotHandled | KeyDispatch::Continue => None,
        KeyDispatch::Return(result) => Some(result),
    }
}

fn handle_global_key_shortcuts(
    app: &mut App,
    _provider: &Arc<dyn LlmProvider + Send + Sync>,
    key: KeyEvent,
    #[cfg(windows)] _last_key_at: &mut Option<std::time::Instant>,
) -> KeyDispatch {
    if keybindings::matches(KeyBindingId::ToggleContextView, key) {
        app.toggle_context_view();
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::ToggleInventoryView, key) {
        if app.context_view.active
            && app.context_view.kind == crate::context_view_state::ContextViewKind::Inventory
        {
            app.close_context_view();
        } else {
            app.open_inventory_view();
        }
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::ShowHelp, key) {
        if app.selection.kind == Some(crate::selection_state::SelectionKind::KeybindingHelp) {
            app.exit_selection_mode();
        } else {
            app.enter_keybinding_help_mode();
        }
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::RefreshScreen, key) {
        return KeyDispatch::Return(RunResult::RefreshScreen);
    }

    if keybindings::matches(KeyBindingId::Abort, key) {
        // Ctrl-C: staged abort when agent is running, status hint when idle.
        if app.streaming() {
            match app.runtime.abort_stage {
                CancelLevel::None => {
                    app.request_soft_stop();
                }
                CancelLevel::SoftStop => {
                    app.request_hard_abort();
                }
                CancelLevel::HardAbort | CancelLevel::ForceKill => {
                    app.request_force_kill();
                }
            }
            return KeyDispatch::Continue;
        }

        // Idle — show context-dependent status.
        if app.input_mode == InputMode::Shell {
            app.push_notice(Message::assistant(
                "[Ctrl-C is for aborting the agent loop. Press Ctrl-D to exit shell mode]"
                    .to_string(),
            ));
        } else if app.selection.active
            || app.login.active
            || app.provider.setup_step != ProviderSetupStep::Idle
        {
            app.push_notice(Message::assistant(
                "[Ctrl-C is for aborting the agent loop. Press Esc to go back]".to_string(),
            ));
        } else {
            app.push_notice(Message::assistant(
                "[No agent loop running. Press Ctrl-D or type /quit to exit]".to_string(),
            ));
        }
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::Suspend, key) {
        if app.streaming() {
            app.push_notice(Message::assistant(
                "[Cannot suspend while the agent loop is running]".to_string(),
            ));
        } else if app.runtime.pending_shell_handle.is_some() {
            app.push_notice(Message::assistant(
                "[Cannot suspend while a local shell command is running]".to_string(),
            ));
        } else if app.runtime.pending_finalize {
            app.push_notice(Message::assistant(
                "[Cannot suspend while a submission is being finalised]".to_string(),
            ));
        } else if app.login.refresh_in_progress {
            app.push_notice(Message::assistant(
                "[Cannot suspend while authentication refresh is running]".to_string(),
            ));
        } else if !app.ui_is_suspend_idle() {
            app.push_notice(Message::assistant(
                "[Cannot suspend unless the UI is idle]".to_string(),
            ));
        } else {
            return KeyDispatch::Return(RunResult::Suspend);
        }
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::EndInput, key) {
        // Ctrl-D: delete-next-char when input is non-empty; quit/exit when empty.
        if app.input_mode == InputMode::Shell {
            if app.shell_input_is_empty() {
                app.exit_shell_mode();
            } else {
                app.shell.textarea.delete_next_char();
            }
            return KeyDispatch::Continue;
        }

        let input_is_empty = app
            .textarea
            .lines()
            .iter()
            .all(|line| line.trim().is_empty());

        if input_is_empty && !app.streaming() {
            return KeyDispatch::Return(RunResult::Quit);
        }

        if app.streaming() {
            let now = std::time::Instant::now();
            match app.runtime.ctrl_d_last_press {
                Some(last) if now.duration_since(last) < std::time::Duration::from_secs(2) => {
                    // Second press within timeout — request graceful quit + abort.
                    app.request_hard_abort();
                    if app.runtime.is_running() {
                        app.runtime.pending_graceful_quit = true;
                        app.agent_turn.set_status(Some(StreamingStatus::Message(
                            "[Aborting current tool; waiting before exit]".to_string(),
                        )));
                        return KeyDispatch::Continue;
                    }
                    return KeyDispatch::Return(RunResult::Quit);
                }
                _ => {
                    // First press — show warning.
                    app.runtime.ctrl_d_last_press = Some(now);
                    app.push_notice(Message::assistant(
                        "[Agent is working. Press Ctrl-D again to quit and abort the agent loop]"
                            .to_string(),
                    ));
                    return KeyDispatch::Continue;
                }
            }
        }

        // Input is non-empty — delete forward (readline-style delete-char).
        if app.selection.active && !app.ask_user_freeform_mode() {
            // Selection filter: cursor is always at end, forward delete is a no-op.
        } else if app.login.active {
            // No editable text in login mode.
        } else {
            app.textarea.delete_next_char();
            app.update_completions();
            if app.ask_user_freeform_mode() && app.textarea.lines().iter().all(|l| l.is_empty()) {
                app.cancel_ask_freeform_typing();
            }
        }
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::ToggleInfo, key)
        || keybindings::matches(KeyBindingId::ToggleInfoAlt, key)
    {
        app.toggle_info();
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::CopyLastAssistantResponse, key) {
        app.copy_last_assistant_response();
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::ToggleFullOutput, key) {
        app.log_view.toggle_full_output();
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::ResumeLatestSession, key) && !app.selection.active {
        app.resume_latest_for_current_cwd();
        return KeyDispatch::Continue;
    }

    KeyDispatch::NotHandled
}

fn handle_shell_mode_key(
    app: &mut App,
    key: KeyEvent,
    #[cfg(windows)] last_key_at: Option<&std::time::Instant>,
) -> KeyDispatch {
    if keybindings::matches(KeyBindingId::CycleShell, key) {
        app.cycle_shell();
        return KeyDispatch::Continue;
    }

    match key.code {
        KeyCode::Esc => app.exit_shell_mode(),
        KeyCode::Backspace if app.shell_input_is_empty() => app.exit_shell_mode(),
        KeyCode::Enter if key.modifiers.is_empty() => {
            #[cfg(windows)]
            if let (Some(threshold), Some(t)) = (PASTE_ENTER_THRESHOLD_MS, last_key_at)
                && t.elapsed().as_millis() < threshold
            {
                app.shell.textarea.insert_newline();
                return KeyDispatch::Continue;
            }
            app.submit_shell_command();
        }
        _ => {
            app.shell.textarea.input(Event::Key(key));
        }
    }

    KeyDispatch::Continue
}

fn handle_selection_mode_key(app: &mut App, config: &XiConfig, key: KeyEvent) -> KeyDispatch {
    match key.code {
        KeyCode::Up => {
            if key.modifiers.contains(KeyModifiers::ALT) {
                app.navigate_queue_up();
                return KeyDispatch::Continue;
            }
            app.selection_select_prev();
            cancel_ask_freeform_if_off_sentinel(app);
        }
        KeyCode::Down => {
            if key.modifiers.contains(KeyModifiers::ALT) {
                app.navigate_queue_down();
                return KeyDispatch::Continue;
            }
            app.selection_select_next();
            cancel_ask_freeform_if_off_sentinel(app);
        }
        KeyCode::PageDown => app.selection_page_down(),
        KeyCode::PageUp => app.selection_page_up(),
        KeyCode::Backspace => {
            if app.ask_user_freeform_mode() {
                app.textarea.delete_char();
                if app.textarea.lines().iter().all(|l| l.is_empty()) {
                    app.cancel_ask_freeform_typing();
                }
            } else {
                app.selection_backspace();
            }
        }
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            if app.pending_ask_allows_freeform() {
                app.begin_ask_freeform_typing();
                app.textarea.insert_char(c);
                if c == '`' && should_insert_markdown_code_fence(&app.textarea) {
                    insert_markdown_code_fence(&mut app.textarea);
                }
            } else {
                app.selection_add_char(c);
            }
        }
        KeyCode::Char('e')
            if keybindings::matches(KeyBindingId::EditProvider, key)
                && !key.modifiers.contains(KeyModifiers::ALT)
                && app.in_provider_selection_mode() =>
        {
            if let Some(id) = app.selected_provider_id()
                && let Some(instance) = config.find_provider(id)
                && instance.backend_preset.def().backend_class
                    == crate::provider_instance::BackendClass::UserSuppliedService
            {
                app.enter_provider_edit_mode(instance);
            }
        }
        KeyCode::Char('r')
            if keybindings::matches(KeyBindingId::RemoveProvider, key)
                && !key.modifiers.contains(KeyModifiers::ALT)
                && app.in_provider_selection_mode() =>
        {
            if let Some(id) = app.selected_provider_id()
                && let Some(instance) = config.find_provider(id)
                && instance.backend_preset.def().backend_class
                    == crate::provider_instance::BackendClass::UserSuppliedService
            {
                app.enter_provider_removal_confirmation_mode(instance);
            }
        }
        KeyCode::Enter if key.modifiers.is_empty() => {
            return handle_selection_enter(app);
        }
        KeyCode::Tab
            if app.selection.kind == Some(crate::selection_state::SelectionKind::AskUser) =>
        {
            if let Some(item) = app.selection.items.get(app.selection.selected) {
                if item.complete_to == "/ask_user_freeform" {
                    app.enter_ask_freeform_mode();
                } else {
                    let label = item.label.clone();
                    app.begin_ask_freeform_typing();
                    app.textarea.insert_str(label);
                }
            }
        }
        KeyCode::Esc => {
            if app.has_pending_ask() {
                app.cancel_pending_ask();
            } else if matches!(
                app.selection.kind,
                Some(
                    crate::selection_state::SelectionKind::Model
                        | crate::selection_state::SelectionKind::Thinking
                        | crate::selection_state::SelectionKind::KeybindingHelp
                )
            ) {
                app.exit_selection_mode();
            } else if app.in_slash_mode() {
                app.reset_textarea();
            } else if app.streaming() {
                // Esc no longer aborts the agent loop — use Ctrl-C for that.
                app.push_notice(Message::assistant(
                    "[Use Ctrl-C to abort the agent loop]".to_string(),
                ));
            } else {
                if app.in_provider_removal_confirmation_mode() {
                    app.clear_pending_provider_removal();
                }
                app.exit_selection_mode();
            }
        }
        _ => {}
    }

    KeyDispatch::Continue
}

fn handle_selection_enter(app: &mut App) -> KeyDispatch {
    match app.apply_selection() {
        Some(SelectionResult::Model(m)) => KeyDispatch::Return(RunResult::ChangeModel {
            name: m,
            prompt_thinking_selection: true,
        }),
        Some(SelectionResult::Thinking(level)) => {
            KeyDispatch::Return(RunResult::ChangeThinking(level))
        }
        Some(SelectionResult::Agent(name)) => {
            let cwd = app.session.current_cwd.clone();
            app.switch_agent(&name, &cwd);
            app.push_notice(Message::assistant(format!("[agent: {name}]")));
            KeyDispatch::Continue
        }
        Some(SelectionResult::Provider(p)) => KeyDispatch::Return(RunResult::ChangeProvider(p)),
        Some(SelectionResult::CancelProviderRemoval) => {
            app.clear_pending_provider_removal();
            KeyDispatch::Continue
        }
        Some(SelectionResult::RemoveProvider(id)) => {
            KeyDispatch::Return(RunResult::RemoveProvider(id))
        }
        Some(SelectionResult::ProviderApiType(api_type)) => {
            app.set_pending_provider_api_type(api_type);
            if let Some(instance) = app.pending_provider_instance() {
                if provider_setup_requires_endpoint(&instance) {
                    enter_provider_endpoint_input(app, &instance);
                } else if provider_setup_requires_api_key(&instance) {
                    app.enter_provider_api_key_input_mode();
                } else {
                    app.enter_provider_name_input_mode();
                }
            }
            KeyDispatch::Continue
        }
        Some(SelectionResult::LoginProvider(p)) => {
            if p.is_empty() {
                // Login menu was already opened by the caller (e.g. from /provider).
            } else {
                let preset = BackendPreset::from_id(&p);
                match preset.as_ref().map(|pr| pr.def().auth_mode) {
                    Some(AuthMode::OAuthLogin) => {
                        app.start_login(&p);
                    }
                    _ => {
                        // Non-OAuth providers: start the add-provider flow.
                        if let Some(preset) = preset {
                            let instance = ProviderInstance::new(p.clone(), preset.clone());
                            app.provider.pending_setup =
                                Some(PendingProviderSetup::from_instance(&instance));
                            if preset.def().user_selects_api {
                                app.enter_provider_api_type_selection_mode(&preset);
                            } else if provider_setup_requires_endpoint(&instance) {
                                enter_provider_endpoint_input(app, &instance);
                            } else if provider_setup_requires_api_key(&instance) {
                                app.enter_provider_api_key_input_mode();
                            } else {
                                app.enter_provider_name_input_mode();
                            }
                        }
                    }
                }
            }
            KeyDispatch::Continue
        }
        Some(SelectionResult::ResumeSession(id)) => {
            app.resume_session_by_id(&id);
            KeyDispatch::Continue
        }
        Some(SelectionResult::AskOption(answer)) => {
            app.select_pending_ask_option(answer);
            KeyDispatch::Continue
        }
        #[cfg(unix)]
        Some(SelectionResult::SudoApproval(mode)) => {
            app.apply_sudo_approval(mode);
            KeyDispatch::Continue
        }
        Some(SelectionResult::AskFreeform) => {
            if app.ask_user_freeform_mode() {
                app.submit_pending_ask_answer();
            } else {
                app.enter_ask_freeform_mode();
            }
            KeyDispatch::Continue
        }
        Some(SelectionResult::LoginAction(action)) => {
            app.apply_login_action(action);
            KeyDispatch::Continue
        }
        None => KeyDispatch::Continue,
    }
}

fn handle_context_view_key(app: &mut App, key: KeyEvent) -> KeyDispatch {
    match key.code {
        KeyCode::Esc => app.close_context_view(),
        KeyCode::Up => app.context_view.scroll_up(1),
        KeyCode::Down => app.context_view.scroll_down(1, app.context_view.max_scroll),
        KeyCode::PageUp => app
            .context_view
            .scroll_up(app.log_view.last_log_height.saturating_sub(1).max(1)),
        KeyCode::PageDown => app.context_view.scroll_down(
            app.log_view.last_log_height.saturating_sub(1).max(1),
            app.context_view.max_scroll,
        ),
        KeyCode::Home => app.context_view.jump_to_start(),
        KeyCode::End => {
            let max_scroll = app.context_view.max_scroll;
            app.context_view.jump_to_end(max_scroll);
        }
        _ => {}
    }
    KeyDispatch::Continue
}

fn handle_chat_mode_key(
    app: &mut App,
    provider: &Arc<dyn LlmProvider + Send + Sync>,
    config: &XiConfig,
    key: KeyEvent,
    #[cfg(windows)] last_key_at: Option<&std::time::Instant>,
) -> KeyDispatch {
    if key.code == KeyCode::Esc {
        app.handle_escape_in_chat_mode();
        return KeyDispatch::Continue;
    }

    if app.login.active {
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            app.enter_login_action_menu();
        }
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::Undo, key) {
        if app.textarea.undo() {
            app.update_completions();
        }
        return KeyDispatch::Continue;
    }

    if keybindings::matches(KeyBindingId::EnterShellMode, key) {
        let chat_input_is_empty = app
            .textarea
            .lines()
            .iter()
            .all(|line| line.trim().is_empty());
        if chat_input_is_empty {
            app.enter_shell_mode();
            return KeyDispatch::Continue;
        }
    }

    match key.code {
        KeyCode::PageUp => app.scroll_up(),
        KeyCode::PageDown => app.scroll_down(),
        KeyCode::Up => {
            if key.modifiers.contains(KeyModifiers::ALT) {
                app.navigate_queue_up();
                return KeyDispatch::Continue;
            }
            if !app.completion.completions.is_empty() {
                app.completion_select_prev();
            } else {
                app.textarea.input(Event::Key(key));
            }
        }
        KeyCode::Down => {
            if key.modifiers.contains(KeyModifiers::ALT) {
                app.navigate_queue_down();
                return KeyDispatch::Continue;
            }
            if !app.completion.completions.is_empty() {
                app.completion_select_next();
            } else {
                app.textarea.input(Event::Key(key));
            }
        }
        KeyCode::Tab => {
            if !app.completion.completions.is_empty() {
                app.apply_completion();
            }
        }
        KeyCode::BackTab => {
            if !app.completion.completions.is_empty() {
                app.apply_completion_path_only();
            }
        }
        KeyCode::Enter if key.modifiers.is_empty() => {
            #[cfg(windows)]
            if let (Some(threshold), Some(t)) = (PASTE_ENTER_THRESHOLD_MS, last_key_at)
                && t.elapsed().as_millis() < threshold
            {
                app.textarea.insert_newline();
                app.update_completions();
                return KeyDispatch::Continue;
            }

            return handle_chat_submit(app, provider, config);
        }
        KeyCode::Enter if key.modifiers == KeyModifiers::SHIFT => {
            app.textarea.insert_newline();
            app.update_completions();
        }
        _ => {
            let typed_backtick = key.code == KeyCode::Char('`')
                && !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT);
            app.textarea.input(Event::Key(key));
            if typed_backtick && should_insert_markdown_code_fence(&app.textarea) {
                insert_markdown_code_fence(&mut app.textarea);
            }
            if app.ipc_owner.is_some() {
                let status = if app.streaming() {
                    "IPC control active — submitting will take control and steer the agent"
                } else {
                    "IPC control active — submitting will take control and start a user turn"
                };
                app.agent_turn
                    .set_status(Some(StreamingStatus::Message(status.to_string())));
            }
            app.update_completions();
            if app.should_fetch_models() {
                app.start_model_fetch(provider);
            }
        }
    }

    KeyDispatch::Continue
}

fn handle_chat_submit(
    app: &mut App,
    provider: &Arc<dyn LlmProvider + Send + Sync>,
    config: &XiConfig,
) -> KeyDispatch {
    if app.streaming() && app.runtime.abort_stage >= CancelLevel::HardAbort {
        app.show_abort_pending_notice();
        return KeyDispatch::Continue;
    }

    app.take_ipc_control_for_user();
    match app.provider.setup_step.clone() {
        ProviderSetupStep::Endpoint => {
            // Determine whether this is the two-step URL→token flow (e.g. OpenWebUI)
            // or a single-step URL entry (e.g. Ollama, generic endpoint).
            let needs_api_key = app
                .pending_provider_instance()
                .as_ref()
                .map(provider_setup_requires_api_key)
                .unwrap_or(false);

            let is_two_step = needs_api_key
                && app
                    .pending_provider_instance()
                    .as_ref()
                    .map(|i| {
                        matches!(
                            i.backend_preset.def().endpoint_behavior,
                            crate::provider_instance::EndpointBehavior::UserSupplied
                        )
                    })
                    .unwrap_or(false);

            if is_two_step {
                // Submit URL and transition to ApiKey step (carries pending_url).
                app.submit_open_webui_url_input();
                return KeyDispatch::Continue;
            }

            // Single-step: for Ollama use the Ollama-specific normalizer, otherwise generic.
            let url_opt = {
                let instance_opt = app.pending_provider_instance();
                let is_ollama = instance_opt
                    .as_ref()
                    .map(|i| i.backend_preset == crate::BackendPreset::Ollama)
                    .unwrap_or(false);
                if is_ollama {
                    app.take_ollama_endpoint_input()
                } else {
                    app.submit_pending_provider_base_url()
                }
            };

            if let Some(url) = url_opt {
                if let Some(setup) = app.provider.pending_setup.as_mut() {
                    setup.base_url = Some(url);
                }
                app.enter_provider_name_input_mode();
            }
            return KeyDispatch::Continue;
        }

        ProviderSetupStep::ApiKey { .. } => {
            if let Some((url, token)) = app.take_open_webui_token_input() {
                if app.pending_provider_setup_is_edit() {
                    // Store URL+token in pending setup and proceed to name step
                    // so the user can rename the instance.
                    if let Some(setup) = app.provider.pending_setup.as_mut() {
                        setup.base_url = Some(url);
                        setup.api_key = Some(token);
                    }
                    app.enter_provider_name_input_mode();
                } else {
                    let instance = app
                        .pending_provider_instance()
                        .unwrap_or_else(|| resolve_current_run_instance(app, config));
                    return KeyDispatch::Return(RunResult::ConfigureProvider {
                        instance,
                        url: Some(url),
                        api_key: Some(token),
                    });
                }
                return KeyDispatch::Continue;
            }
            // Generic ApiKey step (edit flow without two-step URL→token).
            if app.submit_pending_provider_api_key().is_some() {
                app.enter_provider_name_input_mode();
            }
            return KeyDispatch::Continue;
        }

        ProviderSetupStep::Name => {
            let was_edit = app.pending_provider_setup_is_edit();
            let original_id = app.pending_provider_original_id().map(ToOwned::to_owned);
            let effective = config.resolve_effective_providers();
            if app.submit_provider_name_input(&effective).is_some()
                && let Some(instance) = app.finish_pending_provider_setup()
            {
                if was_edit {
                    return KeyDispatch::Return(RunResult::UpdateProvider {
                        original_id,
                        instance,
                    });
                }
                return KeyDispatch::Return(RunResult::AddProvider(instance));
            }
            return KeyDispatch::Continue;
        }

        ProviderSetupStep::Idle => {}
    }

    if app.has_pending_ask() {
        app.submit_pending_ask_answer();
        return KeyDispatch::Continue;
    }

    if app.in_slash_mode() {
        return handle_slash_submit(app, provider, config);
    }

    if app.runtime.queue_selection.is_some() {
        app.submit_selected_queue_item(provider);
        return KeyDispatch::Continue;
    }

    if app.is_stepping() {
        // Commit the branch: create a new session from the kept events and
        // the (possibly edited) message, then submit normally.
        if app.commit_step_branch().is_some() {
            app.submit(provider);
        }
        return KeyDispatch::Continue;
    }

    if app.streaming() {
        let _ = app.enqueue_steering_from_input();
    } else {
        app.submit_chat_message(provider);
    }
    KeyDispatch::Continue
}

fn handle_slash_submit(
    app: &mut App,
    provider: &Arc<dyn LlmProvider + Send + Sync>,
    config: &XiConfig,
) -> KeyDispatch {
    let input = app.slash_submit_text().unwrap_or_default();
    app.reset_textarea();

    match crate::commands::parse(&input) {
        Some(CommandAction::Context) => app.open_context_view(),
        Some(CommandAction::New) => return KeyDispatch::Return(RunResult::NewSession),
        Some(CommandAction::Export(path)) => app.export_session_html(path.as_deref()),
        Some(CommandAction::Reload) => return KeyDispatch::Return(RunResult::ReloadContext),
        Some(CommandAction::Quit) => return KeyDispatch::Return(RunResult::Quit),
        Some(CommandAction::Model(name)) => {
            return KeyDispatch::Return(RunResult::ChangeModel {
                name,
                prompt_thinking_selection: true,
            });
        }
        Some(CommandAction::ModelNoArg) => {
            app.enter_model_selection_mode();
            if app.should_fetch_models_for_selection() {
                app.start_model_fetch(provider);
            }
        }
        Some(CommandAction::Provider(name)) => {
            return KeyDispatch::Return(RunResult::ChangeProvider(name));
        }
        Some(CommandAction::ProviderNoArg) => {
            let effective = config.resolve_effective_providers();
            app.enter_provider_selection_mode(&effective);
        }
        Some(CommandAction::Thinking(raw)) => {
            if !thinking_supported_for_current_provider(app, config) {
                app.push_notice(Message::assistant(
                    "[thinking is not supported by the current provider/model]".to_string(),
                ));
                return KeyDispatch::Continue;
            }
            match ThinkingLevel::parse(&raw) {
                Some(level) => return KeyDispatch::Return(RunResult::ChangeThinking(level)),
                None => {
                    app.push_notice(Message::assistant(format!(
                        "[invalid thinking level: '{raw}' (use off|minimal|low|medium|high|xhigh)]"
                    )));
                }
            }
        }
        Some(CommandAction::ThinkingNoArg)
            if thinking_supported_for_current_provider(app, config) =>
        {
            app.enter_thinking_selection_mode();
        }
        Some(CommandAction::ThinkingNoArg) => {}
        Some(CommandAction::Login(provider_name)) => {
            let preset = BackendPreset::from_id(&provider_name);
            match preset.as_ref().map(|pr| pr.def().auth_mode) {
                Some(AuthMode::OAuthLogin) => {
                    app.start_login(&provider_name);
                }
                _ => {
                    // Non-OAuth providers: start the add-provider flow.
                    if let Some(preset) = preset {
                        let instance = ProviderInstance::new(provider_name.clone(), preset.clone());
                        app.provider.pending_setup =
                            Some(PendingProviderSetup::from_instance(&instance));
                        if preset.def().user_selects_api {
                            app.enter_provider_api_type_selection_mode(&preset);
                        } else if provider_setup_requires_endpoint(&instance) {
                            enter_provider_endpoint_input(app, &instance);
                        } else if provider_setup_requires_api_key(&instance) {
                            app.enter_provider_api_key_input_mode();
                        } else {
                            app.enter_provider_name_input_mode();
                        }
                    }
                }
            }
        }
        Some(CommandAction::LoginNoArg) => {
            app.enter_login_selection_mode();
        }
        Some(CommandAction::Resume(session_id)) => {
            app.resume_session_by_id(&session_id);
        }
        Some(CommandAction::ResumeNoArg) => {
            app.enter_resume_selection_mode();
        }
        Some(CommandAction::Agent(name)) => {
            let cwd = app.session.current_cwd.clone();
            app.switch_agent(&name, &cwd);
            app.push_notice(Message::assistant(format!("[agent: {name}]")));
        }
        Some(CommandAction::AgentNoArg) => {
            if app.primary_agents().is_empty() {
                app.push_notice(Message::assistant(
                    "[no agents defined — create an AGENT.md in ~/.xi/agents/<name>/]".to_string(),
                ));
            } else {
                app.enter_agent_selection_mode();
            }
        }
        Some(CommandAction::Compact(instructions)) => {
            app.trigger_manual_compaction(instructions, provider);
        }
        Some(CommandAction::Retry) => {
            if app.streaming() {
                app.push_notice(Message::assistant(
                    "[Cannot retry while agent is running. Press Ctrl-C to abort first]"
                        .to_string(),
                ));
            } else {
                app.retry_last_request(provider);
            }
        }
        Some(CommandAction::Skill { name, args }) => {
            let active_agent = app.resolve_current_agent().cloned();
            let invokable_skills =
                crate::agents::select_invokable_skills(&app.loaded_skills, active_agent.as_ref());
            match invokable_skills.iter().find(|s| s.name == name) {
                Some(skill) => match crate::skills::expand_skill(skill, &args) {
                    Ok(expanded) => {
                        app.submit_with_text(expanded, provider);
                    }
                    Err(e) => {
                        app.push_notice(Message::assistant(format!("[skill error: {e}]")));
                    }
                },
                None => {
                    app.push_notice(Message::assistant(format!("[unknown skill: '{name}']")));
                }
            }
        }
        None => {}
    }

    KeyDispatch::Continue
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simulate typing text into the textarea with the fence auto-completion
    /// applied after every character, as the key handler does.
    fn type_str(textarea: &mut ratatui_textarea::TextArea<'static>, text: &str) {
        for character in text.chars() {
            textarea.insert_char(character);
            if character == '`' && should_insert_markdown_code_fence(textarea) {
                insert_markdown_code_fence(textarea);
            }
        }
    }

    fn lines(textarea: &ratatui_textarea::TextArea<'static>) -> Vec<String> {
        textarea.lines().to_vec()
    }

    #[test]
    fn fence_at_line_start_gets_no_leading_newline() {
        let mut textarea = ratatui_textarea::TextArea::default();
        type_str(&mut textarea, "```");
        assert_eq!(lines(&textarea), vec!["```", "", "```"]);
        // Cursor rests on the blank line between the fences.
        assert_eq!(textarea.cursor(), (1, 0));
    }

    #[test]
    fn fence_after_text_moves_to_its_own_line() {
        let mut textarea = ratatui_textarea::TextArea::default();
        type_str(&mut textarea, "Look: ```");
        assert_eq!(lines(&textarea), vec!["Look:", "```", "", "```"]);
        assert_eq!(textarea.cursor(), (2, 0));
    }

    #[test]
    fn fence_after_text_trims_trailing_whitespace() {
        let mut textarea = ratatui_textarea::TextArea::default();
        type_str(&mut textarea, "Look:   ```");
        assert_eq!(lines(&textarea), vec!["Look:", "```", "", "```"]);
    }

    #[test]
    fn fence_at_start_of_second_line_gets_no_leading_newline() {
        let mut textarea = ratatui_textarea::TextArea::default();
        type_str(&mut textarea, "Look:\n```");
        assert_eq!(lines(&textarea), vec!["Look:", "```", "", "```"]);
        assert_eq!(textarea.cursor(), (2, 0));
    }

    #[test]
    fn indented_fence_keeps_its_position() {
        let mut textarea = ratatui_textarea::TextArea::default();
        type_str(&mut textarea, "- item\n\n  ```");
        assert_eq!(lines(&textarea), vec!["- item", "", "  ```", "", "```"]);
    }
}
