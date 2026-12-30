use ratatui_textarea::{CursorMove, TextArea};
use std::sync::Arc;

#[cfg(test)]
use crate::live_turn::compose_display;

use crate::{
    agent::AgentLoopConfig,
    app_event::{AppEvent, AppEventTx},
    auth::{self},
    completion::{self, CompletionItem},
    config::{DisplayConfig, ThrobberConfig},
    keybindings::{BindingContext, KEYBINDINGS},
    llm::{LlmProvider, Message, UsageStats},
    provider_instance::{ApiType, ProviderInstance},
    session::SessionStore,
    session_state::SessionState,
    skills::SkillMeta,
    theme::Theme,
    thinking::ThinkingLevel,
};

use crate::agent_runtime::AgentRuntime;
use crate::agent_turn_state::AgentTurnState;
use crate::ask_user_state::AskUserState;
use crate::completion_state::CompletionState;
use crate::log_view_state::LogViewState;
use crate::login_state::{LoginActionKind, LoginState};
use crate::mouse_select::MouseSelectState;
use crate::provider_manager::{
    ProviderManager, ProviderSetupStep, active_provider_display_name,
    format_provider_error_for_display,
};
use crate::selection_state::{SelectionKind, SelectionState};
use crate::session_event::SessionEvent;
use crate::session_manager::SessionManager;
use crate::shell::ShellKind;
use crate::shell_state::ShellState;
use crate::step_back_state::StepBackState;
use crate::tracked::Tracked;

// ── Streaming status ──────────────────────────────────────────────────────────

pub const DEFAULT_OLLAMA_ENDPOINT: &str = "http://localhost:11434";

/// Notice text shown when `Esc` is pressed during an active agent turn.
pub const STREAMING_ABORT_HINT: &str = "[Use Ctrl-C to abort the agent loop]";

/// Describes what the agent/provider is currently doing while a turn is active.
#[derive(Debug, Clone)]
pub enum StreamingStatus {
    /// Waiting for the first token — throbber should animate.
    Waiting,
    /// Provider-supplied transient message (e.g. rate-limit countdown).
    Message(String),
    /// A completed-turn status message that remains visible until the next turn starts.
    CompletedMessage(String),
}

// ── Selection result ──────────────────────────────────────────────────────────

/// Value returned when the user confirms a choice in the selection menu.
pub enum SelectionResult {
    Model(String),
    Thinking(ThinkingLevel),
    Provider(String),
    LoginProvider(String),
    ResumeSession(String),
    AskOption(String),
    AskFreeform,
    #[cfg(unix)]
    SudoApproval(crate::sudo_state::ApprovalMode),
    /// A login-panel action was selected.
    LoginAction(LoginActionKind),
    /// The user cancelled a pending provider removal confirmation.
    CancelProviderRemoval,
    /// The user confirmed removing a custom provider instance.
    RemoveProvider(String),
    /// A provider API type was chosen during add-provider setup.
    ProviderApiType(ApiType),
    /// The user selected an agent name from the picker.
    Agent(String),
}

/// Target operation to retry after token refresh completes.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RetryTarget {
    /// Retry the last agent turn (chat request).
    AgentTurn,
    /// Retry the model list fetch.
    ModelFetch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputMode {
    Chat,
    Shell,
}

// ── Login state ───────────────────────────────────────────────────────────────
// ── Log cache ─────────────────────────────────────────────────────────────────

// ── App state ─────────────────────────────────────────────────────────────────

pub struct App {
    pub(crate) textarea: TextArea<'static>,
    /// Shell mode state (textarea, selected shell, available shells).
    /// Shell mode state (textarea, selected shell, available shells).
    pub(crate) shell: ShellState,
    pub(crate) input_mode: InputMode,
    /// Vertical scroll offset for the input panel (in wrapped lines).
    pub(crate) input_scroll: usize,
    /// Log pane scroll and cache state.
    pub(crate) log_view: LogViewState,
    /// Deferred reader state for the current generated system prompt.
    pub(crate) context_view: crate::context_view_state::ContextViewState,
    /// Active agent turn state: streaming status, throbber tick, last output time.
    pub(crate) agent_turn: AgentTurnState,
    /// All provider-related state: instances, active instance/model/thinking,
    /// and transient setup-flow state.
    pub(crate) provider: ProviderManager,
    /// Agent loop configuration (tools, hooks).
    pub(crate) agent_config: AgentLoopConfig,
    /// Skills loaded from all supported skill roots.
    pub(crate) loaded_skills: Vec<SkillMeta>,
    /// User-definable agent profiles loaded from filesystem.
    pub(crate) agents: Vec<crate::agents::AgentMeta>,
    /// Name of the currently active agent, or `None` for the default.
    pub(crate) active_agent: Option<String>,

    // ── Completion popup + model fetch ────────────────────────────────────────
    pub(crate) completion: CompletionState,

    // ── Generic selection menu ────────────────────────────────────────────────
    pub(crate) selection: SelectionState,

    // ── Info bar ──────────────────────────────────────────────────────────────
    /// When true, the info bar (provider / model / context window) is shown
    /// below the input panel.  Toggled by Ctrl+I.
    pub(crate) show_info: bool,
    /// Best-effort token usage reported for the latest completed turn.
    pub(crate) latest_usage: Option<UsageStats>,
    /// Set when the previous turn should have populated the prompt cache but
    /// the current response shows zero cached tokens.  Cleared when the user
    /// submits a new message.
    pub(crate) cache_miss_warning: bool,
    /// Whether the terminal window is focused. Desktop notifications are only
    /// shown while it is unfocused.
    pub(crate) terminal_focused: bool,
    pub(crate) notification_backend: crate::desktop_notification::NotificationBackend,

    // ── Login panel ───────────────────────────────────────────────────────────
    pub(crate) login: LoginState,

    // ── Session persistence + state ───────────────────────────────────────────
    /// All session-related state: persistence store, committed state, live
    /// turn overlay, and pending event buffer.
    pub(crate) session: Tracked<SessionManager>,

    // ── Restart (feature-gated) ──────────────────────────────────────────────
    /// Set when the `restart_host` tool requests a process restart; the main loop
    /// checks this to shut down and re-exec.
    #[cfg(all(feature = "restart", unix))]
    pub(crate) pending_restart: bool,
    /// Set on resume when a pending `restart_host` call was completed; the main
    /// loop checks this to auto-continue the turn once the provider is ready.
    #[cfg(all(feature = "restart", unix))]
    pub(crate) pending_restart_continue: bool,

    // ── Ask-user interaction state ──────────────────────────────────────────
    pub(crate) ask_user: AskUserState,
    #[cfg(unix)]
    pub(crate) sudo: crate::sudo_state::SudoState,

    // ── Runtime/task state ───────────────────────────────────────────────────
    pub(crate) runtime: AgentRuntime,

    /// Clients subscribed to connection-lifetime completion notifications.
    pub(crate) ipc_subscribers: Vec<(u64, crate::session_ipc::CompletionPublisher)>,
    pub(crate) ipc_owner: Option<u64>,
    pub(crate) ipc_turn: Option<(String, usize)>,
    pub(crate) user_owned: bool,
    pub(crate) ipc_prompt: Option<crate::session_ipc::PendingPrompt>,
    pub(crate) ipc_notifications: Vec<String>,
    /// Invocation defaults/overrides and active conversation preferences.
    pub(crate) features: crate::features::FeatureState,

    // ── Step-back state ──────────────────────────────────────────────────────
    pub(crate) step_back: StepBackState,

    // ── Theme ─────────────────────────────────────────────────────────────────
    pub(crate) theme: Theme,
    // ── Display thresholds ────────────────────────────────────────────────────
    pub(crate) display: DisplayConfig,
    // ── Mouse selection ───────────────────────────────────────────────────────
    pub(crate) mouse_select: MouseSelectState,
}

// Convenience alias used throughout this module.
pub(crate) type DynProvider = Arc<dyn LlmProvider + Send + Sync + 'static>;
type QueuePreviewSide = Vec<(String, bool)>;

impl App {
    pub fn new(
        initial_instance: ProviderInstance,
        initial_model: impl Into<String>,
        initial_thinking: ThinkingLevel,
        agent_config: AgentLoopConfig,
        display: DisplayConfig,
        throbber: ThrobberConfig,
        features: crate::features::FeatureState,
    ) -> Self {
        let throbber = throbber.normalized();
        let initial_model = initial_model.into();
        Self {
            textarea: Self::make_textarea(),
            shell: ShellState::new(),
            input_mode: InputMode::Chat,
            input_scroll: 0,
            log_view: LogViewState::new(),
            context_view: crate::context_view_state::ContextViewState::new(),
            agent_turn: AgentTurnState::new(throbber.clone()),
            provider: ProviderManager::new(initial_instance, initial_model, initial_thinking),
            agent_config,
            loaded_skills: Vec::new(),
            agents: Vec::new(),
            active_agent: None,
            completion: CompletionState::new(),
            selection: SelectionState::new(),
            show_info: false,
            latest_usage: None,
            cache_miss_warning: false,
            // A terminal is focused when xi starts; focus reporting only
            // updates this once the terminal sends a focus-change event.
            terminal_focused: true,
            notification_backend: crate::desktop_notification::NotificationBackend::default(),
            login: LoginState::new(),
            session: Tracked::new(SessionManager::new()),
            ask_user: AskUserState::new(),
            #[cfg(unix)]
            sudo: crate::sudo_state::SudoState::new(),
            runtime: AgentRuntime::new(),
            #[cfg(all(feature = "restart", unix))]
            pending_restart: false,
            #[cfg(all(feature = "restart", unix))]
            pending_restart_continue: false,
            ipc_subscribers: Vec::new(),
            ipc_owner: None,
            ipc_turn: None,
            user_owned: false,
            ipc_prompt: None,
            ipc_notifications: Vec::new(),
            features,
            step_back: StepBackState::default(),
            theme: Theme::default(),
            display,
            mouse_select: MouseSelectState::new(),
        }
    }

    /// Returns true when an agent turn is active (streaming or waiting for first token).
    pub fn streaming(&self) -> bool {
        self.agent_turn.is_active()
    }

    pub(crate) fn begin_agent_turn(&mut self) {
        self.agent_turn.start();
        self.log_view.begin_turn(self.agent_turn.turn_generation());
    }

    pub(crate) fn end_agent_turn(&mut self) {
        self.agent_turn.end();
        self.log_view.clear_turn_baseline();
        // The abort hint only makes sense while the loop is still running.
        self.session
            .live_turn
            .notices
            .retain(|m| m.content != STREAMING_ABORT_HINT);
    }

    pub(crate) fn continue_agent_turn_after_tool(&mut self) {
        self.agent_turn.continue_turn();
        self.log_view.reset_tool_result_visual_baseline();
    }

    /// Advance the throbber animation frame.  Called on every UI tick.
    pub fn tick(&mut self) {
        if self.login.refresh_in_progress {
            self.agent_turn.tick = self.agent_turn.tick.wrapping_add(1);
        } else {
            self.agent_turn.advance_tick();
        }
    }

    /// Record a model/provider change in the event log.
    ///
    /// Call this whenever `current_model` or `current_provider` is updated so
    /// that the change is preserved in the session history.
    pub fn record_model_changed(&mut self) {
        self.append_event_immediate(SessionEvent::ModelChanged {
            model: self.provider.current_model.clone(),
            provider: self.provider.current_instance.id.clone(),
            timestamp: Self::now_ts(),
        });
    }

    /// Record a thinking-level change in the event log.
    ///
    /// Call this whenever `current_thinking` is updated.
    pub fn record_thinking_level_changed(&mut self) {
        self.append_event_immediate(SessionEvent::ThinkingLevelChanged {
            level: self.provider.current_thinking,
            timestamp: Self::now_ts(),
        });
    }

    /// Returns true when the throbber should be visible.
    ///
    /// Three-state model:
    /// - Machine waiting for **user** (`has_pending_ask` / `ask_user_freeform_mode`):
    ///   throbber hidden — the ball is in the user's court.
    /// - Machine producing **output** (visible content added very recently):
    ///   throbber hidden — something is actively appearing on screen.
    /// - Machine working **silently** (streaming, no visible output for a short interval):
    ///   throbber visible — signals that work is in progress.
    /// - Token refresh in progress: throbber visible regardless of turn state,
    ///   so the user sees activity during the ~500ms refresh window.
    pub fn throbber_visible(&self) -> bool {
        #[cfg(unix)]
        let sudo_waiting_for_user = self.selection.kind
            == Some(crate::selection_state::SelectionKind::SudoApproval)
            || self.sudo.password_entry;
        #[cfg(not(unix))]
        let sudo_waiting_for_user = false;

        self.login.refresh_in_progress
            || self.agent_turn.throbber_visible(
                self.has_pending_ask() || self.ask_user_freeform_mode() || sudo_waiting_for_user,
            )
    }

    /// Returns true when provider/system status text should be visible.
    pub fn provider_status_visible(&self) -> bool {
        if self.login.active {
            return false;
        }
        matches!(
            self.agent_turn.status,
            Some(StreamingStatus::Message(_) | StreamingStatus::CompletedMessage(_))
        )
    }

    pub fn ask_user_freeform_mode(&self) -> bool {
        self.ask_user.freeform_mode
    }

    /// Pending steering messages still in the runner queue.
    pub fn queued_steering(&self) -> &[String] {
        &self.runtime.queued_steering
    }

    /// Preview queue entries around the current selection/composer boundary.
    pub(crate) fn queue_preview(&self) -> (QueuePreviewSide, QueuePreviewSide) {
        let all_steering = &self.runtime.queued_steering;
        let steering_len = all_steering.len();
        let mut entries = all_steering
            .iter()
            .map(|text| (text.clone(), false))
            .collect::<Vec<_>>();
        entries.extend(self.session.drafts.iter().map(|text| (text.clone(), true)));
        let selected = match self.runtime.queue_selection.as_ref() {
            Some(crate::agent_runtime::QueueSelection::PendingSteering { .. }) => steering_len,
            Some(crate::agent_runtime::QueueSelection::StashedDraft(cursor)) => {
                steering_len + cursor
            }
            None => steering_len,
        };
        let before_end = selected.min(entries.len());
        let before_start = before_end.saturating_sub(2);
        let mut before = Vec::new();
        if before_start > 0 {
            before.push((
                format!("{} more...", before_start),
                entries[before_start - 1].1,
            ));
        }
        before.extend(entries[before_start..before_end].iter().cloned());

        let after_start = match self.runtime.queue_selection.as_ref() {
            Some(crate::agent_runtime::QueueSelection::PendingSteering { .. }) => {
                steering_len.min(entries.len())
            }
            Some(crate::agent_runtime::QueueSelection::StashedDraft(_)) => {
                selected.saturating_add(1).min(entries.len())
            }
            None => selected.min(entries.len()),
        };
        let remaining = entries.len().saturating_sub(after_start);
        let after_end = after_start + remaining.min(2);
        let mut after = entries[after_start..after_end].to_vec();
        if remaining > 2 {
            after.push((
                format!("{} more...", remaining - 2),
                entries[after_end - 1].1,
            ));
        }
        (before, after)
    }

    pub(crate) fn queue_preview_above_line_count(&self) -> usize {
        self.queue_preview().0.len()
    }

    pub(crate) fn queue_preview_below_line_count(&self) -> usize {
        self.queue_preview().1.len()
    }

    /// Toggle the info bar visibility.
    pub fn toggle_info(&mut self) {
        self.show_info = !self.show_info;
    }

    pub(crate) fn open_context_view(&mut self) {
        self.open_context_view_kind(crate::context_view_state::ContextViewKind::Prompt);
    }

    pub(crate) fn open_inventory_view(&mut self) {
        self.open_context_view_kind(crate::context_view_state::ContextViewKind::Inventory);
    }

    fn open_context_view_kind(&mut self, kind: crate::context_view_state::ContextViewKind) {
        self.context_view
            .open(self.log_view.log_scroll, self.log_view.auto_scroll, kind);
    }

    pub(crate) fn toggle_context_view(&mut self) {
        if self.context_view.active
            && self.context_view.kind == crate::context_view_state::ContextViewKind::Inventory
        {
            self.context_view.kind = crate::context_view_state::ContextViewKind::Prompt;
            self.context_view.scroll = 0;
            self.context_view.max_scroll = 0;
        } else if self.context_view.active {
            if let Some((scroll, auto_scroll)) = self.context_view.close() {
                self.log_view.log_scroll = scroll;
                self.log_view.auto_scroll = auto_scroll;
                self.log_view.invalidate();
            }
        } else {
            self.open_context_view();
        }
    }

    pub(crate) fn close_context_view(&mut self) {
        if let Some((scroll, auto_scroll)) = self.context_view.close() {
            self.log_view.log_scroll = scroll;
            self.log_view.auto_scroll = auto_scroll;
            self.log_view.invalidate();
        }
    }

    // ── Agent switching ───────────────────────────────────────────────────────

    /// Switch to the named agent, rebuilding tools, skills, and system prompt.
    /// Passing an empty string clears the active agent and restores defaults.
    /// Persists the choice in the active session, never in global config.
    pub fn switch_agent(&mut self, name: &str, cwd: &str) {
        if name.is_empty() {
            self.active_agent = None;
        } else if self.agents.iter().any(|a| a.name == name) {
            self.active_agent = Some(name.to_string());
        } else {
            return; // unknown agent name — ignore
        }
        self.rebuild_agent_system_prompt(cwd);
        if self.session.session_state.is_some() {
            self.append_event_immediate(SessionEvent::AgentChanged {
                agent: self.active_agent.clone().unwrap_or_default(),
                timestamp: Self::now_ts(),
            });
        }
    }

    /// Rebuild `agent_config.system_prompt` from the currently active agent,
    /// or the default when none is active.  Skills and tools in the prompt
    /// are filtered according to the active agent's include/exclude rules.
    pub(crate) fn rebuild_agent_system_prompt(&mut self, cwd: &str) {
        let agent = self.resolve_current_agent().cloned();
        let agent = agent.as_ref();
        let skills = crate::agents::select_skills(&self.loaded_skills, agent);
        crate::agent::tools::set_learnable_skills(
            &mut self.agent_config.tools,
            self.loaded_skills.clone(),
        );
        let system_prompt =
            crate::agent::build_system_prompt(&self.agent_config.tools, cwd, &skills, agent);
        self.agent_config.system_prompt = Some(system_prompt);
    }

    /// Install a freshly loaded [`LoadedContext`] (tools, skills, agents) into
    /// the app and rebuild the system prompt.
    ///
    /// A stale [`Self::active_agent`] (recorded before the load, e.g. from
    /// `config.toml`) that no longer exists in the freshly loaded agent list is
    /// cleared so the default prompt is used, matching the original startup
    /// behaviour.
    pub(crate) fn apply_loaded_context(&mut self, ctx: crate::LoadedContext) {
        self.agent_config.tools = ctx.tools;
        self.loaded_skills = ctx.skills;
        self.agents = ctx.agents;

        let cwd = self.session.current_cwd.clone();

        if self.active_agent.is_some() && self.resolve_current_agent().is_none() {
            self.active_agent = None;
        }

        self.rebuild_agent_system_prompt(&cwd);
    }

    /// Load the agent context (tools, skills, agents) synchronously if it has
    /// not been loaded yet — e.g. by the deferred background task at startup.
    ///
    /// This is the fallback for the submit path: `--prompt` (and a user who
    /// submits faster than the background load) must not proceed with an empty
    /// tool registry / system prompt.
    pub(crate) fn ensure_context_loaded(&mut self) {
        if self.agent_config.system_prompt.is_some() {
            return;
        }
        let ctx = crate::load_context(
            Some(self.app_event_tx()),
            &self.agent_config.file_tracker,
            self.features.enabled(crate::features::Feature::SessionIpc),
        );
        self.apply_loaded_context(ctx);
    }

    /// Return a reference to the currently active agent.
    ///
    /// Falls back to the "default" agent (if present in the agents list) when
    /// no agent has been explicitly selected.
    pub fn resolve_current_agent(&self) -> Option<&crate::agents::AgentMeta> {
        if let Some(name) = self.active_agent.as_deref() {
            self.agents.iter().find(|a| a.name == name)
        } else {
            self.agents.iter().find(|a| a.name == "default")
        }
    }

    /// Return the list of primary agents for the picker.
    pub fn primary_agents(&self) -> Vec<&crate::agents::AgentMeta> {
        self.agents
            .iter()
            .filter(|a| matches!(a.mode, crate::agents::AgentMode::Primary))
            .collect()
    }

    pub(crate) async fn recv_app_event(&mut self) -> Option<AppEvent> {
        self.runtime.recv_app_event().await
    }

    pub fn app_event_tx(&self) -> AppEventTx {
        self.runtime.app_event_tx()
    }

    pub fn init_session_persistence(&mut self, cwd: String) {
        self.session.current_cwd = cwd;
        let store = if self.provider.current_instance.api_type == ApiType::Test {
            let path =
                std::env::temp_dir().join(format!("xi-test-sessions-{}", std::process::id()));
            SessionStore::open_at(path)
        } else {
            SessionStore::open()
        };
        match store {
            Ok(store) => {
                self.session.session_store = Some(store);
                self.refresh_resume_availability();
            }
            Err(e) => {
                log::debug!("session persistence disabled: {}", e);
                self.session
                    .live_turn
                    .notices
                    .push(Message::assistant(format!(
                        "[session persistence unavailable: {e}]"
                    )));
            }
        }
    }

    /// Return all messages to display in the chat log: committed session
    /// messages followed by the live turn overlay (streaming assistant,
    /// in-flight tools, and UI-only notices).
    ///
    /// Only used by tests: the live renderer reads committed and overlay
    /// separately to avoid cloning the committed history each frame.
    #[cfg(test)]
    pub fn display_messages_combined(&self) -> Vec<Message> {
        let committed = self
            .session
            .session_state
            .as_ref()
            .map(|s| s.display_messages())
            .unwrap_or(&[]);
        compose_display(committed, &self.session.live_turn, self.streaming())
    }

    /// When in step-back mode, returns `(kept_messages, discarded_messages)`.
    /// `kept_messages` covers events before the step cursor (rendered normally).
    /// `discarded_messages` covers events from the step cursor onward (rendered dimmed).
    /// Returns `None` when not stepping.
    pub fn display_messages_split(&self) -> Option<(Vec<Message>, Vec<Message>)> {
        let idx = self.step_back.cursor?;
        let ss = self.session.session_state.as_ref()?;
        let events = ss.events();
        let kept = crate::projection::project_display_messages(&events[..idx]);
        let discarded = crate::projection::project_display_messages(&events[idx..]);
        Some((kept, discarded))
    }

    /// Push a transient UI-only notice (not backed by a `SessionEvent`).
    pub fn push_notice(&mut self, msg: Message) {
        self.session.live_turn.notices.push(msg);
    }

    /// Show the "use Ctrl-C to abort" hint while an agent turn is active.
    ///
    /// Idempotent: repeated presses (e.g. several `Esc` presses) keep a single
    /// copy. The hint is removed again by [`App::end_agent_turn`].
    pub fn show_streaming_abort_hint(&mut self) {
        let already_shown = self
            .session
            .live_turn
            .notices
            .iter()
            .any(|m| m.content == STREAMING_ABORT_HINT);
        if !already_shown {
            self.push_notice(Message::assistant(STREAMING_ABORT_HINT.to_string()));
        }
    }

    /// Whether there are no committed display messages and no live overlay.
    pub fn display_is_empty(&self) -> bool {
        self.session
            .session_state
            .as_ref()
            .map(|s| s.display_is_empty())
            .unwrap_or(true)
            && self.session.live_turn.notices.is_empty()
            && !self.session.live_turn.has_assistant_content()
            && !self.session.live_turn.has_tool_entries()
    }

    /// Number of displayed messages (committed + live overlay).
    pub fn display_len(&self) -> usize {
        let committed = self
            .session
            .session_state
            .as_ref()
            .map(|s| s.display_len())
            .unwrap_or(0);
        // Use streaming=false for counting purposes (we don't want the
        // waiting-cursor empty slot to affect the count used for shell IDs).
        committed + self.session.live_turn.render_overlay(false).len()
    }

    /// Save a snapshot only when behavior differs from the durable preferences.
    pub(crate) fn persist_feature_preferences(&mut self) {
        let values = self.features.session_snapshot();
        let needs_update = self.session.session_state.as_ref().is_some_and(|state| {
            let saved = state.feature_preferences();
            values
                .iter()
                .any(|(name, enabled)| saved.get(name) != Some(enabled))
        });
        if needs_update {
            self.append_event_immediate(SessionEvent::FeaturesChanged {
                values,
                timestamp: Self::now_ts(),
            });
        }
    }

    pub(crate) fn notify_agent_loop_halt(&self, content: &str) {
        if self
            .features
            .enabled(crate::features::Feature::DesktopNotifications)
        {
            crate::desktop_notification::notify_agent_loop_halt(
                content,
                self.terminal_focused,
                self.notification_backend,
            );
        }
        if self
            .features
            .enabled(crate::features::Feature::TerminalBell)
        {
            crate::desktop_notification::ring_terminal_bell(self.terminal_focused);
        }
    }

    pub fn should_show_resume_hint(&self) -> bool {
        self.session.resume_available_for_cwd
            && self.display_is_empty()
            && self.ui_is_suspend_idle()
            && !self.streaming()
    }

    pub(crate) fn ui_is_suspend_idle(&self) -> bool {
        !self.selection.active
            && !self.login.active
            && self.provider.setup_step == ProviderSetupStep::Idle
            && self.input_mode == InputMode::Chat
    }

    pub fn resume_latest_for_current_cwd(&mut self) {
        let Some(store) = self.session.session_store.as_ref() else {
            return;
        };
        let Some(meta) = store.latest_for_cwd(&self.session.current_cwd) else {
            self.session.live_turn.notices.push(Message::assistant(
                "[no resumable session in this working folder]",
            ));
            return;
        };
        self.resume_session_by_id(&meta.id);
    }

    /// Restore the latest provider/model/thinking selection recorded in a session.
    ///
    /// Selection events are intentionally replayed only when resuming. Starting
    /// a new session keeps the process-wide selection unchanged.
    fn restore_provider_selection_from_events(&mut self, events: &[SessionEvent]) {
        let mut provider_id = None;
        let mut model = None;
        let mut thinking = None;
        for event in events {
            match event {
                SessionEvent::ModelChanged {
                    model: saved_model,
                    provider: saved_provider,
                    ..
                } => {
                    provider_id = Some(saved_provider.as_str());
                    model = Some(saved_model.as_str());
                }
                SessionEvent::ThinkingLevelChanged { level, .. } => {
                    thinking = Some(*level);
                }
                _ => {}
            }
        }

        if let Some(provider_id) = provider_id
            && let Some(instance) = self
                .provider
                .instances
                .iter()
                .find(|instance| instance.id == provider_id)
                .cloned()
        {
            self.provider.current_instance = instance;
            self.provider.provider_selected = true;
        }
        if let Some(model) = model {
            self.provider.current_model = model.to_string();
            self.provider.current_instance.model = Some(model.to_string());
        }
        if let Some(thinking) = thinking {
            self.provider.current_thinking = thinking;
        }
    }

    pub fn resume_session_by_id(&mut self, session_id: &str) {
        let Some(store) = self.session.session_store.as_ref() else {
            return;
        };
        match store.resume_in_cwd(session_id, &self.session.current_cwd) {
            Ok(crate::session::ResumedSession { id, log, stash }) => {
                // Capture last known token usage from the loaded events
                // before moving the event log into session_state.
                self.latest_usage = Self::find_last_usage_from_events(&log.events);
                self.restore_provider_selection_from_events(&log.events);
                self.features.restore(&log.events);
                self.session.session_state = Some(SessionState::from_event_log(log));
                if let Some(agent) = self
                    .session
                    .session_state
                    .as_ref()
                    .and_then(SessionState::agent_preference)
                {
                    self.active_agent = (!agent.is_empty()).then(|| agent.to_string());
                    let cwd = self.session.current_cwd.clone();
                    self.rebuild_agent_system_prompt(&cwd);
                }
                // Seed the file tracker with files the agent previously
                // read or wrote so that write_file/edit_file staleness
                // checks don't spuriously reject them as "never read".
                if let Some(ss) = self.session.session_state.as_ref() {
                    self.agent_config
                        .file_tracker
                        .lock()
                        .unwrap()
                        .seed_from_events(ss.events());
                }
                self.session.live_turn.clear_all();
                let stash_load_failed = stash.is_err();
                let drafts = match stash {
                    Ok(drafts) => drafts,
                    Err(error) => {
                        self.session
                            .live_turn
                            .notices
                            .push(Message::assistant(format!(
                                "[failed to load saved drafts: {error}]"
                            )));
                        Vec::new()
                    }
                };
                self.session.current_session_id = Some(id);
                self.session.drafts = drafts;
                self.session.stash_load_failed = stash_load_failed;
                self.runtime.queue_selection = None;
                self.runtime.queue_saved_input = None;
                self.log_view.reset_for_session();
            }
            Err(e) => {
                self.session
                    .live_turn
                    .notices
                    .push(Message::assistant(format!(
                        "[failed to resume session: {e}]"
                    )));
            }
        }
        self.refresh_resume_availability();
    }

    /// Complete a pending `restart_host` call after a resume.
    ///
    /// When the resumed event log ends with an unanswered `restart_host`
    /// `ToolCall` (i.e. the previous process was replaced before producing its
    /// result), synthesize the success result — `Restarted from binary <path>
    /// last modified at <timestamp>` — and append it so the agent loop can
    /// continue the turn.  Returns `true` if a result was appended; idempotent
    /// (returns `false` when the last event is not an unanswered `restart_host`
    /// call, so a second resume does not double-append).
    #[cfg(all(feature = "restart", unix))]
    pub fn complete_pending_restart(&mut self) -> bool {
        let Some(ss) = self.session.session_state.as_mut() else {
            return false;
        };

        let restart_id = match ss.events().last() {
            Some(SessionEvent::ToolCall { id, name, .. })
                if name == crate::restart::RESTART_TOOL_NAME =>
            {
                id.clone()
            }
            _ => return false,
        };

        let content = crate::restart::restart_message();
        let ev = SessionEvent::ToolResult {
            id: restart_id,
            name: crate::restart::RESTART_TOOL_NAME.to_string(),
            content,
            image_data: None,
            is_error: false,
            display_range: None,
            include_in_llm: true,
            timestamp: Self::now_ts(),
        };
        if let Err(e) = ss.append_immediate(ev) {
            log::debug!("failed to append restart_host result: {e}");
            return false;
        }
        true
    }

    /// Scan session events for the last known token usage data.
    ///
    /// Checks the most recent [`AssistantMessage`] that has `usage` data,
    /// then falls back to the most recent [`CompactionSummary`]'s
    /// `tokens_after` so that the info bar can show a meaningful context
    /// utilisation value immediately on session resume.
    ///
    /// [`AssistantMessage`]: SessionEvent::AssistantMessage
    /// [`CompactionSummary`]: SessionEvent::CompactionSummary
    fn find_last_usage_from_events(events: &[SessionEvent]) -> Option<UsageStats> {
        for ev in events.iter().rev() {
            match ev {
                SessionEvent::AssistantMessage { usage: Some(u), .. } => return Some(*u),
                SessionEvent::CompactionSummary { tokens_after, .. } => {
                    return Some(UsageStats {
                        input_tokens: Some(*tokens_after),
                        output_tokens: None,
                        total_tokens: Some(*tokens_after),
                        cached_tokens: None,
                    });
                }
                _ => {}
            }
        }
        None
    }

    pub fn enter_resume_selection_mode(&mut self) {
        self.reset_textarea();
        self.session.live_turn.notices.clear();

        let items = if let Some(store) = self.session.session_store.as_ref() {
            let current_folder = std::path::Path::new(&self.session.current_cwd)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");

            let mut sessions = store.list_sessions();
            sessions.sort_by(|a, b| {
                let a_scope = session_scope(&a.cwd, &self.session.current_cwd, current_folder);
                let b_scope = session_scope(&b.cwd, &self.session.current_cwd, current_folder);
                a_scope
                    .cmp(&b_scope)
                    .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
            });

            if sessions.is_empty() {
                vec![CompletionItem {
                    label: "no saved sessions yet".to_string(),
                    detail: String::new(),
                    complete_to: String::new(),
                    loading: true,
                    error: false,
                    hint: false,
                    match_range: None,
                }]
            } else {
                sessions
                    .iter()
                    .map(|meta| {
                        let scope = session_scope_label(
                            &meta.cwd,
                            &self.session.current_cwd,
                            current_folder,
                        );
                        let when = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(
                            meta.updated_at_ms,
                        )
                        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_else(|| "unknown time".to_string());
                        let prompt_hint = meta.first_prompt.as_deref().unwrap_or(&meta.id);

                        CompletionItem {
                            label: format!("[{scope}] {when}  —  {prompt_hint}"),
                            detail: meta.cwd.clone(),
                            complete_to: format!("/resume_session {}", meta.id),
                            loading: false,
                            error: false,
                            hint: false,
                            match_range: None,
                        }
                    })
                    .collect()
            }
        } else {
            vec![CompletionItem {
                label: "session persistence unavailable".to_string(),
                detail: String::new(),
                complete_to: String::new(),
                loading: true,
                error: false,
                hint: false,
                match_range: None,
            }]
        };
        self.selection
            .activate(SelectionKind::ResumeSession, "  Resume session  ", items);
    }

    pub fn enter_keybinding_help_mode(&mut self) {
        self.session.live_turn.notices.clear();

        let contexts = [
            BindingContext::Global,
            BindingContext::Chat,
            BindingContext::Selection,
            BindingContext::Shell,
            BindingContext::ProviderPicker,
            BindingContext::Mouse,
        ];

        let mut items = Vec::new();
        for context in contexts {
            let bindings: Vec<_> = KEYBINDINGS
                .iter()
                .filter(|binding| binding.context == context)
                .collect();
            if bindings.is_empty() {
                continue;
            }

            items.push(CompletionItem {
                label: context.label().to_string(),
                detail: String::new(),
                complete_to: String::new(),
                loading: true,
                error: false,
                hint: false,
                match_range: None,
            });

            items.extend(bindings.into_iter().map(|binding| CompletionItem {
                label: binding.shortcut.to_string(),
                detail: binding.description.to_string(),
                complete_to: String::new(),
                loading: false,
                error: false,
                hint: false,
                match_range: None,
            }));
        }

        self.selection.activate(
            SelectionKind::KeybindingHelp,
            "  Keyboard shortcuts  ",
            items,
        );
        self.selection_select_next();
    }

    pub(crate) fn make_textarea() -> TextArea<'static> {
        TextArea::default()
    }

    /// Build a fresh composer textarea whose contents are `text`, carrying
    /// over the caller-supplied `yank` buffer.
    ///
    /// The yank buffer that Ctrl+Y pastes after a Ctrl+K/Ctrl+W kill lives
    /// inside the [`TextArea`] itself, so replacing the editor naively (as
    /// every stash/history/completion swap does) silently drops it. Passing
    /// the previous buffer through keeps kills usable after navigation.
    fn textarea_with_yank(yank: String, text: &str) -> TextArea<'static> {
        let mut textarea = Self::make_textarea();
        if !text.is_empty() {
            textarea.insert_str(text);
        }
        textarea.set_yank_text(yank);
        textarea.move_cursor(CursorMove::End);
        textarea
    }

    /// Replace the composer contents while preserving the textarea's yank
    /// buffer, so Ctrl+Y still pastes whatever was killed before the swap.
    pub(crate) fn set_composer_text(&mut self, text: &str) {
        self.textarea = Self::textarea_with_yank(self.textarea.yank_text(), text);
    }

    fn provider_supports_token_refresh(&self) -> bool {
        self.provider
            .current_instance
            .backend_preset
            .def()
            .auth_mode
            == crate::provider_instance::AuthMode::OAuthLogin
    }

    /// Trigger a token refresh for unauthorized errors and set up automatic retry.
    ///
    /// Returns `true` if refresh was triggered, `false` if conditions weren't met
    /// (already refreshing, provider doesn't support refresh, etc.).
    pub(crate) fn trigger_auth_refresh(&mut self, target: RetryTarget) -> bool {
        if !self.provider_supports_token_refresh() || self.login.refresh_in_progress {
            return false;
        }

        log::debug!(
            "triggering token refresh: provider={} target={:?}",
            self.provider.current_instance.id,
            target
        );

        self.login.refresh_in_progress = true;

        match target {
            RetryTarget::AgentTurn => {
                self.login.retry_after_refresh = true;
            }
            RetryTarget::ModelFetch => {
                self.login.retry_model_fetch_after_refresh = true;
            }
        }

        let provider = self.provider.current_instance.id.clone();
        let tx = self.app_event_tx();
        tokio::spawn(async move {
            auth::refresh_provider(&provider, tx).await;
        });

        true
    }

    /// Check if the current provider's token needs proactive refresh before
    /// making a request. If so, trigger refresh and return `true`.
    ///
    /// This prevents requests from failing mid-flight due to known token expiry.
    /// Guards: only triggers when not already streaming and not already refreshing.
    pub(crate) fn check_token_preflight(&mut self, target: RetryTarget) -> bool {
        if self.streaming()
            || self.login.refresh_in_progress
            || !self.provider_supports_token_refresh()
        {
            return false;
        }

        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let state = match auth::token_state(
            &self.provider.current_instance.id,
            now_secs,
            auth::AUTH_REFRESH_LEEWAY_SECS,
        ) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("preflight token check failed: {e}");
                return false;
            }
        };

        match state {
            auth::AuthTokenState::Expired | auth::AuthTokenState::ExpiringSoon => {
                log::debug!(
                    "preflight: token {:?}, triggering refresh before request",
                    state
                );
                self.trigger_auth_refresh(target)
            }
            _ => false,
        }
    }

    /// Reset the chat input area to a blank state between submissions.
    /// Also clears any active completion state.
    pub fn reset_textarea(&mut self) {
        self.set_composer_text("");
        self.completion.clear();
    }

    #[cfg(unix)]
    pub(crate) fn submit_sudo_password(&mut self) {
        if !self.sudo.password_entry {
            return;
        }
        let password = self.textarea.lines().join("\n");
        self.reset_textarea();
        self.sudo.password_entry = false;
        if let Some(active) = self.sudo.active.take() {
            let _ = active
                .request
                .reply
                .send(crate::sudo_ipc::Response::password(
                    active.request.id,
                    password.clone(),
                ));
        }
        if matches!(
            self.sudo.mode,
            Some(
                crate::sudo_state::ApprovalMode::OnceSavePassword
                    | crate::sudo_state::ApprovalMode::AllSession
            )
        ) {
            self.sudo.password = Some(password);
        }
    }

    #[cfg(unix)]
    pub(crate) fn deny_sudo_password(&mut self) {
        if let Some(active) = self.sudo.active.take() {
            let _ = active
                .request
                .reply
                .send(crate::sudo_ipc::Response::denied(active.request.id));
        }
        self.sudo.password_entry = false;
        self.reset_textarea();
    }

    pub fn shell_input_is_empty(&self) -> bool {
        self.shell.input_is_empty()
    }

    pub(crate) fn sudo_password_entry(&self) -> bool {
        #[cfg(unix)]
        {
            self.sudo.password_entry
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    pub fn enter_shell_mode(&mut self) {
        self.input_mode = InputMode::Shell;
        self.shell.reset_textarea();
        self.completion.clear();
    }

    pub fn exit_shell_mode(&mut self) {
        self.input_mode = InputMode::Chat;
        self.shell.reset_textarea();
    }

    pub fn cycle_shell(&mut self) {
        self.shell.cycle();
    }

    pub fn submit_shell_command(&mut self) {
        let lines: Vec<String> = self.shell.textarea.lines().to_vec();
        let command = lines.join("\n").trim().to_string();
        if command.is_empty() || self.streaming() || self.login.active {
            return;
        }

        // Ensure a session exists so the appended events are persisted.
        self.ensure_event_log_for_submit();

        let cwd = if self.session.current_cwd.is_empty() {
            ".".to_string()
        } else {
            self.session.current_cwd.clone()
        };
        let prompt = self.shell.selected.prompt_char();

        let cmd_prefix = if self.shell.available.len() > 1 {
            format!("[{}] {}{}", self.shell.selected.label(), cwd, prompt)
        } else {
            format!("{}{}", cwd, prompt)
        };

        let call_id = format!("local-shell-{}", self.display_len());

        // Push a live tool entry so the UI renders the tool-call header and
        // live streaming output (via ToolOutputChunk events forwarded from the
        // subprocess).
        self.session
            .live_turn
            .tool_entries
            .push(crate::live_turn::LiveToolEntry {
                id: call_id.clone(),
                name: "local_shell".to_string(),
                args: serde_json::json!({
                    "prefix": cmd_prefix,
                    "command": command,
                }),
                partial_args: String::new(),
                partial_snapshot: None,
                streaming_field: Some("command".to_string()),
                running_output: String::new(),
                running_output_line_count: 0,
                last_output_line_count: 0,
                result: None,
            });

        self.exit_shell_mode();
        self.log_view.auto_scroll = true;

        // Spawn the subprocess asynchronously, reusing the same execution
        // infrastructure as agent tools (SubprocessCommand + ToolCallContext).
        let tx = self.app_event_tx();
        let ctx = crate::agent::types::ToolCallContext {
            id: call_id.clone(),
            tx: Some(tx.clone()),
            hooks: std::collections::HashMap::new(),
            hook_ipc: crate::hooks::HookIpcPublisherHandle::disabled(),
            session_id: String::new(),
            cancel_rx: None,
            python_repl: None,
        };

        let selected_shell = self.shell.selected;
        self.runtime.pending_shell_handle = Some(tokio::spawn(async move {
            let cmd = match selected_shell {
                ShellKind::Bash => crate::agent::tools::subprocess::SubprocessCommand::new("sh")
                    .arg("-c")
                    .arg(&command),
                #[cfg(windows)]
                ShellKind::Cmd => {
                    crate::agent::tools::subprocess::SubprocessCommand::new("cmd.exe")
                        .arg("/D")
                        .arg("/S")
                        .arg("/C")
                        .raw_arg(format!("\"{command}\""))
                }
                #[cfg(windows)]
                ShellKind::PowerShell => {
                    crate::agent::tools::powershell::powershell_subprocess(&command)
                }
            };

            let result = cmd.current_dir(&cwd).run(ctx).await;
            let _ = tx.send(AppEvent::ShellComplete { call_id, result });
        }));
    }

    /// True when the input is a single line beginning with `/`.
    pub fn in_slash_mode(&self) -> bool {
        let lines = self.textarea.lines();
        lines.len() == 1 && lines[0].trim_start().starts_with('/')
    }

    /// Resolve which slash-command text should execute when Enter is pressed.
    ///
    /// If a completion row is highlighted, prefer its `complete_to` text so
    /// partial inputs like `/mo` execute the selected command immediately.
    pub fn slash_submit_text(&self) -> Option<String> {
        let lines = self.textarea.lines();
        if lines.len() != 1 {
            return None;
        }

        let raw = lines[0].trim().to_string();
        if !raw.starts_with('/') {
            return None;
        }

        if let Some(item) = self
            .completion
            .completions
            .get(self.completion.completion_selected)
            && !item.loading
            && !item.complete_to.is_empty()
        {
            return Some(item.complete_to.trim_end().to_string());
        }

        Some(raw)
    }

    /// Handle `Esc` in normal chat-input mode (outside shell/selection).
    ///
    /// Priority order is intentional:
    /// 1) cancel pending ask
    /// 2) cancel slash-command input/completion
    /// 3) cancel provider-name input
    /// 4) cancel Ollama endpoint input
    /// 5) cancel Open WebUI setup input
    /// 6) cancel login flow
    /// 7) when streaming, show a Ctrl-C hint instead of aborting
    /// 8) when idle, clear non-empty input
    pub fn handle_escape_in_chat_mode(&mut self) {
        if self.is_stepping() {
            // Clean up any in-flight ask_user UI state before cancelling.
            if self.has_pending_ask() {
                self.ask_user.pending = None;
                self.ask_user.freeform_mode = false;
                self.exit_selection_mode();
            }
            self.cancel_stepping();
        } else if self.has_pending_ask() {
            self.cancel_pending_ask();
        } else if self.in_slash_mode() {
            self.reset_textarea();
        } else if self.selection.kind == Some(SelectionKind::ConfirmProviderRemoval) {
            self.exit_selection_mode();
            self.clear_pending_provider_removal();
        } else if self.provider.setup_step != ProviderSetupStep::Idle {
            self.cancel_setup_input();
        } else if self.login.active {
            self.cancel_login();
        } else if self.streaming() {
            // Esc no longer aborts the agent loop — use Ctrl-C for that.
            self.show_streaming_abort_hint();
        } else {
            // Idle: clear input if non-empty, no-op if empty (exception to
            // the feedback invariant — base state with nothing to dismiss).
            let input_is_empty = self
                .textarea
                .lines()
                .iter()
                .all(|line| line.trim().is_empty());
            if !input_is_empty {
                self.reset_textarea();
            }
        }
    }

    // ── Completion helpers ────────────────────────────────────────────────────

    /// Recompute the completion list from the current textarea content and
    /// cached model list. Call this after every keystroke.
    pub fn update_completions(&mut self) {
        let cwd = self.session.current_cwd.clone();
        let active_agent = self.resolve_current_agent().cloned();
        let active_skills =
            crate::agents::select_invokable_skills(&self.loaded_skills, active_agent.as_ref());
        self.completion.update(
            &self.textarea,
            &active_skills,
            self.provider.thinking_supported,
            &self.provider.instances,
            &cwd,
        );
    }

    /// Returns true if a model-list fetch should be triggered now.
    /// Returns true when a model-list fetch should be triggered automatically.
    ///
    /// Fires when no fetch is already in-flight and the model list has not yet
    /// been populated.  This covers two cases:
    /// 1. No model configured — the list is needed so the user can pick one.
    /// 2. Model configured — the fetch is still beneficial because it populates
    ///    the Copilot model metadata cache (context-window size, vendor) from
    ///    the live API, which otherwise falls back to the hard-coded table.
    ///
    /// Does not trigger when no provider has been selected — on a clean
    /// install the login menu is shown instead.
    pub fn should_auto_query_model(&self) -> bool {
        self.provider.provider_selected
            && !self.completion.models_loading
            && self.completion.available_models.is_none()
            && self.selection.kind != Some(SelectionKind::Model)
    }

    pub fn should_fetch_models(&self) -> bool {
        if self.completion.available_models.is_some()
            || self.completion.models_loading
            || self.completion.model_fetch_error.is_some()
        {
            return false;
        }
        let lines = self.textarea.lines();
        lines.len() == 1 && lines[0].trim_start().starts_with("/model ")
    }

    /// Spawn a background task to fetch the model list from the provider.
    pub fn start_model_fetch(&mut self, provider: &DynProvider) {
        // Proactive token refresh check before fetching models
        if self.check_token_preflight(RetryTarget::ModelFetch) {
            // Refresh triggered; fetch will be retried after refresh completes
            return;
        }

        self.completion.models_loading = true;
        self.completion.model_fetch_error = None;
        let future = provider.list_models();
        let tx = self.app_event_tx();
        tokio::spawn(async move {
            let result = future.await;
            let _ = tx.send(AppEvent::ModelsReady(result));
        });
    }

    /// Store a freshly fetched model list (or error) and refresh completions.
    pub fn apply_model_list(&mut self, result: Result<Vec<String>, crate::llm::ProviderError>) {
        self.completion.models_loading = false;
        match result {
            Ok(models) => {
                self.completion.available_models = Some(models);
                self.completion.model_fetch_error = None;
            }
            Err(e) => {
                let is_unauthorized = e.kind == crate::llm::ProviderErrorKind::Unauthorized;

                if is_unauthorized && self.trigger_auth_refresh(RetryTarget::ModelFetch) {
                    // Refresh triggered; retry will happen automatically after refresh completes
                } else {
                    let provider_label = active_provider_display_name(
                        &self.provider.current_instance.id,
                        &self.provider.instances,
                    );
                    self.completion.model_fetch_error =
                        Some(format_provider_error_for_display(&provider_label, &e));
                }
            }
        }
        self.update_completions();

        // If no model is configured and the fetch succeeded, open the model
        // picker automatically so the user can choose one.  On a fresh install
        // (no provider selected), redirect to the login menu instead.
        if self.provider.current_instance.model.is_none()
            && self.completion.available_models.is_some()
            && !self.selection.active
        {
            if !self.provider.provider_selected {
                self.enter_login_selection_mode();
            } else {
                self.enter_model_selection_mode();
            }
            return;
        }

        if self.selection.active && self.selection.kind == Some(SelectionKind::Model) {
            if let Some(err) = &self.completion.model_fetch_error {
                let items = vec![completion::CompletionItem::error_indicator(err)];
                self.set_selection_items(items);
            } else {
                let items: Vec<_> = self
                    .completion
                    .available_models
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(|m| completion::CompletionItem::from_model(m))
                    .collect();
                if !items.is_empty() {
                    self.set_selection_items(items);
                    if self.selection.query.trim().is_empty() {
                        self.select_current_default();
                    }
                }
            }
        }
    }

    /// Navigate the completion selection down (wraps around).
    pub fn completion_select_next(&mut self) {
        self.completion.select_next();
    }

    /// Navigate the completion selection up (wraps around).
    pub fn completion_select_prev(&mut self) {
        self.completion.select_prev();
    }

    /// Replace the textarea with the selected item's `complete_to` text and
    /// move the cursor to the end of the line. No-ops on loading indicators.
    ///
    /// For `@<file>` completions, replaces only the `@` token portion of the
    /// input rather than the entire textarea, preserving surrounding text and
    /// keeping the `@` prefix so the file is injected on submit.
    pub fn apply_completion(&mut self) {
        self.apply_completion_inner(true);
    }

    /// Like [`apply_completion`] but drops the `@` prefix so the completed
    /// path becomes plain text (no file injection on submit). Only meaningful
    /// for `@<file>` completions; behaves identically for other completions.
    pub fn apply_completion_path_only(&mut self) {
        self.apply_completion_inner(false);
    }

    /// Shared implementation for [`apply_completion`] and
    /// [`apply_completion_path_only`].
    ///
    /// When `preserve_at` is true and the textarea has an `@` token, the
    /// `@` is kept so the file is injected on submit. When `false`, the `@`
    /// is dropped and only the raw path remains.
    fn apply_completion_inner(&mut self, preserve_at: bool) {
        let item = match self
            .completion
            .completions
            .get(self.completion.completion_selected)
        {
            Some(i) if !i.loading && !i.hint && !i.complete_to.is_empty() => i,
            _ => return,
        };

        let lines: Vec<String> = self.textarea.lines().to_vec();
        let input = lines.join("\n");

        // Check if the textarea contains an @ token that triggered file completions.
        if let Some(range) = Self::find_at_token(&input) {
            let completed_path = &item.complete_to;
            let new_text = if preserve_at {
                format!(
                    "{}@{}{}",
                    &input[..range.0],
                    completed_path,
                    &input[range.1..]
                )
            } else {
                format!(
                    "{}{}{}",
                    &input[..range.0],
                    completed_path,
                    &input[range.1..]
                )
            };
            self.set_composer_text(&new_text);
        } else {
            // Standard completion: replace entire textarea.
            let text = item.complete_to.clone();
            self.set_composer_text(&text);
        }

        self.textarea.move_cursor(CursorMove::End);
        self.update_completions();
    }

    /// Find the byte range of the last `@<path>` token in `input`.
    ///
    /// Returns `(start, end)` where `start` is the position of `@` and `end`
    /// is the position after the end of the path fragment.  The token must be
    /// preceded by start-of-string or ASCII whitespace.
    fn find_at_token(input: &str) -> Option<(usize, usize)> {
        let bytes = input.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        let mut result: Option<(usize, usize)> = None;

        while i < len {
            if bytes[i] == b'@' {
                let preceded_by_space = i == 0 || bytes[i - 1].is_ascii_whitespace();
                if preceded_by_space && i + 1 < len {
                    let start = i;
                    let mut end = i + 1;
                    while end < len && !bytes[end].is_ascii_whitespace() && bytes[end] != b'"' {
                        end += 1;
                    }
                    result = Some((start, end));
                    i = end;
                    continue;
                }
            }
            i += 1;
        }

        result
    }

    // ── Step-back navigation ──────────────────────────────────────────────────

    /// Replace the textarea while preserving its logical line boundaries.
    fn restore_textarea_content(&mut self, text: &str) {
        self.set_composer_text(text);
    }

    /// Returns the event indices (into the committed event log) of all
    /// step-back boundaries: `UserMessage` events and `ToolResult` events
    /// for `ask_user` (user answers to in-turn questions), in order.
    pub(crate) fn step_boundaries(&self) -> Vec<usize> {
        let Some(ss) = self.session.session_state.as_ref() else {
            return Vec::new();
        };
        ss.events()
            .iter()
            .enumerate()
            .filter_map(|(i, ev)| match ev {
                SessionEvent::UserMessage { .. } => Some(i),
                SessionEvent::ToolResult { name, .. } if name == "ask_user" => Some(i),
                _ => None,
            })
            .collect()
    }

    /// Returns true when step-back navigation is currently active.
    pub(crate) fn is_stepping(&self) -> bool {
        self.step_back.is_stepping()
    }

    /// Step back to the previous step boundary (user message or ask_user answer).
    ///
    /// On the first call, saves the current input field content so it can be
    /// restored on cancel.  No-op when the agent loop is active or there are no
    /// boundaries.
    pub(crate) fn step_back(&mut self) {
        if self.runtime.is_running() {
            return;
        }
        let boundaries = self.step_boundaries();
        if boundaries.is_empty() {
            return;
        }
        // Clear any in-flight ask_user UI from a previous step before
        // repopulating with the new boundary.
        if self.has_pending_ask() && self.ask_user.reply.is_none() {
            self.ask_user.pending = None;
            self.ask_user.freeform_mode = false;
            self.exit_selection_mode();
        }
        let current = self.step_back.cursor;
        let new_cursor = match current {
            None => {
                // Save current input before first step
                self.step_back.save_input(self.textarea.lines().join("\n"));
                // Step to the last UserMessage
                *boundaries.last().unwrap()
            }
            Some(cur) => {
                // Find the boundary strictly before cur
                match boundaries.iter().rev().find(|&&i| i < cur) {
                    Some(&i) => i,
                    None => return, // Already at the earliest boundary
                }
            }
        };
        self.step_back.cursor = Some(new_cursor);
        self.repopulate_input_from_cursor();
        self.scroll_to_step_cursor();
        self.log_view.invalidate();
    }

    /// Step forward toward the next step boundary.
    ///
    /// When stepping past the end, clears step state and restores the saved
    /// input.  No-op when the agent loop is active.
    pub(crate) fn step_forward(&mut self) {
        if self.runtime.is_running() {
            return;
        }
        let Some(cur) = self.step_back.cursor else {
            return;
        };
        // Clear any in-flight ask_user UI from a previous step before
        // repopulating with the new boundary.
        if self.has_pending_ask() && self.ask_user.reply.is_none() {
            self.ask_user.pending = None;
            self.ask_user.freeform_mode = false;
            self.exit_selection_mode();
        }
        let boundaries = self.step_boundaries();
        match boundaries.iter().find(|&&i| i > cur) {
            Some(&next) => {
                self.step_back.cursor = Some(next);
                self.repopulate_input_from_cursor();
                self.scroll_to_step_cursor();
                self.log_view.invalidate();
            }
            None => {
                // Past the end — cancel stepping
                self.cancel_stepping();
            }
        }
    }

    /// Cancel step-back mode, restoring the original input and full view.
    pub(crate) fn cancel_stepping(&mut self) {
        if let Some(saved) = self.step_back.cancel() {
            self.restore_textarea_content(&saved);
        }
        self.log_view.auto_scroll = true;
        self.log_view.invalidate();
    }

    /// Repopulate the input field with the user-provided content at the
    /// current step cursor position (user message text or ask_user answer).
    ///
    /// For `ask_user` tool results, instead of populating the textarea,
    /// restores the full ask_user prompt UI so the user can answer fresh.
    fn repopulate_input_from_cursor(&mut self) {
        let Some(idx) = self.step_back.cursor else {
            return;
        };
        let Some(ss) = self.session.session_state.as_ref() else {
            return;
        };
        match ss.events().get(idx) {
            Some(SessionEvent::UserMessage { content, .. }) => {
                let text = content.clone();
                self.restore_textarea_content(&text);
            }
            Some(SessionEvent::ToolResult { id, name, .. }) if name == "ask_user" => {
                // Find the preceding ToolCall with matching id to get the
                // question and options.
                let tool_call_args = ss.events()[..idx].iter().rev().find_map(|ev| match ev {
                    SessionEvent::ToolCall {
                        id: tid,
                        name: tname,
                        args,
                        ..
                    } if tid == id && tname == "ask_user" => Some(args.clone()),
                    _ => None,
                });
                if let Some(args) = tool_call_args {
                    self.restore_ask_user_from_step(&args);
                }
            }
            _ => {}
        }
    }

    /// Adjust the scroll position so the step cursor boundary is visible with
    /// context on both sides.
    fn scroll_to_step_cursor(&mut self) {
        self.log_view.auto_scroll = false;
        // The exact line count for the kept portion is not known until render
        // time; we set auto_scroll to false and let the render path handle
        // final clamping.  For now, a coarse approximation: scroll to the end
        // of the kept portion.  The render path will center it properly.
        self.log_view.log_scroll = usize::MAX; // will be clamped in draw
    }

    /// Commit the step: create a new branched session from events up to (but
    /// not including) the step cursor, plus the current textarea content as a
    /// new `UserMessage`.  Switches the active session to the branch.
    ///
    /// Returns the new `UserMessage` content, or `None` if not in step mode or
    /// session state is unavailable.
    pub(crate) fn commit_step_branch(&mut self) -> Option<String> {
        let idx = self.step_back.cursor?;
        let new_content = self.textarea.lines().join("\n");
        if new_content.trim().is_empty() {
            return None;
        }

        let events: Vec<SessionEvent> = {
            let ss = self.session.session_state.as_ref()?;
            ss.events()[..idx].to_vec()
        };

        let cwd = self.session.current_cwd.clone();
        let new_session_id = self
            .session
            .session_store
            .as_mut()
            .and_then(|store| store.create_session_from_events(&cwd, &events).ok());

        // Switch active session
        if let Some(ref session_id) = new_session_id
            && let Some(store) = &self.session.session_store
            && let Ok(log) = store.load_events(session_id)
        {
            self.features.restore(&events);
            self.session.current_session_id = Some(session_id.clone());
            self.session.session_state =
                Some(crate::session_state::SessionState::from_event_log(log));
            self.session.live_turn = crate::live_turn::LiveTurnState::new();
            self.session.pending_turn_events.clear();
        }

        // The branch is a new display projection whose generation counter
        // starts over. Reset the per-message render cache as well as the
        // layout cache; otherwise entries from the old session can be reused
        // when their message indices and generation values happen to match.
        self.step_back.clear();
        self.log_view.reset_for_session();

        Some(new_content)
    }

    /// Copy the last assistant response to the system clipboard.
    ///
    /// Prefers the currently streaming (live turn) assistant content; falls
    /// back to the last committed assistant message.  Silently does nothing
    /// if there is no assistant content to copy.
    pub fn copy_last_assistant_response(&mut self) {
        let text = if self.session.live_turn.has_assistant_content() {
            self.session.live_turn.assistant_content.clone()
        } else if let Some(ss) = self.session.session_state.as_ref() {
            let msgs = ss.display_messages();
            msgs.iter()
                .rev()
                .find(|m| m.role == crate::llm::Role::Assistant)
                .map(|m| m.content.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };

        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }

        match crate::clipboard::set_clipboard(&text) {
            Ok(()) => {
                log::debug!("copied {} bytes to clipboard via OSC 52", text.len());
                self.agent_turn
                    .set_status(Some(StreamingStatus::CompletedMessage(
                        "📋 Copied to clipboard.".to_string(),
                    )));
            }
            Err(e) => {
                log::debug!("clipboard copy failed: {e}");
            }
        }
    }
}

/// Return a sort key for session scope: 0 = local, 1 = similar, 2 = foreign.
fn session_scope(session_cwd: &str, current_cwd: &str, current_folder: &str) -> u8 {
    if session_cwd == current_cwd {
        0 // local
    } else if !current_folder.is_empty() && folder_name(session_cwd) == Some(current_folder) {
        1 // similar
    } else {
        2 // foreign
    }
}

/// Return a human-readable scope label for a session.
fn session_scope_label(session_cwd: &str, current_cwd: &str, current_folder: &str) -> &'static str {
    if session_cwd == current_cwd {
        "local"
    } else if !current_folder.is_empty() && folder_name(session_cwd) == Some(current_folder) {
        "similar"
    } else {
        "foreign"
    }
}

/// Extract the final path component as `Some(&str)`, or `None` for empty/"." paths.
fn folder_name(path: &str) -> Option<&str> {
    let p = std::path::Path::new(path);
    let name = p.file_name()?.to_str()?;
    if name.is_empty() || name == "." || name == ".." {
        None
    } else {
        Some(name)
    }
}

#[cfg(test)]
mod tests {
    use super::{App, StreamingStatus, format_provider_error_for_display};
    use crate::{
        agent::{
            AgentActivity, AgentLoopConfig,
            types::{AskRequest, AskUserOption, AskUserResponse},
        },
        app_event::AppEvent,
        llm::{Message, ProviderError, Role},
        provider_instance::{ApiType, BackendPreset, ProviderInstance},
        provider_manager::{PendingProviderSetup, SetupInputKind},
        session_event::SessionEvent,
        thinking::ThinkingLevel,
    };

    fn make_app() -> App {
        let instance =
            crate::provider_instance::ProviderInstance::new("openai", BackendPreset::OpenAi);
        App::new(
            instance,
            "gpt-4o",
            ThinkingLevel::Off,
            AgentLoopConfig {
                tools: Default::default(),
                file_tracker: std::sync::Arc::new(std::sync::Mutex::new(
                    crate::agent::FileTracker::new(),
                )),
                tool_output_log: std::sync::Arc::new(std::sync::Mutex::new(
                    crate::agent::ToolOutputLog::new("test-session"),
                )),
                session_events: vec![],
                current_model: "gpt-4o".to_string(),
                auto_compaction_enabled: true,
                manual_compaction_requested: false,
                manual_compaction_instructions: None,
                executor: std::sync::Arc::new(crate::agent::DefaultToolExecutor::new()),
                system_prompt: None,
                hooks: std::collections::HashMap::new(),
                hook_ipc: crate::hooks::HookIpcPublisherHandle::disabled(),
                session_id: String::new(),
            },
            crate::config::DisplayConfig::default(),
            crate::config::ThrobberConfig::default(),
            crate::features::FeatureState::default(),
        )
    }

    fn install_test_agent_task(
        app: &mut App,
    ) -> tokio::sync::watch::Receiver<crate::agent::CancelLevel> {
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(crate::agent::CancelLevel::None);
        app.runtime
            .set_agent_handle(crate::agent::runner::AgentHandle::pending_for_test(
                cancel_tx,
            ));
        cancel_rx
    }

    #[test]
    fn ipc_inspect_without_conversation_has_null_identifiers() {
        let mut app = make_app();
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        app.apply_app_event(AppEvent::Ipc(crate::session_ipc::IpcCommand::Request {
            connection_id: 1,
            op: "inspect_session".into(),
            params: serde_json::json!({}),
            reply,
        }));
        let result = rx.try_recv().unwrap().unwrap();
        assert!(result["session_id"].is_null());
        assert!(result["log_path"].is_null());
    }

    #[test]
    fn ipc_disconnected_prompts_never_submit_or_retain_control() {
        use crate::session_ipc::IpcCommand;
        let mut app = make_app();
        let (reply, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        app.apply_app_event(AppEvent::Ipc(IpcCommand::Request {
            connection_id: 7,
            op: "post_prompt".into(),
            params: serde_json::json!({"text":"hello"}),
            reply,
        }));
        assert!(app.ipc_owner.is_none());
        assert!(app.ipc_prompt.is_none());
        let (reply, rx) = tokio::sync::oneshot::channel();
        app.apply_app_event(AppEvent::Ipc(IpcCommand::Request {
            connection_id: 7,
            op: "post_prompt".into(),
            params: serde_json::json!({"text":"hello"}),
            reply,
        }));
        assert_eq!(app.ipc_owner, Some(7));
        drop(rx);
        assert!(app.take_ipc_prompt().is_none());
        assert!(app.ipc_owner.is_none());
        let (reply, _rx) = tokio::sync::oneshot::channel();
        app.apply_app_event(AppEvent::Ipc(IpcCommand::Request {
            connection_id: 8,
            op: "post_prompt".into(),
            params: serde_json::json!({"text":"hello"}),
            reply,
        }));
        app.apply_app_event(AppEvent::Ipc(IpcCommand::Disconnect { connection_id: 8 }));
        assert!(app.ipc_prompt.is_none());
        assert!(app.ipc_owner.is_none());
    }

    #[tokio::test]
    async fn ipc_user_takeover_preserves_active_work_and_revokes_only_owner() {
        let mut app = make_app();
        app.begin_agent_turn();
        let _cancel_rx = install_test_agent_task(&mut app);
        app.ipc_owner = Some(7);
        app.ipc_turn = Some(("turn-7".into(), 0));
        app.runtime
            .queued_steering
            .push("unapplied steering".into());
        let (owner_tx, mut owner_rx) = tokio::sync::mpsc::unbounded_channel();
        let (other_tx, mut other_rx) = tokio::sync::mpsc::unbounded_channel();
        app.ipc_subscribers.push((
            7,
            crate::session_ipc::CompletionPublisher::from_sender(owner_tx),
        ));
        app.ipc_subscribers.push((
            8,
            crate::session_ipc::CompletionPublisher::from_sender(other_tx),
        ));
        app.textarea.insert_str("user takes over");
        app.take_ipc_control_for_user();
        assert!(app.streaming());
        assert!(app.runtime.is_running());
        assert!(app.user_owned);
        assert!(app.ipc_owner.is_none());
        assert!(app.ipc_turn.is_none());
        assert!(app.runtime.queued_steering.is_empty());
        let event: serde_json::Value = serde_json::from_str(&owner_rx.try_recv().unwrap()).unwrap();
        assert_eq!(event["event"], "control.revoked");
        assert_eq!(event["payload"]["turn_id"], "turn-7");
        assert!(other_rx.try_recv().is_err());
        app.apply_agent_event(crate::agent::types::AgentEvent::Done);
        assert!(
            owner_rx.try_recv().is_err(),
            "former owner must not receive completion"
        );
    }

    #[test]
    fn ipc_user_takeover_discards_pending_prompt_with_explicit_error() {
        let mut app = make_app();
        let (reply, mut reply_rx) = tokio::sync::oneshot::channel();
        app.apply_app_event(AppEvent::Ipc(crate::session_ipc::IpcCommand::Request {
            connection_id: 7,
            op: "post_prompt".into(),
            params: serde_json::json!({"text":"unsubmitted prompt"}),
            reply,
        }));
        app.textarea.insert_str("user input");
        app.take_ipc_control_for_user();
        assert!(app.take_ipc_prompt().is_none());
        assert!(app.ipc_owner.is_none());
        assert_eq!(
            reply_rx.try_recv().unwrap().unwrap_err().code,
            "control_revoked"
        );
    }

    #[test]
    fn ipc_completion_does_not_reuse_previous_answer() {
        let mut app = make_app_with_events(vec![assistant_ev("old answer")]);
        app.ipc_owner = Some(9);
        app.ipc_turn = Some(("turn-9".into(), 1));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.ipc_subscribers
            .push((9, crate::session_ipc::CompletionPublisher::from_sender(tx)));
        app.apply_agent_event(crate::agent::types::AgentEvent::Done);
        let event: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert!(event["payload"]["response"].is_null());
        assert_eq!(event["payload"]["turn_id"], "turn-9");
    }

    #[test]
    fn ipc_completion_notification_is_concise_and_omits_reasoning() {
        let mut app = make_app();
        app.apply_app_event(AppEvent::IpcNotification {
            cwd: r"\\?\C:\repo".into(),
            event: serde_json::json!({"event":"agent.completed", "payload": {
                "turn_id":"turn-1", "status":"success", "response": {"content":"answer", "thinking":"private reasoning"}, "log_path":"noisy log"
            }}),
        });
        let message = &app.ipc_notifications[0];
        assert!(message.contains("Workspace: C:\\repo"));
        assert!(message.contains("turn-1"));
        assert!(message.contains("answer"));
        assert!(!message.contains("private reasoning"));
        assert!(!message.contains("noisy log"));
    }

    #[test]
    fn fresh_app_has_no_provider_selected() {
        let app = make_app();
        assert!(
            !app.provider.provider_selected,
            "fresh App should not have a provider selected"
        );
    }

    #[test]
    fn ui_is_suspend_idle_only_in_plain_chat_idle_state() {
        let mut app = make_app();
        assert!(app.ui_is_suspend_idle());

        app.input_mode = super::InputMode::Shell;
        assert!(!app.ui_is_suspend_idle());
        app.input_mode = super::InputMode::Chat;

        app.selection.active = true;
        assert!(!app.ui_is_suspend_idle());
        app.selection.active = false;

        app.login.active = true;
        assert!(!app.ui_is_suspend_idle());
        app.login.active = false;

        app.provider.setup_step = crate::provider_manager::ProviderSetupStep::Endpoint;
        assert!(!app.ui_is_suspend_idle());
        app.provider.setup_step = crate::provider_manager::ProviderSetupStep::Idle;

        assert!(app.ui_is_suspend_idle());
    }

    #[test]
    fn should_show_resume_hint_stays_hidden_while_streaming() {
        let mut app = make_app();
        app.session.resume_available_for_cwd = true;
        assert!(app.display_is_empty());
        assert!(app.ui_is_suspend_idle());
        assert!(!app.streaming());
        assert!(app.should_show_resume_hint());

        app.begin_agent_turn();
        assert!(app.streaming());
        assert!(!app.should_show_resume_hint());
    }

    #[test]
    fn submit_chat_message_blocked_when_no_provider_selected() {
        let mut app = make_app();
        assert!(!app.provider.provider_selected);

        let provider = std::sync::Arc::new(crate::llm::test_provider::TestProvider::new())
            as std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync>;
        // Populate the textarea with a non-empty message.
        app.textarea.insert_str("hello");

        // Should push a notice rather than submit.
        let before = app.session.live_turn.notices.len();
        app.submit_chat_message(&provider);
        assert_eq!(
            app.session.live_turn.notices.len(),
            before + 1,
            "should have pushed a notice"
        );
        assert!(
            app.session
                .live_turn
                .notices
                .last()
                .unwrap()
                .content
                .contains("no provider selected"),
            "notice should mention no provider selected"
        );
        // Pending finalise should NOT be set (no real submission happened).
        assert!(!app.runtime.pending_finalize);

        // Now set provider_selected and verify submission proceeds.
        app.provider.provider_selected = true;
        app.submit_chat_message(&provider);
        // The textarea was cleared by the first call; refill.
        app.textarea.insert_str("hello again");
        app.submit_chat_message(&provider);
        assert!(
            app.runtime.pending_finalize,
            "should have triggered submission"
        );
    }

    #[test]
    fn setup_input_kind_uses_service_specific_prompts() {
        assert_eq!(
            SetupInputKind::Name.prompt_label(None),
            "provider instance name: "
        );

        let mut open_webui = ProviderInstance::new("work-webui", BackendPreset::OpenWebUi);
        open_webui.api_type = ApiType::OpenAiCompatible;
        assert_eq!(
            SetupInputKind::BaseUrl.prompt_label(Some(&open_webui)),
            "open-webui URL: "
        );
        assert_eq!(
            SetupInputKind::ApiKey.prompt_label(Some(&open_webui)),
            "open-webui token: "
        );

        let mut openrouter = ProviderInstance::new("router", BackendPreset::OpenRouter);
        openrouter.api_type = ApiType::OpenAiCompatible;
        assert_eq!(
            SetupInputKind::BaseUrl.prompt_label(Some(&openrouter)),
            "URL: "
        );
        assert_eq!(
            SetupInputKind::ApiKey.prompt_label(Some(&openrouter)),
            "OpenRouter API key: "
        );

        let mut ollama = ProviderInstance::new("gpu-box", BackendPreset::Ollama);
        ollama.api_type = ApiType::OllamaChatApi;
        assert_eq!(
            SetupInputKind::BaseUrl.prompt_label(Some(&ollama)),
            "ollama URL: "
        );

        let mut compat = ProviderInstance::new("test", BackendPreset::OpenAiCompatible);
        compat.api_type = ApiType::OpenAiCompatible;
        assert_eq!(SetupInputKind::BaseUrl.prompt_label(Some(&compat)), "URL: ");
        assert_eq!(
            SetupInputKind::ApiKey.prompt_label(Some(&compat)),
            "API key: "
        );
    }

    #[test]
    fn enter_provider_selection_mode_lists_providers_and_login_entry() {
        let mut app = make_app();
        let providers = vec![
            ProviderInstance::new("copilot", BackendPreset::Copilot),
            ProviderInstance::new("gpu-box", BackendPreset::Ollama),
            ProviderInstance::new("work-webui", BackendPreset::OpenWebUi),
        ];

        app.enter_provider_selection_mode(&providers);

        let items: Vec<_> = app
            .selection
            .items
            .iter()
            .map(|item| item.complete_to.as_str())
            .collect();

        assert!(items.contains(&"/login"));
        assert!(items.contains(&"/provider copilot"));
        assert!(items.contains(&"/provider gpu-box"));
        assert!(items.contains(&"/provider work-webui"));
    }

    #[test]
    fn enter_provider_removal_confirmation_mode_tracks_target_provider() {
        let mut app = make_app();
        let instance = ProviderInstance::new("gpu-box", BackendPreset::Ollama);

        app.enter_provider_removal_confirmation_mode(&instance);

        assert_eq!(
            app.selection.kind,
            Some(super::SelectionKind::ConfirmProviderRemoval)
        );
        assert_eq!(app.selection.title, "  Remove provider?  ");
        assert_eq!(
            app.provider
                .pending_removal
                .as_ref()
                .map(|pending| pending.id.as_str()),
            Some("gpu-box")
        );
        let items: Vec<_> = app
            .selection
            .items
            .iter()
            .map(|item| item.complete_to.as_str())
            .collect();
        assert_eq!(
            items,
            vec!["/provider_remove_confirm", "/provider_remove_cancel"]
        );
    }

    #[test]
    fn apply_selection_returns_remove_provider_confirmation() {
        let mut app = make_app();
        let instance = ProviderInstance::new("gpu-box", BackendPreset::Ollama);
        app.enter_provider_removal_confirmation_mode(&instance);
        app.selection.selected = 0;

        let result = app.apply_selection();

        assert!(matches!(
            result,
            Some(super::SelectionResult::RemoveProvider(id)) if id == "gpu-box"
        ));
    }

    #[test]
    fn apply_selection_returns_cancel_provider_removal() {
        let mut app = make_app();
        let instance = ProviderInstance::new("gpu-box", BackendPreset::Ollama);
        app.enter_provider_removal_confirmation_mode(&instance);
        app.selection.selected = 1;

        let result = app.apply_selection();

        assert!(matches!(
            result,
            Some(super::SelectionResult::CancelProviderRemoval)
        ));
    }

    #[test]
    fn clear_pending_provider_setup_clears_pending_provider_removal() {
        let mut app = make_app();
        let instance = ProviderInstance::new("gpu-box", BackendPreset::Ollama);
        app.enter_provider_removal_confirmation_mode(&instance);

        app.clear_pending_provider_setup();

        assert!(app.provider.pending_removal.is_none());
    }

    #[test]
    fn submit_pending_provider_base_url_stores_openai_compatible_endpoint() {
        let mut app = make_app();
        app.provider.pending_setup = Some(PendingProviderSetup::new("test".to_string()));
        app.set_pending_provider_backend_preset(BackendPreset::OpenAiCompatible);
        app.set_pending_provider_api_type(ApiType::OpenAiCompatible);
        app.enter_provider_endpoint_input_mode();
        app.textarea.insert_str("test");

        let url = app
            .submit_pending_provider_base_url()
            .expect("normalized endpoint url");
        assert_eq!(url, "https://test");
        assert_eq!(
            app.pending_provider_instance()
                .as_ref()
                .and_then(|p| p.base_url.as_deref()),
            Some("https://test")
        );
    }

    #[test]
    fn submit_pending_provider_base_url_stores_openrouter_endpoint() {
        let mut app = make_app();
        app.provider.pending_setup = Some(PendingProviderSetup::new("router".to_string()));
        app.set_pending_provider_backend_preset(BackendPreset::OpenRouter);
        app.set_pending_provider_api_type(ApiType::OpenAiCompatible);
        app.enter_provider_endpoint_input_mode();
        app.textarea.insert_str("openrouter.ai/api/v1");

        let url = app
            .submit_pending_provider_base_url()
            .expect("normalized openrouter url");
        assert_eq!(url, "https://openrouter.ai/api/v1");
        assert_eq!(
            app.pending_provider_instance()
                .as_ref()
                .and_then(|p| p.base_url.as_deref()),
            Some("https://openrouter.ai/api/v1")
        );
    }

    #[test]
    fn submit_pending_provider_api_key_stores_token() {
        let mut app = make_app();
        app.provider.pending_setup = Some(PendingProviderSetup::new("test".to_string()));
        app.enter_provider_api_key_input_mode();
        app.textarea.insert_str("sk-test");

        let token = app
            .submit_pending_provider_api_key()
            .expect("provider token");
        assert_eq!(token, "sk-test");
        assert_eq!(
            app.provider
                .pending_setup
                .as_ref()
                .and_then(|p| p.api_key.as_deref()),
            Some("sk-test")
        );
    }

    #[test]
    fn provider_selection_mode_reports_selected_provider_id() {
        let mut app = make_app();
        app.enter_provider_selection_mode(&[
            ProviderInstance::new("copilot", BackendPreset::Copilot),
            ProviderInstance::new("gpu-box", BackendPreset::Ollama),
        ]);
        app.selection.selected = app
            .selection
            .items
            .iter()
            .position(|item| item.complete_to == "/provider gpu-box")
            .expect("provider item present");

        assert!(app.in_provider_selection_mode());
        assert_eq!(app.selected_provider_id(), Some("gpu-box"));
    }

    #[test]
    fn enter_ollama_endpoint_freeform_mode_prefills_default_for_new_provider() {
        let mut app = make_app();
        app.provider.pending_setup = Some(PendingProviderSetup::new(String::new()));
        app.set_pending_provider_backend_preset(BackendPreset::Ollama);

        app.enter_provider_endpoint_input_mode();

        assert_eq!(
            app.textarea.lines().join(""),
            super::DEFAULT_OLLAMA_ENDPOINT
        );
    }

    #[test]
    fn enter_provider_edit_mode_prefills_existing_base_url() {
        let mut app = make_app();
        let mut instance = ProviderInstance::new("gpu-box", BackendPreset::Ollama);
        instance.base_url = Some("http://gpu-box:11434".to_string());

        app.enter_provider_edit_mode(&instance);

        assert!(app.pending_provider_setup_is_edit());
        assert_eq!(app.textarea.lines().join(""), "http://gpu-box:11434");
    }

    #[test]
    fn submit_pending_provider_api_key_keeps_existing_value_when_editing() {
        let mut app = make_app();
        let mut instance = ProviderInstance::new("work-webui", BackendPreset::OpenWebUi);
        instance.api_key = Some("sk-existing".to_string());
        app.provider.pending_setup = Some(PendingProviderSetup::from_instance(&instance));
        app.enter_provider_api_key_input_mode();

        let token = app
            .submit_pending_provider_api_key()
            .expect("provider token");
        assert_eq!(token, "sk-existing");
        assert_eq!(
            app.provider
                .pending_setup
                .as_ref()
                .and_then(|p| p.api_key.as_deref()),
            Some("sk-existing")
        );
    }

    #[test]
    fn submit_provider_name_input_slugifies_and_rejects_duplicates() {
        let mut app = make_app();
        let providers = vec![crate::provider_instance::ProviderInstance::new(
            "work-webui",
            BackendPreset::OpenWebUi,
        )];

        app.provider.pending_setup = Some(PendingProviderSetup::new(String::new()));
        app.set_pending_provider_backend_preset(BackendPreset::OpenWebUi);
        if let Some(setup) = app.provider.pending_setup.as_mut() {
            setup.base_url = Some("https://work.example.com".to_string());
        }
        app.enter_provider_name_input_mode();
        assert_eq!(app.textarea.lines().join(""), "work.example.com-open-webui");
        app.textarea = App::make_textarea();
        app.textarea.insert_str("Work WebUI");
        assert!(app.submit_provider_name_input(&providers).is_none());

        app.enter_provider_name_input_mode();
        app.textarea = App::make_textarea();
        app.textarea.insert_str("GPU Box");
        let id = app
            .submit_provider_name_input(&providers)
            .expect("new provider id");
        assert_eq!(id, "gpu-box");
        assert_eq!(
            app.provider.pending_setup.as_ref().map(|p| p.id.as_str()),
            Some("gpu-box")
        );
    }

    #[test]
    fn pending_provider_instance_uses_suggested_id_when_name_not_confirmed_yet() {
        let mut app = make_app();
        app.provider.pending_setup = Some(PendingProviderSetup::new(String::new()));
        app.set_pending_provider_backend_preset(BackendPreset::Ollama);
        app.set_pending_provider_api_type(ApiType::AnthropicCompatible);
        if let Some(setup) = app.provider.pending_setup.as_mut() {
            setup.base_url = Some("http://mydomain.com:11434".to_string());
        }

        let instance = app
            .pending_provider_instance()
            .expect("pending provider instance");
        assert_eq!(instance.id, "ollama-mydomain.com");
        assert_eq!(instance.backend_preset, BackendPreset::Ollama);
        assert_eq!(instance.api_type, ApiType::AnthropicCompatible);
    }

    #[test]
    fn enter_provider_name_input_mode_prefills_existing_name_when_editing() {
        let mut app = make_app();
        let mut instance = ProviderInstance::new("gpu-box", BackendPreset::Ollama);
        instance.base_url = Some("http://gpu-box:11434".to_string());

        app.provider.pending_setup = Some(PendingProviderSetup::from_instance(&instance));
        app.enter_provider_name_input_mode();

        assert_eq!(app.textarea.lines().join(""), "gpu-box");
    }

    #[test]
    fn enter_provider_name_input_mode_prefills_ollama_name_from_endpoint() {
        let mut app = make_app();
        app.provider.pending_setup = Some(PendingProviderSetup::new(String::new()));
        app.set_pending_provider_backend_preset(BackendPreset::Ollama);
        if let Some(setup) = app.provider.pending_setup.as_mut() {
            setup.base_url = Some("http://localhost:11434".to_string());
        }

        app.enter_provider_name_input_mode();

        assert_eq!(app.textarea.lines().join(""), "ollama-localhost");
    }

    #[test]
    fn pending_provider_instance_uses_backend_based_placeholder_id_before_url_is_known() {
        let mut app = make_app();
        app.provider.pending_setup = Some(PendingProviderSetup::new(String::new()));
        app.set_pending_provider_backend_preset(BackendPreset::Ollama);
        app.set_pending_provider_api_type(ApiType::AnthropicCompatible);

        let instance = app
            .pending_provider_instance()
            .expect("pending provider instance");
        assert_eq!(instance.id, "ollama-ollama");
        assert_eq!(instance.backend_preset, BackendPreset::Ollama);
        assert_eq!(instance.api_type, ApiType::AnthropicCompatible);
    }

    #[test]
    fn pending_provider_instance_uses_selected_service_and_api() {
        let mut app = make_app();
        app.provider.pending_setup = Some(PendingProviderSetup::new("gpu-box".to_string()));
        app.set_pending_provider_backend_preset(BackendPreset::Ollama);
        app.set_pending_provider_api_type(ApiType::AnthropicCompatible);

        let instance = app
            .pending_provider_instance()
            .expect("pending provider instance");
        assert_eq!(instance.id, "gpu-box");
        assert_eq!(instance.backend_preset, BackendPreset::Ollama);
        assert_eq!(instance.api_type, ApiType::AnthropicCompatible);
    }

    #[test]
    fn normalize_ollama_endpoint_adds_default_scheme_only_when_port_present() {
        let norm = BackendPreset::Ollama
            .def()
            .url_normalization
            .as_ref()
            .unwrap();
        assert_eq!(
            norm.normalize("gpu-box:8080"),
            Some("http://gpu-box:8080".to_string())
        );
    }

    #[test]
    fn normalize_ollama_endpoint_adds_default_port_when_scheme_present() {
        let norm = BackendPreset::Ollama
            .def()
            .url_normalization
            .as_ref()
            .unwrap();
        assert_eq!(
            norm.normalize("https://gpu-box"),
            Some("https://gpu-box:11434".to_string())
        );
    }

    #[test]
    fn normalize_ollama_endpoint_keeps_existing_scheme_and_port() {
        let norm = BackendPreset::Ollama
            .def()
            .url_normalization
            .as_ref()
            .unwrap();
        assert_eq!(
            norm.normalize("http://gpu-box:8080"),
            Some("http://gpu-box:8080".to_string())
        );
    }

    #[test]
    fn normalize_ollama_endpoint_rejects_empty_input() {
        let norm = BackendPreset::Ollama
            .def()
            .url_normalization
            .as_ref()
            .unwrap();
        assert_eq!(norm.normalize("   "), None);
    }

    // ── receive_ask_request ───────────────────────────────────────────────────

    /// When ask_user has no options, receive_ask_request must go directly into
    /// freeform mode (not selection mode).  The question is visible in the log
    /// tool call, so no selection header is needed.
    #[test]
    fn receive_ask_request_no_options_enters_freeform_mode() {
        let mut app = make_app();
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel::<AskUserResponse>();
        app.receive_ask_request(AskRequest {
            question: "What is your name?".to_string(),
            context: None,
            options: vec![],
            allow_multiple: false,
            allow_freeform: true,
            reply: reply_tx,
        });

        assert!(
            !app.selection.active,
            "selection mode should NOT be active for no-options"
        );
        assert!(
            app.ask_user_freeform_mode(),
            "freeform mode should be active"
        );
        assert!(app.has_pending_ask(), "pending ask should be set");
        assert_eq!(
            app.ask_user.pending.as_ref().map(|p| p.question.as_str()),
            Some("What is your name?")
        );
    }

    #[test]
    fn agent_done_clears_pending_ask_ui_state() {
        let mut app = make_app();
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel::<AskUserResponse>();
        app.receive_ask_request(AskRequest {
            question: "What is your name?".to_string(),
            context: None,
            options: vec![],
            allow_multiple: false,
            allow_freeform: true,
            reply: reply_tx,
        });

        app.apply_agent_event(crate::agent::types::AgentEvent::Done);

        assert!(!app.has_pending_ask());
        assert!(!app.ask_user_freeform_mode());
    }

    /// When ask_user has options and allow_freeform is true, the freeform
    /// sentinel should appear after the option items.
    #[test]
    fn receive_ask_request_with_options_and_freeform_includes_sentinel() {
        let mut app = make_app();
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel::<AskUserResponse>();
        app.receive_ask_request(AskRequest {
            question: "Choose one".to_string(),
            context: None,
            options: vec![
                AskUserOption {
                    title: "Alpha".to_string(),
                    description: None,
                },
                AskUserOption {
                    title: "Beta".to_string(),
                    description: None,
                },
            ],
            allow_multiple: false,
            allow_freeform: true,
            reply: reply_tx,
        });

        assert!(app.selection.active);
        assert_eq!(app.selection.items.len(), 3); // 2 options + freeform sentinel
        assert_eq!(app.selection.items[2].complete_to, "/ask_user_freeform");
    }

    /// When ask_user has options and allow_freeform is false, the freeform
    /// sentinel should NOT appear.
    #[test]
    fn receive_ask_request_with_options_no_freeform_omits_sentinel() {
        let mut app = make_app();
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel::<AskUserResponse>();
        app.receive_ask_request(AskRequest {
            question: "Choose one".to_string(),
            context: None,
            options: vec![
                AskUserOption {
                    title: "Alpha".to_string(),
                    description: None,
                },
                AskUserOption {
                    title: "Beta".to_string(),
                    description: None,
                },
            ],
            allow_multiple: false,
            allow_freeform: false,
            reply: reply_tx,
        });

        assert!(app.selection.active);
        assert_eq!(app.selection.items.len(), 2); // only the 2 options
        assert!(
            app.selection
                .items
                .iter()
                .all(|i| i.complete_to != "/ask_user_freeform")
        );
    }

    #[test]
    fn typing_does_not_filter_ask_user_options_without_freeform() {
        let mut app = make_app();
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel::<AskUserResponse>();
        app.receive_ask_request(AskRequest {
            question: "Choose one".to_string(),
            context: None,
            options: vec![
                AskUserOption {
                    title: "Alpha".to_string(),
                    description: None,
                },
                AskUserOption {
                    title: "Beta".to_string(),
                    description: None,
                },
            ],
            allow_multiple: false,
            allow_freeform: false,
            reply: reply_tx,
        });

        app.selection_add_char('z');

        assert!(app.selection.active);
        assert_eq!(app.selection.query, "");
        assert_eq!(
            app.selection
                .items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            ["Alpha", "Beta"]
        );
    }

    #[test]
    fn format_provider_error_uses_natural_english_and_message() {
        let err = ProviderError::server_error("OpenAI", 524, "error code: 524");
        let rendered = format_provider_error_for_display("Open WebUI", &err);
        assert_eq!(
            rendered,
            "Open WebUI timed out on the backend (524).\nProvider message: error code: 524"
        );
    }

    #[test]
    fn format_provider_error_handles_network_failures() {
        let err = ProviderError::network("Ollama", "connection refused");
        let rendered = format_provider_error_for_display("Open WebUI", &err);
        assert_eq!(
            rendered,
            "Could not reach Open WebUI.\nProvider message: connection refused"
        );
    }

    #[test]
    fn slash_submit_text_prefers_highlighted_completion() {
        let mut app = make_app();
        app.textarea.insert_str("/mo");
        app.update_completions();

        let selected = app
            .completion
            .completions
            .get(app.completion.completion_selected)
            .expect("expected at least one completion");
        assert_eq!(selected.complete_to, "/model ");
        assert_eq!(app.slash_submit_text().as_deref(), Some("/model"));
    }

    #[test]
    fn slash_submit_text_falls_back_to_raw_input_when_no_completion() {
        let mut app = make_app();
        app.textarea.insert_str("/unknown");
        app.update_completions();
        assert!(app.completion.completions.is_empty());

        assert_eq!(app.slash_submit_text().as_deref(), Some("/unknown"));
    }

    #[test]
    fn handle_escape_in_chat_mode_prefers_slash_cancel_over_stream_abort() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let mut app = make_app();
            app.begin_agent_turn();
            install_test_agent_task(&mut app);
            app.textarea.insert_str("/model gpt");

            app.handle_escape_in_chat_mode();

            assert!(
                app.streaming(),
                "streaming should remain active when ESC cancels slash input"
            );
            assert!(
                app.runtime.is_running(),
                "agent task should not be aborted when ESC cancels slash input"
            );
            assert!(
                app.textarea
                    .lines()
                    .iter()
                    .all(|line| line.trim().is_empty()),
                "slash input should be cleared"
            );
            assert!(
                !app.session
                    .live_turn
                    .notices
                    .iter()
                    .any(|m| m.content == "[agent loop aborted]"),
                "ESC slash cancel should not append an abort notice"
            );

            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn handle_escape_in_chat_mode_shows_notice_when_streaming() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let mut app = make_app();
            app.begin_agent_turn();
            install_test_agent_task(&mut app);
            app.textarea.insert_str("hello");

            app.handle_escape_in_chat_mode();

            // Esc no longer aborts the agent loop — it shows a notice.
            assert!(
                app.streaming(),
                "streaming should remain active when Esc is pressed"
            );
            assert!(
                app.runtime.is_running(),
                "agent task should not be removed by Esc"
            );
            let hint_count = |app: &App| {
                app.session
                    .live_turn
                    .notices
                    .iter()
                    .filter(|m| m.content.contains("Use Ctrl-C to abort"))
                    .count()
            };
            assert_eq!(hint_count(&app), 1, "Esc should show the abort hint once");

            // Repeated Esc presses keep a single hint.
            app.handle_escape_in_chat_mode();
            app.handle_escape_in_chat_mode();
            assert_eq!(hint_count(&app), 1, "repeated Esc must not duplicate hint");

            // The hint disappears once the agent loop ends.
            app.push_notice(Message::assistant("[notice]".to_string()));
            app.end_agent_turn();
            assert_eq!(
                hint_count(&app),
                0,
                "abort hint should be cleared when the turn ends"
            );
            assert_eq!(
                app.session.live_turn.notices.len(),
                1,
                "other notices should survive the turn end"
            );

            // Clean up.
            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn enter_and_exit_keybinding_help_leaves_draft_input_untouched() {
        let mut app = make_app();
        app.textarea =
            ratatui_textarea::TextArea::new(vec!["hello".to_string(), "world".to_string()]);

        app.enter_keybinding_help_mode();
        assert!(
            app.selection.active,
            "help should open as a selection modal"
        );
        assert_eq!(
            app.textarea.lines(),
            &["hello".to_string(), "world".to_string()]
        );

        app.exit_selection_mode();
        assert_eq!(
            app.textarea.lines(),
            &["hello".to_string(), "world".to_string()]
        );
    }

    #[test]
    fn keybinding_help_does_not_enable_selection_filter_mode() {
        let mut app = make_app();
        app.textarea = ratatui_textarea::TextArea::new(vec!["draft".to_string()]);

        app.enter_keybinding_help_mode();

        assert_eq!(
            app.selection.kind,
            Some(crate::selection_state::SelectionKind::KeybindingHelp)
        );
        assert!(
            !app.selection_filter_enabled(),
            "keyboard help should not replace the input field with a filter query"
        );
        assert_eq!(app.textarea.lines(), &["draft".to_string()]);
    }

    #[test]
    fn f1_toggles_keybinding_help_without_clearing_draft() {
        let provider: std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync> =
            std::sync::Arc::new(crate::llm::test_provider::TestProvider::new());
        let mut app = make_app();
        app.textarea = ratatui_textarea::TextArea::new(vec!["draft".to_string()]);

        let f1 = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(1),
            crossterm::event::KeyModifiers::NONE,
        );

        #[allow(unused_mut)]
        let mut _last_key_at: Option<std::time::Instant> = None;
        let first = crate::input::handle_key_event(
            &mut app,
            &provider,
            &crate::config::XiConfig::default(),
            f1,
            #[cfg(windows)]
            &mut _last_key_at,
        );
        assert!(first.is_none());
        assert_eq!(
            app.selection.kind,
            Some(crate::selection_state::SelectionKind::KeybindingHelp)
        );
        assert_eq!(app.textarea.lines(), &["draft".to_string()]);

        #[allow(unused_mut)]
        let mut _last_key_at2: Option<std::time::Instant> = None;
        let second = crate::input::handle_key_event(
            &mut app,
            &provider,
            &crate::config::XiConfig::default(),
            f1,
            #[cfg(windows)]
            &mut _last_key_at2,
        );
        assert!(second.is_none());
        assert!(!app.selection.active, "second F1 should close help");
        assert_eq!(app.textarea.lines(), &["draft".to_string()]);
    }

    #[test]
    fn f2_opens_and_closes_context_reader_without_clearing_draft() {
        let provider: std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync> =
            std::sync::Arc::new(crate::llm::test_provider::TestProvider::new());
        let mut app = make_app();
        app.agent_config.system_prompt = Some("current prompt".into());
        app.textarea = ratatui_textarea::TextArea::new(vec!["draft".to_string()]);
        app.log_view.log_scroll = 7;
        app.log_view.auto_scroll = false;

        let f2 = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::F(2),
            crossterm::event::KeyModifiers::NONE,
        );
        let esc = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        );
        #[allow(unused_mut)]
        let mut last_key_at: Option<std::time::Instant> = None;
        let _ = &last_key_at;
        let dispatch =
            |app: &mut App, key, #[cfg(windows)] last_key_at: &mut Option<std::time::Instant>| {
                crate::input::handle_key_event(
                    app,
                    &provider,
                    &crate::config::XiConfig::default(),
                    key,
                    #[cfg(windows)]
                    last_key_at,
                )
            };

        assert!(
            dispatch(
                &mut app,
                f2,
                #[cfg(windows)]
                &mut last_key_at
            )
            .is_none()
        );
        assert!(app.context_view.active);
        assert!(
            dispatch(
                &mut app,
                esc,
                #[cfg(windows)]
                &mut last_key_at
            )
            .is_none()
        );
        assert!(!app.context_view.active);
        assert_eq!(app.log_view.log_scroll, 7);
        assert!(!app.log_view.auto_scroll);
        assert_eq!(app.textarea.lines(), &["draft".to_string()]);

        assert!(
            dispatch(
                &mut app,
                f2,
                #[cfg(windows)]
                &mut last_key_at
            )
            .is_none()
        );
        assert!(app.context_view.active);
        assert!(
            dispatch(
                &mut app,
                f2,
                #[cfg(windows)]
                &mut last_key_at
            )
            .is_none()
        );
        assert!(!app.context_view.active);
    }

    #[test]
    fn escape_closes_keybinding_help_while_streaming() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let mut app = make_app();
            app.begin_agent_turn();
            install_test_agent_task(&mut app);
            app.textarea = ratatui_textarea::TextArea::new(vec!["draft".to_string()]);
            app.enter_keybinding_help_mode();

            let key = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::NONE,
            );
            #[allow(unused_mut)]
            let mut _last_key_at3: Option<std::time::Instant> = None;
            let dispatch = crate::input::handle_key_event(
                &mut app,
                &(std::sync::Arc::new(crate::llm::test_provider::TestProvider::new())
                    as std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync>),
                &crate::config::XiConfig::default(),
                key,
                #[cfg(windows)]
                &mut _last_key_at3,
            );

            assert!(dispatch.is_none());
            assert!(!app.selection.active, "Esc should close keybinding help");
            assert!(
                app.streaming(),
                "closing help should not stop the agent loop"
            );
            assert_eq!(app.textarea.lines(), &["draft".to_string()]);
            assert!(
                app.session
                    .live_turn
                    .notices
                    .iter()
                    .all(|m| !m.content.contains("Use Ctrl-C to abort")),
                "closing help should not show the streaming abort hint"
            );

            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn runner_cancellation_commits_partial_turn_and_next_turn_clears_abort_status() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let path = tmp.path().join("session.jsonl");

            let mut app = make_app();
            app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
                crate::event_log::EventLog::load(&path).expect("load event log"),
            ));
            app.session.live_turn.assistant_content = "partial".to_string();
            app.begin_agent_turn();
            install_test_agent_task(&mut app);

            app.apply_agent_event(crate::agent::types::AgentEvent::TurnEnd);
            app.apply_agent_event(crate::agent::types::AgentEvent::Cancelled);

            let display = app
                .session
                .session_state
                .as_ref()
                .expect("session state")
                .display_messages();
            assert!(
                display
                    .iter()
                    .any(|m| m.role == Role::Assistant && m.content == "partial")
            );
            assert!(matches!(
                app.agent_turn.status,
                Some(StreamingStatus::CompletedMessage(ref s)) if s == "[agent loop aborted]"
            ));

            let provider: std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync> =
                std::sync::Arc::new(crate::llm::test_provider::TestProvider::new());
            app.launch_turn(&provider);
            assert!(matches!(
                app.agent_turn.status,
                Some(StreamingStatus::Waiting)
            ));
        });
    }

    #[test]
    fn hard_abort_requests_runner_cancellation_without_using_activity_state() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let mut app = make_app();
            app.begin_agent_turn();
            let cancel_rx = install_test_agent_task(&mut app);
            app.session.live_turn.tool_entries.push(crate::live_turn::LiveToolEntry {
                id: "call_pending".to_string(),
                name: "bash".to_string(),
                args: serde_json::json!({}),
                partial_args: String::new(),
                partial_snapshot: None,
                streaming_field: None,
                running_output: String::new(),
                running_output_line_count: 0,
                last_output_line_count: 0,
                result: None,
            });

            app.request_hard_abort();

            assert!(app.runtime.is_running(), "hard abort must leave termination to the runner");
            assert_eq!(app.runtime.abort_stage, crate::agent::CancelLevel::HardAbort);
            assert_eq!(*cancel_rx.borrow(), crate::agent::CancelLevel::HardAbort);
            assert!(matches!(
                app.agent_turn.status,
                Some(StreamingStatus::Message(ref s)) if s == "[Aborting… Press Ctrl-C again to force kill]"
            ));
            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn force_kill_status_stays_pending_while_tool_is_running() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let mut app = make_app();
            app.begin_agent_turn();
            let cancel_rx = install_test_agent_task(&mut app);
            app.session
                .live_turn
                .tool_entries
                .push(crate::live_turn::LiveToolEntry {
                    id: "call_1".to_string(),
                    name: "find_files".to_string(),
                    args: serde_json::json!({"pattern": "**/*"}),
                    partial_args: String::new(),
                    partial_snapshot: None,
                    streaming_field: None,
                    running_output: String::new(),
                    running_output_line_count: 0,
                    last_output_line_count: 0,
                    result: None,
                });

            app.request_force_kill();

            assert!(app.streaming());
            assert!(app.runtime.is_running());
            assert_eq!(*cancel_rx.borrow(), crate::agent::CancelLevel::ForceKill);
            assert!(matches!(
                app.agent_turn.status,
                Some(StreamingStatus::Message(ref s))
                    if s == "[Force abort requested; waiting for current tool to stop]"
            ));

            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn enter_during_hard_abort_preserves_input_and_does_not_steer() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let mut app = make_app();
            app.begin_agent_turn();
            install_test_agent_task(&mut app);
            app.runtime.abort_stage = crate::agent::CancelLevel::HardAbort;
            app.session
                .live_turn
                .tool_entries
                .push(crate::live_turn::LiveToolEntry {
                    id: "call_1".to_string(),
                    name: "find_files".to_string(),
                    args: serde_json::json!({"pattern": "**/*"}),
                    partial_args: String::new(),
                    partial_snapshot: None,
                    streaming_field: None,
                    running_output: String::new(),
                    running_output_line_count: 0,
                    last_output_line_count: 0,
                    result: None,
                });
            app.textarea.insert_str("keep this prompt");

            let provider: std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync> =
                std::sync::Arc::new(crate::llm::test_provider::TestProvider::new());
            let enter = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            );
            #[allow(unused_mut)]
            let mut _last_key_at: Option<std::time::Instant> = None;
            let result = crate::input::handle_key_event(
                &mut app,
                &provider,
                &crate::config::XiConfig::default(),
                enter,
                #[cfg(windows)]
                &mut _last_key_at,
            );

            assert!(result.is_none());
            assert_eq!(app.textarea.lines().join("\n"), "keep this prompt");
            assert!(app.runtime.queued_steering.is_empty());
            assert!(matches!(
                app.agent_turn.status,
                Some(StreamingStatus::Message(ref s))
                    if s == "[Abort requested; wait for the agent to stop before submitting]"
            ));

            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn ctrl_d_waits_for_running_tool_before_graceful_quit() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let mut app = make_app();
            app.begin_agent_turn();
            app.agent_turn
                .set_activity(crate::agent::AgentActivity::LocalWork);
            install_test_agent_task(&mut app);
            app.session
                .live_turn
                .tool_entries
                .push(crate::live_turn::LiveToolEntry {
                    id: "call_1".to_string(),
                    name: "find_files".to_string(),
                    args: serde_json::json!({"pattern": "**/*"}),
                    partial_args: String::new(),
                    partial_snapshot: None,
                    streaming_field: None,
                    running_output: String::new(),
                    running_output_line_count: 0,
                    last_output_line_count: 0,
                    result: None,
                });
            let provider: std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync> =
                std::sync::Arc::new(crate::llm::test_provider::TestProvider::new());
            let ctrl_d = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('d'),
                crossterm::event::KeyModifiers::CONTROL,
            );
            #[allow(unused_mut)]
            let mut _last_key_at: Option<std::time::Instant> = None;
            for _ in 0..2 {
                let result = crate::input::handle_key_event(
                    &mut app,
                    &provider,
                    &crate::config::XiConfig::default(),
                    ctrl_d,
                    #[cfg(windows)]
                    &mut _last_key_at,
                );
                assert!(result.is_none(), "Ctrl-D must keep the UI event loop alive");
            }

            assert!(app.runtime.pending_graceful_quit);
            assert!(app.runtime.is_running());
            assert_eq!(
                app.runtime.abort_stage,
                crate::agent::CancelLevel::HardAbort
            );

            app.apply_agent_event(crate::agent::types::AgentEvent::Cancelled);
            assert!(!app.runtime.is_running());
            assert!(app.runtime.pending_graceful_quit);

            app.runtime.pending_graceful_quit = false;
        });
    }

    #[test]
    fn request_hard_abort_without_running_tool_leaves_cleanup_to_runner() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let mut app = make_app();
            app.session.live_turn.assistant_content = "partial".to_string();
            app.begin_agent_turn();
            let cancel_rx = install_test_agent_task(&mut app);

            app.request_hard_abort();

            assert!(app.runtime.is_running(), "runner owns task termination");
            assert_eq!(*cancel_rx.borrow(), crate::agent::CancelLevel::HardAbort);
            assert!(matches!(
                app.agent_turn.status,
                Some(StreamingStatus::Message(ref s)) if s == "[Aborting… Press Ctrl-C again to force kill]"
            ));
            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn submit_does_not_duplicate_user_message_in_display_projection() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let path = tmp.path().join("session.jsonl");

            let mut app = make_app();
            app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
                crate::event_log::EventLog::load(&path).expect("load event log"),
            ));
            app.textarea.insert_str("hello");

            let provider: std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync> =
                std::sync::Arc::new(crate::llm::test_provider::TestProvider::new());

            app.submit(&provider);

            let combined = app.display_messages_combined();
            let matching = combined
                .iter()
                .filter(|m| m.role == Role::User && m.content == "hello")
                .count();
            assert_eq!(matching, 1, "user message should appear once in display");

            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn turn_end_rebuild_replaces_transient_output_without_duplication() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");

        let mut app = make_app();
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load event log"),
        ));

        app.append_event_immediate(crate::session_event::SessionEvent::UserMessage {
            content: "hello".to_string(),
            timestamp: 1,
        });

        app.apply_agent_event(crate::agent::types::AgentEvent::TextToken {
            text: "hi".to_string(),
            phase: crate::llm::AssistantPhase::Final,
        });
        app.apply_agent_event(crate::agent::types::AgentEvent::ToolCallStart {
            id: "call_1".to_string(),
            name: "read_file".to_string(),
            args: serde_json::json!({"path": "src/main.rs"}),
        });
        app.apply_agent_event(crate::agent::types::AgentEvent::ToolCallEnd {
            id: "call_1".to_string(),
            result: crate::agent::types::ToolResult::ok_str("ok"),
        });
        app.apply_agent_event(crate::agent::types::AgentEvent::TurnEnd);

        let combined = app.display_messages_combined();
        let assistant_matching = combined
            .iter()
            .filter(|m| m.role == Role::Assistant && m.content == "hi")
            .count();
        assert_eq!(assistant_matching, 1, "assistant output should appear once");

        let tool_call_matching = combined
            .iter()
            .filter(|m| m.role == Role::ToolCall && m.tool_call_id.as_deref() == Some("call_1"))
            .count();
        assert_eq!(tool_call_matching, 1, "tool call should appear once");

        let tool_result_matching = combined
            .iter()
            .filter(|m| m.role == Role::ToolResult && m.tool_call_id.as_deref() == Some("call_1"))
            .count();
        assert_eq!(tool_result_matching, 1, "tool result should appear once");
    }

    #[test]
    fn parallel_tool_batch_keeps_results_next_to_their_intents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");

        let mut app = make_app();
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load event log"),
        ));

        // Parallel execution emits every intent (ToolCallStart) before any
        // result (ToolCallEnd).
        for id in ["call_1", "call_2"] {
            app.apply_agent_event(crate::agent::types::AgentEvent::ToolCallStart {
                id: id.to_string(),
                name: "read_file".to_string(),
                args: serde_json::json!({"path": "src/main.rs"}),
            });
        }
        for id in ["call_1", "call_2"] {
            app.apply_agent_event(crate::agent::types::AgentEvent::ToolCallEnd {
                id: id.to_string(),
                result: crate::agent::types::ToolResult::ok_str(id),
            });
        }

        let order: Vec<(&str, &str)> = app
            .session
            .pending_turn_events
            .iter()
            .filter_map(|e| match e {
                crate::session_event::SessionEvent::ToolCall { id, .. } => {
                    Some(("call", id.as_str()))
                }
                crate::session_event::SessionEvent::ToolResult { id, .. } => {
                    Some(("result", id.as_str()))
                }
                _ => None,
            })
            .collect();

        assert_eq!(
            order,
            vec![
                ("call", "call_1"),
                ("result", "call_1"),
                ("call", "call_2"),
                ("result", "call_2"),
            ],
            "each result must follow its own intent, not be batched after all intents"
        );
    }

    #[test]
    fn done_does_not_duplicate_assistant_turn_after_turn_end() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");

        let mut app = make_app();
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load event log"),
        ));

        // Seed a user message (normally appended on submit).
        app.append_event_immediate(crate::session_event::SessionEvent::UserMessage {
            content: "hello".to_string(),
            timestamp: 1,
        });

        // Simulate a simple assistant turn with no tools.
        app.apply_agent_event(crate::agent::types::AgentEvent::TextToken {
            text: "hi".to_string(),
            phase: crate::llm::AssistantPhase::Final,
        });
        app.apply_agent_event(crate::agent::types::AgentEvent::TurnEnd);
        app.apply_agent_event(crate::agent::types::AgentEvent::Done);

        let log_events = app
            .session
            .session_state
            .as_ref()
            .expect("session state")
            .events()
            .to_vec();
        let assistant_count = log_events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    crate::session_event::SessionEvent::AssistantMessage { .. }
                )
            })
            .count();
        assert_eq!(assistant_count, 1, "assistant turn should be written once");
    }

    // ── Step 6: resume/export/integration paths ─────────────────────────────

    #[test]
    fn submit_initialises_session_state_even_without_session_store() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let mut app = make_app();
            app.session.session_store = None; // persistence unavailable
            app.textarea.insert_str("hello");

            let provider: std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync> =
                std::sync::Arc::new(crate::llm::test_provider::TestProvider::new());

            app.submit(&provider);

            assert!(
                app.session.session_state.is_some(),
                "submit should always initialise session_state before launching a turn"
            );

            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn resume_clears_live_turn_overlay_and_notices() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().to_string_lossy().to_string();
        let mut store = crate::session::SessionStore::open_at(tmp.path().join("sessions"))
            .expect("open session store");
        let session_id = store.create_session(&cwd).expect("create session");
        let mut log = store.load_events(&session_id).expect("load events");
        log.append_batch(&[crate::session_event::SessionEvent::UserMessage {
            content: "hello".to_string(),
            timestamp: 1,
        }])
        .expect("append event");

        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = cwd;
        app.session.live_turn.assistant_content = "streaming".to_string();
        app.session
            .live_turn
            .notices
            .push(Message::assistant("[notice]"));

        app.resume_session_by_id(&session_id);

        assert!(app.session.live_turn.assistant_content.is_empty());
        assert!(app.session.live_turn.tool_entries.is_empty());
        assert!(app.session.live_turn.notices.is_empty());
        let combined = app.display_messages_combined();
        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0].content, "hello");
    }

    #[test]
    fn session_features_persist_restore_and_reset_without_enabling_ipc() {
        use crate::features::{Feature, FeatureOverrides, FeatureState};
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().to_string_lossy().to_string();
        let store = crate::session::SessionStore::open_at(tmp.path().join("sessions")).unwrap();
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = cwd;
        app.features = FeatureState::new(
            FeatureOverrides::from([(Feature::AutoCompaction, false)]),
            FeatureOverrides::new(),
        );
        app.ensure_event_log_for_submit();
        let id = app.session.current_session_id.clone().unwrap();
        app.ensure_event_log_for_submit();
        let state = app.session.session_state.as_ref().unwrap();
        assert!(!state.feature_preferences()["auto-compaction"]);
        assert_eq!(
            state
                .events()
                .iter()
                .filter(|event| matches!(event, SessionEvent::FeaturesChanged { .. }))
                .count(),
            1
        );
        assert_eq!(state.feature_preferences().len(), 1);

        app.features = FeatureState::default();
        app.resume_session_by_id(&id);
        assert!(!app.features.enabled(Feature::AutoCompaction));
        assert!(!app.features.enabled(Feature::SessionIpc));
        app.clear_session_state();
        assert!(app.features.enabled(Feature::AutoCompaction));

        app.features = FeatureState::new(
            FeatureOverrides::new(),
            FeatureOverrides::from([(Feature::AutoCompaction, true)]),
        );
        app.resume_session_by_id(&id);
        app.ensure_event_log_for_submit();
        assert!(
            app.session
                .session_state
                .as_ref()
                .unwrap()
                .feature_preferences()["auto-compaction"]
        );
        app.features = FeatureState::default();
        app.resume_session_by_id(&id);
        assert!(app.features.enabled(Feature::AutoCompaction));
    }

    #[test]
    fn feature_preferences_follow_branch_prefix_and_legacy_session_baseline() {
        use crate::features::{Feature, FeatureOverrides, FeatureState};
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().to_string_lossy().to_string();
        let mut store = crate::session::SessionStore::open_at(tmp.path().join("sessions")).unwrap();
        let id = store
            .create_session_from_events(
                &cwd,
                &[
                    SessionEvent::FeaturesChanged {
                        values: std::collections::BTreeMap::from([(
                            "auto-compaction".into(),
                            false,
                        )]),
                        timestamp: 1,
                    },
                    SessionEvent::UserMessage {
                        content: "first".into(),
                        timestamp: 2,
                    },
                    SessionEvent::FeaturesChanged {
                        values: std::collections::BTreeMap::from([(
                            "auto-compaction".into(),
                            true,
                        )]),
                        timestamp: 3,
                    },
                ],
            )
            .unwrap();
        let legacy = store.create_session(&cwd).unwrap();
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = cwd;
        app.resume_session_by_id(&id);
        assert!(app.features.enabled(Feature::AutoCompaction));
        app.step_back.cursor = Some(1);
        app.textarea.insert_str("branch");
        assert!(app.commit_step_branch().is_some());
        assert!(!app.features.enabled(Feature::AutoCompaction));
        app.resume_session_by_id(&legacy);
        assert!(app.features.enabled(Feature::AutoCompaction));
        app.features = FeatureState::new(
            FeatureOverrides::from([(Feature::AutoCompaction, false)]),
            FeatureOverrides::new(),
        );
        app.resume_session_by_id(&legacy);
        assert!(!app.features.enabled(Feature::AutoCompaction));
    }

    #[test]
    fn resume_restores_provider_model_and_thinking_level() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().to_string_lossy().to_string();
        let mut store = crate::session::SessionStore::open_at(tmp.path().join("sessions"))
            .expect("open session store");
        let session_id = store.create_session(&cwd).expect("create session");
        let mut log = store.load_events(&session_id).expect("load events");
        log.append_batch(&[
            SessionEvent::ModelChanged {
                model: "saved-model".to_string(),
                provider: "saved-provider".to_string(),
                timestamp: 1,
            },
            SessionEvent::ThinkingLevelChanged {
                level: ThinkingLevel::High,
                timestamp: 2,
            },
        ])
        .expect("append selection events");

        let mut app = make_app();
        app.provider.instances = vec![ProviderInstance::new(
            "saved-provider",
            crate::provider_instance::BackendPreset::Test,
        )];
        app.session.session_store = Some(store);
        app.resume_session_by_id(&session_id);

        assert_eq!(app.provider.current_instance.id, "saved-provider");
        assert_eq!(app.provider.current_model, "saved-model");
        assert_eq!(app.provider.current_thinking, ThinkingLevel::High);
    }

    #[test]
    fn new_session_keeps_provider_model_and_thinking_level() {
        let mut app = make_app();
        app.provider.current_model = "selected-model".to_string();
        app.provider.current_thinking = ThinkingLevel::Medium;
        let provider = app.provider.current_instance.id.clone();

        app.clear_session_state();

        assert_eq!(app.provider.current_instance.id, provider);
        assert_eq!(app.provider.current_model, "selected-model");
        assert_eq!(app.provider.current_thinking, ThinkingLevel::Medium);
    }

    #[test]
    fn switching_agent_records_preference_in_active_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");
        let mut app = make_app();
        app.agents.push(crate::agents::AgentMeta {
            name: "specialist".to_string(),
            description: String::new(),
            mode: crate::agents::AgentMode::Primary,
            include_tools: vec!["*".to_string()],
            exclude_tools: Vec::new(),
            include_skills: vec!["*".to_string()],
            exclude_skills: Vec::new(),
            system_prompt: String::new(),
            agents_md: None,
            path: std::path::PathBuf::new(),
            base_dir: std::path::PathBuf::new(),
        });
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load session"),
        ));

        app.switch_agent("specialist", "/tmp");

        assert_eq!(
            app.session
                .session_state
                .as_ref()
                .and_then(|state| state.agent_preference()),
            Some("specialist")
        );
    }

    #[test]
    fn first_session_initializes_agent_preference_from_current_choice() {
        let mut app = make_app();
        app.active_agent = Some("explicit-choice".to_string());

        app.ensure_event_log_for_submit();

        let state = app.session.session_state.as_ref().expect("session state");
        assert_eq!(state.agent_preference(), Some("explicit-choice"));
    }

    #[test]
    fn resume_restores_session_agent_preference_and_legacy_keeps_startup_choice() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().to_string_lossy().to_string();
        let mut store = crate::session::SessionStore::open_at(tmp.path().join("sessions"))
            .expect("open session store");
        let saved_id = store.create_session(&cwd).expect("create saved session");
        let legacy_id = store.create_session(&cwd).expect("create legacy session");
        let mut log = store.load_events(&saved_id).expect("load saved session");
        log.append_batch(&[
            crate::session_event::SessionEvent::AgentChanged {
                agent: "specialist".to_string(),
                timestamp: 1,
            },
            crate::session_event::SessionEvent::AgentChanged {
                agent: String::new(),
                timestamp: 2,
            },
            crate::session_event::SessionEvent::AgentChanged {
                agent: "specialist".to_string(),
                timestamp: 3,
            },
        ])
        .expect("append agent preferences");

        let mut app = make_app();
        app.session.session_store = Some(store);
        app.active_agent = Some("startup-choice".to_string());
        app.resume_session_by_id(&saved_id);
        assert_eq!(app.active_agent.as_deref(), Some("specialist"));

        app.active_agent = Some("startup-choice".to_string());
        app.resume_session_by_id(&legacy_id);
        assert_eq!(app.active_agent.as_deref(), Some("startup-choice"));
    }

    #[test]
    fn agent_picker_highlights_active_agent() {
        let mut app = make_app();
        app.agents = ["alpha", "specialist"]
            .into_iter()
            .map(|name| crate::agents::AgentMeta {
                name: name.to_string(),
                description: String::new(),
                mode: crate::agents::AgentMode::Primary,
                include_tools: vec!["*".to_string()],
                exclude_tools: Vec::new(),
                include_skills: vec!["*".to_string()],
                exclude_skills: Vec::new(),
                system_prompt: String::new(),
                agents_md: None,
                path: std::path::PathBuf::new(),
                base_dir: std::path::PathBuf::new(),
            })
            .collect();
        app.active_agent = Some("specialist".to_string());

        app.enter_agent_selection_mode();

        assert_eq!(
            app.selection.items[app.selection.selected].label,
            "specialist"
        );
    }

    #[test]
    fn switching_sessions_resets_log_view_for_selected_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cwd = tmp.path().to_string_lossy().to_string();
        let mut store = crate::session::SessionStore::open_at(tmp.path().join("sessions"))
            .expect("open session store");
        let first_id = store.create_session(&cwd).expect("create first session");
        let second_id = store.create_session(&cwd).expect("create second session");

        for (id, content) in [(&first_id, "first session"), (&second_id, "second session")] {
            let mut log = store.load_events(id).expect("load events");
            log.append_batch(&[crate::session_event::SessionEvent::UserMessage {
                content: content.to_string(),
                timestamp: 1,
            }])
            .expect("append event");
        }

        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = cwd;
        app.resume_session_by_id(&first_id);
        app.log_view.expanded_blocks.insert("old block".to_string());
        app.log_view.log_scroll = 42;
        app.log_view.auto_scroll = false;
        let revision_before_switch = app.log_view.log_cache.revision;

        app.resume_session_by_id(&second_id);

        assert_eq!(
            app.session.current_session_id.as_deref(),
            Some(second_id.as_str())
        );
        assert_eq!(app.display_messages_combined()[0].content, "second session");
        assert!(app.log_view.expanded_blocks.is_empty());
        assert_eq!(app.log_view.log_scroll, 0);
        assert!(app.log_view.auto_scroll);
        assert!(app.log_view.log_cache.revision > revision_before_switch);
    }

    #[test]
    fn export_uses_committed_state_not_live_overlay() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");
        let export_path = tmp.path().join("export.html");

        let mut app = make_app();
        app.session.current_cwd = tmp.path().to_string_lossy().to_string();
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load event log"),
        ));
        app.append_event_immediate(crate::session_event::SessionEvent::UserMessage {
            content: "committed".to_string(),
            timestamp: 1,
        });
        app.session.live_turn.assistant_content = "live assistant".to_string();
        app.session
            .live_turn
            .notices
            .push(Message::assistant("[notice]"));

        app.export_session_html(Some(export_path.to_str().expect("utf8 path")));

        let html = std::fs::read_to_string(&export_path).expect("read export html");
        assert!(html.contains("committed"));
        assert!(!html.contains("live assistant"));
        assert!(!html.contains("[notice]"));
    }

    #[test]
    fn submit_injects_attachment_events_after_user_message() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let path = tmp.path().join("note.txt");
            std::fs::write(&path, "attached contents\n").expect("write attachment");

            let mut app = make_app();
            app.session.current_cwd = tmp.path().to_string_lossy().to_string();
            app.textarea.insert_str("please inspect @note.txt");

            let provider: std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync> =
                std::sync::Arc::new(crate::llm::test_provider::TestProvider::new());

            app.submit(&provider);

            let events = app
                .session
                .session_state
                .as_ref()
                .expect("session state")
                .events();
            let user_idx = events
                .iter()
                .position(|event| {
                    matches!(
                        event,
                        crate::session_event::SessionEvent::UserMessage { content, .. }
                            if content == "please inspect `note.txt`"
                    )
                })
                .expect("submitted user message present");
            assert!(matches!(
                events.get(user_idx + 1),
                Some(crate::session_event::SessionEvent::ToolCall { id, name, .. })
                    if id == "attach_0" && name == "read_file"
            ));
            assert!(matches!(
                events.get(user_idx + 2),
                Some(crate::session_event::SessionEvent::ToolResult { id, content, is_error, .. })
                    if id == "attach_0" && content == "attached contents\n" && !is_error
            ));

            if let Some(handle) = app.runtime.take_agent_task() {
                handle.abort();
            }
        });
    }

    #[test]
    fn provider_error_clears_live_turn_and_commits_failed_turn_event_with_partial() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");
        let mut app = make_app();
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load event log"),
        ));
        app.begin_agent_turn();
        app.session.live_turn.assistant_content = "partial".to_string();
        app.session
            .pending_turn_events
            .push(crate::session_event::SessionEvent::ToolCall {
                id: "c1".to_string(),
                name: "read_file".to_string(),
                args: serde_json::json!({"path": "src/main.rs"}),
                include_in_llm: true,
                timestamp: 1,
            });

        app.apply_agent_event(crate::agent::types::AgentEvent::Error {
            error: ProviderError {
                message: "boom".to_string(),
                kind: crate::llm::ProviderErrorKind::Other,
                status_code: None,
                source: "test".to_string(),
                code: None,
                request_id: None,
            },
            diagnostics: Box::new(crate::session_event::TurnFailureDiagnostics {
                provider: "copilot".to_string(),
                provider_source: "Codex".to_string(),
                model: "gpt-5".to_string(),
                request_fingerprint: "abc".to_string(),
                request_bytes: 17,
                ..Default::default()
            }),
            partial_content: "partial".to_string(),
            partial_thinking: Some("partial thought".to_string()),
        });

        assert!(app.session.live_turn.assistant_content.is_empty());
        assert!(app.session.pending_turn_events.is_empty());
        assert!(
            app.session.live_turn.notices.is_empty(),
            "provider errors should not accumulate as persistent live notices"
        );

        let events = app
            .session
            .session_state
            .as_ref()
            .expect("session state")
            .events();
        let failed_turns: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                crate::session_event::SessionEvent::FailedTurn {
                    partial_content,
                    partial_thinking,
                    error,
                    diagnostics,
                    ..
                } => Some((partial_content, partial_thinking, error, diagnostics)),
                _ => None,
            })
            .collect();
        assert_eq!(failed_turns.len(), 1);
        assert_eq!(failed_turns[0].0, "partial");
        assert_eq!(failed_turns[0].1.as_deref(), Some("partial thought"));
        assert!(failed_turns[0].2.contains("boom"));
        assert_eq!(failed_turns[0].3.provider, "openai");
        assert_eq!(failed_turns[0].3.model, "gpt-5");
        assert_eq!(failed_turns[0].3.request_fingerprint, "abc");
    }

    #[tokio::test]
    async fn retry_preserves_failed_turn_and_error_entry() {
        use crate::session_event::TurnFailureDiagnostics;

        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");
        let mut app = make_app();
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load event log"),
        ));
        app.append_event_immediate(crate::session_event::SessionEvent::FailedTurn {
            partial_content: "partial answer".to_string(),
            partial_thinking: None,
            error: "policy rejected prompt".to_string(),
            diagnostics: TurnFailureDiagnostics {
                provider: "copilot".to_string(),
                provider_source: "Codex".to_string(),
                api_route: "OpenAI Responses".to_string(),
                model: "gpt-5".to_string(),
                request_fingerprint: "fingerprint".to_string(),
                request_bytes: 100,
                ..Default::default()
            },
            timestamp: 1,
        });

        let provider = std::sync::Arc::new(crate::llm::test_provider::TestProvider::new())
            as crate::app::DynProvider;
        app.retry_last_request(&provider);
        if let Some(handle) = app.runtime.take_agent_task() {
            handle.abort();
        }

        let events = app
            .session
            .session_state
            .as_ref()
            .expect("session state")
            .events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                crate::session_event::SessionEvent::FailedTurn {
                    partial_content,
                    error,
                    ..
                } if partial_content == "partial answer" && error == "policy rejected prompt"
            )),
            "retrying must preserve the failed-turn event"
        );
        let display = app
            .session
            .session_state
            .as_ref()
            .expect("session state")
            .display_messages();
        assert!(
            display
                .iter()
                .any(|message| message.content.contains("policy rejected prompt")),
            "retrying must not remove the visible error entry"
        );
        assert!(
            display
                .iter()
                .any(|message| message.content == "partial answer"),
            "retrying must not remove the partial response"
        );
    }

    #[test]
    fn empty_status_update_keeps_throbber_visible_while_waiting() {
        let mut app = make_app();
        app.begin_agent_turn();
        let now = std::time::Instant::now();
        app.agent_turn
            .update_visual_state(None, now + std::time::Duration::from_millis(241));

        assert!(app.throbber_visible());

        app.apply_agent_event(crate::agent::types::AgentEvent::StatusUpdate(String::new()));

        assert!(app.throbber_visible());
    }

    #[test]
    fn non_empty_status_update_does_not_remove_visible_throbber() {
        let mut app = make_app();
        app.begin_agent_turn();
        let now = std::time::Instant::now();
        app.agent_turn
            .update_visual_state(None, now + std::time::Duration::from_millis(241));

        assert!(app.throbber_visible());

        app.apply_agent_event(crate::agent::types::AgentEvent::StatusUpdate(
            "retrying in 1s…".to_string(),
        ));

        assert!(app.throbber_visible());
    }

    #[test]
    fn whitespace_text_token_keeps_throbber_visible_while_waiting() {
        let mut app = make_app();
        app.begin_agent_turn();
        let now = std::time::Instant::now();
        app.agent_turn
            .update_visual_state(None, now + std::time::Duration::from_millis(241));

        app.apply_agent_event(crate::agent::types::AgentEvent::TextToken {
            text: "   \n".to_string(),
            phase: crate::llm::AssistantPhase::Unknown,
        });

        assert!(app.throbber_visible());
    }

    #[test]
    fn whitespace_thinking_token_keeps_throbber_visible_while_waiting() {
        let mut app = make_app();
        app.begin_agent_turn();
        let now = std::time::Instant::now();
        app.agent_turn
            .update_visual_state(None, now + std::time::Duration::from_millis(241));

        app.apply_agent_event(crate::agent::types::AgentEvent::ThinkingToken(
            "\n\n".to_string(),
        ));

        assert!(app.throbber_visible());
    }

    #[test]
    fn end_resets_activity_to_model_request() {
        let mut app = make_app();
        app.begin_agent_turn();
        app.agent_turn.set_activity(AgentActivity::LocalWork);

        app.end_agent_turn();

        assert_eq!(app.agent_turn.activity, AgentActivity::ModelRequest);
    }

    /// The end-to-end condition behind "the model throbber always appears at
    /// the start of a model request": checked immediately, with no clock
    /// advance and no UI-tick assistance.
    #[test]
    fn model_request_start_shows_throbber_immediately() {
        let mut app = make_app();
        assert!(!app.throbber_visible(), "no turn is active yet");

        app.begin_agent_turn();
        assert!(
            app.throbber_visible(),
            "the first model request shows the throbber at once"
        );

        // Hide it the way the renderer does: growth beyond available padding.
        app.agent_turn.update_visual_state_with_padding(
            Some(crate::agent_turn_state::VisualUpdate::Delta(1)),
            0,
            std::time::Instant::now(),
        );
        assert!(!app.throbber_visible());

        // The tool-result boundary starts the next model request, which must
        // show the throbber again immediately.
        app.continue_agent_turn_after_tool();
        assert!(
            app.throbber_visible(),
            "a continuation model request shows the throbber at once"
        );
    }

    #[test]
    fn answering_ask_user_shows_throbber_immediately_and_on_continuation() {
        let mut app = make_app();
        app.begin_agent_turn();
        let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel::<AskUserResponse>();
        app.receive_ask_request(AskRequest {
            question: "Choose an option".to_string(),
            context: None,
            options: vec![AskUserOption {
                title: "Continue".to_string(),
                description: None,
            }],
            allow_multiple: false,
            allow_freeform: false,
            reply: reply_tx,
        });
        assert!(
            !app.throbber_visible(),
            "hide while waiting for the user's answer"
        );

        app.select_pending_ask_option("Continue".to_string());
        assert!(matches!(
            reply_rx.try_recv(),
            Ok(AskUserResponse::Answer(answer)) if answer == "Continue"
        ));
        assert!(!app.has_pending_ask());
        assert!(
            app.throbber_visible(),
            "anticipate the continuation immediately after the answer clears the prompt"
        );

        // TurnStart remains the authoritative continuation request event.
        app.apply_agent_event(crate::agent::types::AgentEvent::TurnStart { continuation: true });
        assert!(app.throbber_visible());
    }

    #[test]
    fn streamed_tool_argument_delta_restarts_throbber_holdoff() {
        let mut app = make_app();
        app.begin_agent_turn();
        let now = std::time::Instant::now();
        app.agent_turn.update_visual_state(
            Some(crate::agent_turn_state::VisualUpdate::Delta(1)),
            now - std::time::Duration::from_secs(3),
        );
        assert!(!app.throbber_visible());

        app.apply_agent_event(crate::agent::types::AgentEvent::ToolCallIntent {
            id: "streaming-edit".to_string(),
            name: "edit_file".to_string(),
            streaming_field: Some("new_text".to_string()),
        });
        app.apply_agent_event(crate::agent::types::AgentEvent::ToolCallArgsDelta {
            id: "streaming-edit".to_string(),
            partial_json: r#"{"new_text":"updated"#.to_string(),
        });

        // The last streamed argument delta refreshed the timer. At a poll time
        // that would expire the older hide time, the throbber is still hidden.
        app.agent_turn
            .update_visual_state(None, now + std::time::Duration::from_millis(1_500));
        assert!(!app.throbber_visible());
    }

    #[test]
    fn model_request_activity_preserves_throbber_holdoff_after_tool_output() {
        let mut app = make_app();
        app.begin_agent_turn();
        app.agent_turn.set_activity(AgentActivity::LocalWork);
        app.agent_turn.update_visual_state(
            Some(crate::agent_turn_state::VisualUpdate::Delta(1)),
            std::time::Instant::now(),
        );

        assert!(!app.throbber_visible());

        app.agent_turn.set_activity(AgentActivity::ModelRequest);

        assert!(!app.throbber_visible());
    }

    #[test]
    fn provider_status_visibility_follows_status_messages() {
        let mut app = make_app();
        assert!(!app.provider_status_visible());

        app.agent_turn
            .set_status(Some(StreamingStatus::Message("compacting…".to_string())));
        assert!(app.provider_status_visible());

        app.agent_turn.set_status(None);
        assert!(!app.provider_status_visible());
    }

    #[test]
    fn notices_survive_turn_boundary_but_are_not_committed_or_sent_to_llm() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");
        let mut app = make_app();
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load event log"),
        ));

        app.session
            .live_turn
            .notices
            .push(Message::assistant("[notice]"));
        app.session.live_turn.assistant_content = "hi".to_string();
        app.apply_agent_event(crate::agent::types::AgentEvent::TurnEnd);

        assert_eq!(
            app.session.live_turn.notices.len(),
            1,
            "notice should survive turn boundary"
        );
        assert_eq!(app.session.live_turn.notices[0].content, "[notice]");
        assert!(
            app.session.live_turn.assistant_content.is_empty(),
            "turn content should clear"
        );

        let events = app
            .session
            .session_state
            .as_ref()
            .expect("session state")
            .events();
        assert!(
            !events.iter().any(|e| matches!(
                e,
                crate::session_event::SessionEvent::AssistantMessage { content, .. } if content == "[notice]"
            )),
            "notice must not be committed as a session event"
        );

        let llm = app
            .session
            .session_state
            .as_mut()
            .expect("session state")
            .llm_messages()
            .to_vec();
        assert!(
            !llm.iter().any(|m| m.content == "[notice]"),
            "notice must not appear in LLM input"
        );
    }

    #[tokio::test]
    async fn shell_output_is_ui_only_and_excluded_from_event_log_and_llm() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");
        let mut app = make_app();
        app.session.current_cwd = tmp.path().to_string_lossy().to_string();
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load event log"),
        ));
        #[cfg(windows)]
        app.shell.textarea.insert_str("Write-Output hello");
        #[cfg(not(windows))]
        app.shell.textarea.insert_str("printf 'hello'");

        app.submit_shell_command();

        // Async: wait for the ShellComplete event from the spawned task.
        // Don't dispatch through apply_app_event in the loop because
        // drain_app_events (called by Agent handling) would greedily
        // consume ShellComplete before this loop can observe it.
        let complete_ev = loop {
            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                app.runtime.recv_app_event(),
            )
            .await
            {
                Ok(Some(ev @ AppEvent::ShellComplete { .. })) => break ev,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("shell channel closed unexpectedly"),
                Err(_) => panic!("shell command timed out after 5s"),
            }
        };

        // Dispatch the ShellComplete and any remaining buffered events.
        app.apply_app_event(complete_ev);

        // After completion, the live entry should be removed and events
        // persisted in the session state.
        assert!(
            app.session.live_turn.tool_entries.is_empty(),
            "shell live entry should be removed after completion"
        );

        // Shell events should be persisted in the event log with include_in_llm=false.
        let events = app
            .session
            .session_state
            .as_ref()
            .expect("session state")
            .events();
        let has_tool_call = events.iter().any(|e| {
            matches!(e, SessionEvent::ToolCall { name, include_in_llm, .. }
                if name == "local_shell" && !include_in_llm)
        });
        let has_tool_result = events.iter().any(|e| {
            matches!(e, SessionEvent::ToolResult { name, include_in_llm, .. }
                if name == "local_shell" && !include_in_llm)
        });
        assert!(has_tool_call, "shell tool call must be persisted");
        assert!(has_tool_result, "shell tool result must be persisted");

        // Shell events must NOT appear in the LLM projection.
        let llm = app
            .session
            .session_state
            .as_mut()
            .expect("session state")
            .llm_messages()
            .to_vec();
        assert!(llm.is_empty(), "shell output must not enter LLM history");
    }

    #[tokio::test]
    async fn shell_command_persists_in_fresh_session_without_prior_chat() {
        // In a fresh session with no session_state yet, shell commands should
        // still persist via ensure_event_log_for_submit.
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut app = make_app();
        app.session.current_cwd = tmp.path().to_string_lossy().to_string();
        // Don't set session_state — simulate fresh session.
        assert!(
            app.session.session_state.is_none(),
            "fresh session should have no session_state"
        );

        #[cfg(windows)]
        app.shell.textarea.insert_str("Write-Output fresh");
        #[cfg(not(windows))]
        app.shell.textarea.insert_str("printf 'fresh'");

        app.submit_shell_command();

        // Wait for completion.
        loop {
            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                app.runtime.recv_app_event(),
            )
            .await
            {
                Ok(Some(ev @ AppEvent::ShellComplete { .. })) => {
                    app.apply_app_event(ev);
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) => panic!("channel closed"),
                Err(_) => panic!("timed out"),
            }
        }

        // Session state should now exist and contain the shell events.
        let ss = app
            .session
            .session_state
            .as_ref()
            .expect("session state should exist after shell command");
        let events = ss.events();
        assert!(
            events.iter().any(|e| matches!(e, SessionEvent::ToolCall {
                name, ..
            } if name == "local_shell")),
            "shell tool call must be persisted in fresh session"
        );
        assert!(
            events.iter().any(|e| matches!(e, SessionEvent::ToolResult {
                name, ..
            } if name == "local_shell")),
            "shell tool result must be persisted in fresh session"
        );
    }

    #[test]
    fn finalise_assistant_turn_event_uses_live_turn_state_fields() {
        let mut app = make_app();
        app.session.live_turn.assistant_content = "answer".to_string();
        app.session.live_turn.assistant_thinking = Some("thinking".to_string());
        app.session.live_turn.assistant_phase = crate::llm::AssistantPhase::Provisional;
        app.latest_usage = Some(crate::llm::UsageStats {
            input_tokens: Some(1),
            output_tokens: Some(2),
            total_tokens: Some(3),
            cached_tokens: None,
        });

        app.finalise_assistant_turn_event();

        let ev = app
            .session
            .pending_turn_events
            .iter()
            .find_map(|e| match e {
                crate::session_event::SessionEvent::AssistantMessage {
                    content,
                    thinking,
                    phase,
                    usage,
                    ..
                } => Some((content, thinking, phase, usage)),
                _ => None,
            })
            .expect("assistant event should be present");

        assert_eq!(ev.0, "answer");
        assert_eq!(ev.1.as_deref(), Some("thinking"));
        assert_eq!(*ev.2, crate::llm::AssistantPhase::Provisional);
        assert_eq!(
            *ev.3,
            Some(crate::llm::UsageStats {
                input_tokens: Some(1),
                output_tokens: Some(2),
                total_tokens: Some(3),
                cached_tokens: None,
            })
        );
    }

    #[test]
    fn live_overlay_does_not_mutate_committed_history() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");
        let mut app = make_app();
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(
            crate::event_log::EventLog::load(&path).expect("load event log"),
        ));
        app.append_event_immediate(crate::session_event::SessionEvent::UserMessage {
            content: "committed".to_string(),
            timestamp: 1,
        });

        let committed_before = app
            .session
            .session_state
            .as_ref()
            .expect("session state")
            .display_messages()
            .to_vec();

        app.session.live_turn.assistant_content = "live".to_string();
        app.session
            .live_turn
            .notices
            .push(Message::assistant("[notice]"));

        let committed_after = app
            .session
            .session_state
            .as_ref()
            .expect("session state")
            .display_messages()
            .to_vec();
        let before_contents: Vec<_> = committed_before.iter().map(|m| m.content.clone()).collect();
        let after_contents: Vec<_> = committed_after.iter().map(|m| m.content.clone()).collect();
        assert_eq!(
            before_contents, after_contents,
            "live overlay must not mutate committed history"
        );

        let combined = app.display_messages_combined();
        assert!(
            combined.len() > committed_after.len(),
            "combined view should include live overlay"
        );
    }

    // ── Step-back navigation ──────────────────────────────────────────────────

    fn make_app_with_events(events: Vec<crate::session_event::SessionEvent>) -> App {
        let mut app = make_app();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session.jsonl");
        let mut log = crate::event_log::EventLog::load(&path).expect("load");
        log.append_batch(&events).expect("append");
        app.session.session_state = Some(crate::session_state::SessionState::from_event_log(log));
        // Keep tempdir alive inside app so the path is valid for the test duration.
        // We don't need the store for these unit tests.
        app
    }

    #[cfg(all(feature = "restart", unix))]
    #[test]
    fn complete_pending_restart_synthesizes_result_and_is_idempotent() {
        let call = crate::session_event::SessionEvent::ToolCall {
            id: "call_restart".to_string(),
            name: crate::restart::RESTART_TOOL_NAME.to_string(),
            args: serde_json::json!({}),
            include_in_llm: true,
            timestamp: ts(),
        };
        let mut app = make_app_with_events(vec![user_ev("restart me"), call]);

        assert!(
            app.complete_pending_restart(),
            "should complete a pending restart"
        );

        let events = app.session.session_state.as_ref().unwrap().events();
        assert_eq!(events.len(), 3, "user + call + result");
        match events.last().unwrap() {
            crate::session_event::SessionEvent::ToolResult {
                id,
                name,
                content,
                is_error,
                ..
            } => {
                assert_eq!(id, "call_restart");
                assert_eq!(name, crate::restart::RESTART_TOOL_NAME);
                assert!(!is_error);
                assert!(
                    content.starts_with("Restarted from binary "),
                    "content: {content}"
                );
                assert!(content.contains(" last modified at "), "content: {content}");
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }

        // Idempotent: a second call is a no-op.
        assert!(
            !app.complete_pending_restart(),
            "second call should be a no-op"
        );
        let events = app.session.session_state.as_ref().unwrap().events();
        assert_eq!(events.len(), 3, "no extra event should be appended");
    }

    #[cfg(all(feature = "restart", unix))]
    #[test]
    fn complete_pending_restart_noops_without_trailing_restart_call() {
        let mut app = make_app_with_events(vec![user_ev("hi"), assistant_ev("hello")]);
        assert!(!app.complete_pending_restart());
        assert_eq!(
            app.session.session_state.as_ref().unwrap().events().len(),
            2,
            "no event should be appended"
        );
    }

    fn ts() -> u64 {
        1_713_000_000
    }

    fn user_ev(content: &str) -> crate::session_event::SessionEvent {
        crate::session_event::SessionEvent::UserMessage {
            content: content.to_string(),
            timestamp: ts(),
        }
    }

    fn assistant_ev(content: &str) -> crate::session_event::SessionEvent {
        crate::session_event::SessionEvent::AssistantMessage {
            content: content.to_string(),
            thinking: None,
            phase: crate::llm::AssistantPhase::Final,
            usage: None,
            timestamp: ts(),
        }
    }

    fn ask_user_result_ev(id: &str, answer: &str) -> crate::session_event::SessionEvent {
        crate::session_event::SessionEvent::ToolResult {
            id: id.to_string(),
            name: "ask_user".to_string(),
            content: answer.to_string(),
            image_data: None,
            is_error: false,
            display_range: None,
            include_in_llm: true,
            timestamp: ts(),
        }
    }

    fn ask_user_call_ev(question: &str) -> crate::session_event::SessionEvent {
        crate::session_event::SessionEvent::ToolCall {
            id: "ask_1".to_string(),
            name: "ask_user".to_string(),
            args: serde_json::json!({"question": question}),
            include_in_llm: true,
            timestamp: ts(),
        }
    }

    fn ask_user_call_with_options_ev(
        question: &str,
        options: &[&str],
    ) -> crate::session_event::SessionEvent {
        let opts: Vec<serde_json::Value> = options
            .iter()
            .map(|o| serde_json::Value::String(o.to_string()))
            .collect();
        crate::session_event::SessionEvent::ToolCall {
            id: "ask_2".to_string(),
            name: "ask_user".to_string(),
            args: serde_json::json!({
                "question": question,
                "options": opts,
                "allowFreeform": true,
            }),
            include_in_llm: true,
            timestamp: ts(),
        }
    }

    fn other_tool_result_ev() -> crate::session_event::SessionEvent {
        crate::session_event::SessionEvent::ToolResult {
            id: "t1".to_string(),
            name: "bash".to_string(),
            content: "output".to_string(),
            image_data: None,
            is_error: false,
            display_range: None,
            include_in_llm: true,
            timestamp: ts(),
        }
    }

    #[test]
    fn step_boundaries_empty() {
        let app = make_app();
        assert!(app.step_boundaries().is_empty());
    }

    #[test]
    fn step_boundaries_user_messages() {
        let app = make_app_with_events(vec![
            user_ev("first"),
            assistant_ev("reply1"),
            user_ev("second"),
            assistant_ev("reply2"),
        ]);
        assert_eq!(app.step_boundaries(), vec![0, 2]);
    }

    #[test]
    fn step_boundaries_includes_ask_user_results() {
        let app = make_app_with_events(vec![
            user_ev("do it"),
            assistant_ev(""),
            other_tool_result_ev(), // non-ask_user tool result should be ignored
            ask_user_call_ev("which?"),
            ask_user_result_ev("ask_1", "my answer"),
            assistant_ev("done"),
            user_ev("next"),
        ]);
        // Boundaries: UserMessage at 0, ask_user ToolResult at 4, UserMessage at 6
        // The other_tool_result at 2 should NOT be a boundary.
        assert_eq!(app.step_boundaries(), vec![0, 4, 6]);
    }

    #[test]
    fn step_back_restores_ask_user_ui_with_options() {
        let mut app = make_app_with_events(vec![
            user_ev("do it"),
            assistant_ev(""),
            ask_user_call_with_options_ev("which?", &["Option A", "Option B"]),
            ask_user_result_ev("ask_2", "my answer"),
            assistant_ev("done"),
            user_ev("next"),
        ]);
        app.textarea = ratatui_textarea::TextArea::new(vec!["current input".to_string()]);

        // Step back to the last boundary (last UserMessage at index 5), then
        // again to the ask_user ToolResult at index 3.
        app.step_back();
        assert_eq!(app.step_back.cursor, Some(5));
        app.step_back();
        assert_eq!(app.step_back.cursor, Some(3));
        assert!(app.selection.active);
        assert!(app.has_pending_ask());
        assert!(
            app.ask_user.reply.is_none(),
            "no reply channel in step mode"
        );
    }

    #[test]
    fn step_back_restores_ask_user_freeform_when_no_options() {
        let mut app = make_app_with_events(vec![
            user_ev("do it"),
            assistant_ev(""),
            ask_user_call_ev("what do you think?"),
            ask_user_result_ev("ask_1", "my answer"),
            assistant_ev("done"),
            user_ev("next"),
        ]);
        app.textarea = ratatui_textarea::TextArea::new(vec!["current input".to_string()]);

        // Step back past the last UserMessage to the ask_user ToolResult.
        app.step_back();
        assert_eq!(app.step_back.cursor, Some(5));
        app.step_back();
        assert_eq!(app.step_back.cursor, Some(3));
        // No options → freeform-only mode; selection is inactive.
        assert!(!app.selection.active);
        assert!(app.has_pending_ask());
        assert!(app.ask_user_freeform_mode());
        assert!(
            app.ask_user.reply.is_none(),
            "no reply channel in step mode"
        );
    }

    #[test]
    fn step_back_saves_input_and_repopulates() {
        let mut app = make_app_with_events(vec![
            user_ev("first"),
            assistant_ev("reply1"),
            user_ev("second"),
            assistant_ev("reply2"),
        ]);
        app.textarea = ratatui_textarea::TextArea::new(vec!["current input".to_string()]);

        app.step_back();

        assert_eq!(app.step_back.saved_input.as_deref(), Some("current input"));
        assert_eq!(app.step_back.cursor, Some(2));
        assert_eq!(app.textarea.lines().join(""), "second");
    }

    #[test]
    fn step_back_and_cancel_preserve_multiline_input() {
        let historical_prompt = "A paragraph.\n\n- first item\n- second item";
        let draft = "Draft paragraph.\n\n- draft item";
        let mut app = make_app_with_events(vec![user_ev(historical_prompt), assistant_ev("reply")]);
        app.textarea =
            ratatui_textarea::TextArea::new(draft.split('\n').map(str::to_owned).collect());

        app.step_back();
        assert_eq!(app.textarea.lines().join("\n"), historical_prompt);

        app.cancel_stepping();
        assert_eq!(app.textarea.lines().join("\n"), draft);
    }

    #[test]
    fn step_back_twice_reaches_first_boundary() {
        let mut app = make_app_with_events(vec![
            user_ev("first"),
            assistant_ev("reply1"),
            user_ev("second"),
            assistant_ev("reply2"),
        ]);
        app.step_back();
        app.step_back();

        assert_eq!(app.step_back.cursor, Some(0));
        assert_eq!(app.textarea.lines().join(""), "first");
    }

    #[test]
    fn step_back_noop_at_earliest_boundary() {
        let mut app = make_app_with_events(vec![user_ev("first"), assistant_ev("reply1")]);
        app.step_back();
        app.step_back(); // Should not go further

        assert_eq!(app.step_back.cursor, Some(0));
    }

    #[test]
    fn queue_down_while_history_stepping_discards_edits_and_restores_composer() {
        let composer = "my original composer text";
        let mut app = make_app_with_events(vec![
            user_ev("older history"),
            assistant_ev("older reply"),
            user_ev("historical message"),
            assistant_ev("reply"),
        ]);
        app.textarea = ratatui_textarea::TextArea::new(vec![composer.to_string()]);

        app.step_back();
        assert_eq!(app.textarea.lines().join("\n"), "historical message");
        app.textarea = ratatui_textarea::TextArea::new(vec!["edited history text".to_string()]);
        app.navigate_queue_up();
        assert_eq!(app.textarea.lines().join("\n"), "older history");
        assert!(app.session.drafts.is_empty());
        app.textarea = ratatui_textarea::TextArea::new(vec!["edited older history".to_string()]);
        app.navigate_queue_down();
        assert_eq!(app.textarea.lines().join("\n"), "historical message");
        app.navigate_queue_down();

        assert_eq!(app.textarea.lines().join("\n"), composer);
        assert!(app.step_back.cursor.is_none());
        assert!(app.session.drafts.is_empty());
    }

    #[test]
    fn step_forward_restores_and_clears_at_end() {
        let mut app = make_app_with_events(vec![
            user_ev("first"),
            assistant_ev("reply1"),
            user_ev("second"),
            assistant_ev("reply2"),
        ]);
        app.textarea = ratatui_textarea::TextArea::new(vec!["current input".to_string()]);

        app.step_back(); // cursor -> 2
        app.step_back(); // cursor -> 0
        app.step_forward(); // cursor -> 2
        assert_eq!(app.step_back.cursor, Some(2));
        assert_eq!(app.textarea.lines().join(""), "second");

        app.step_forward(); // past end -> clear
        assert!(app.step_back.cursor.is_none());
        assert!(app.step_back.saved_input.is_none());
        assert_eq!(app.textarea.lines().join(""), "current input");
    }

    #[test]
    fn cancel_stepping_restores_input() {
        let mut app = make_app_with_events(vec![user_ev("first"), assistant_ev("reply1")]);
        app.textarea = ratatui_textarea::TextArea::new(vec!["my draft".to_string()]);

        app.step_back();
        assert_eq!(app.step_back.cursor, Some(0));

        app.cancel_stepping();
        assert!(app.step_back.cursor.is_none());
        assert_eq!(app.textarea.lines().join(""), "my draft");
    }

    #[tokio::test]
    async fn step_back_noop_when_runtime_running() {
        let mut app = make_app_with_events(vec![user_ev("first")]);
        install_test_agent_task(&mut app);

        app.step_back();
        assert!(app.step_back.cursor.is_none());
    }

    #[test]
    fn draft_stash_persists_and_navigates_in_stable_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        app.textarea.insert_str("older draft");
        assert!(app.stash_input());
        app.navigate_queue_down();
        assert_eq!(app.textarea.lines().join("\n"), "older draft");
        app.navigate_queue_up();
        assert!(app.runtime.queue_selection.is_none());
        assert!(app.textarea.lines().join("\n").is_empty());
        app.textarea.insert_str("newer draft");
        assert!(app.stash_input());
        assert_eq!(app.session.drafts, ["newer draft", "older draft"]);
        let session_id = app
            .session
            .current_session_id
            .clone()
            .expect("session created");
        assert_eq!(
            app.session
                .session_store
                .as_ref()
                .unwrap()
                .load_stash("/repo", &session_id)
                .unwrap(),
            ["newer draft", "older draft"]
        );

        app.navigate_queue_down();
        assert_eq!(app.textarea.lines().join("\n"), "newer draft");
        app.navigate_queue_down();
        assert_eq!(app.textarea.lines().join("\n"), "older draft");
        app.textarea = ratatui_textarea::TextArea::new(vec!["edited older".to_string()]);
        app.navigate_queue_up();
        assert_eq!(app.textarea.lines().join("\n"), "newer draft");
        assert_eq!(app.session.drafts, ["newer draft", "edited older"]);
        app.navigate_queue_up();
        assert!(app.runtime.queue_selection.is_none());
        app.navigate_queue_down();
        assert_eq!(app.textarea.lines().join("\n"), "newer draft");
        app.reset_textarea();
        app.navigate_queue_down();
        assert_eq!(app.textarea.lines().join("\n"), "edited older");
        app.reset_textarea();
        app.navigate_queue_down();
        assert!(app.session.drafts.is_empty());
        assert!(app.runtime.queue_selection.is_none());
        assert!(
            app.session
                .session_store
                .as_ref()
                .unwrap()
                .load_stash("/repo", &session_id)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn selected_draft_submission_rotates_remaining_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        let session_id = app.session.ensure_persistent_session_id().unwrap();
        app.session.drafts = vec!["newer".into(), "selected".into(), "older".into()];
        app.session
            .session_store
            .as_ref()
            .unwrap()
            .save_stash("/repo", &session_id, &app.session.drafts)
            .unwrap();
        app.runtime.queue_selection = Some(crate::agent_runtime::QueueSelection::StashedDraft(1));
        app.textarea.insert_str("selected");
        app.provider.provider_selected = true;
        let provider: std::sync::Arc<dyn crate::llm::LlmProvider + Send + Sync> =
            std::sync::Arc::new(crate::llm::test_provider::TestProvider::new());

        assert!(app.submit_selected_queue_item(&provider));
        assert_eq!(app.session.drafts, ["older", "newer"]);
        assert!(app.runtime.queue_selection.is_none());
        assert!(app.runtime.pending_finalize);
    }

    #[test]
    fn resuming_session_restores_draft_stash() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let session_id = store.create_session("/repo").expect("create session");
        store
            .save_stash("/repo", &session_id, &["saved draft".into()])
            .expect("save stash");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        app.resume_session_by_id(&session_id);
        assert_eq!(app.session.drafts, ["saved draft"]);
    }

    #[test]
    fn resuming_from_another_folder_branches_history_and_drafts() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::session::SessionStore::open_at(tmp.path().join("sessions")).unwrap();
        let original = store
            .create_session_from_events(
                "/source",
                &[SessionEvent::UserMessage {
                    content: "original prompt".into(),
                    timestamp: 1,
                }],
            )
            .unwrap();
        store
            .save_stash_for_session(&original, &["original draft".into()])
            .unwrap();
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/destination".into();

        app.resume_session_by_id(&original);
        let branch = app.session.current_session_id.clone().unwrap();
        assert_ne!(branch, original);
        assert_eq!(
            app.display_messages_combined()[0].content,
            "original prompt"
        );
        assert_eq!(app.session.drafts, ["original draft"]);

        app.session.append_user_message("branch prompt".into(), 2);
        let store = app.session.session_store.as_ref().unwrap();
        assert_eq!(store.latest_for_cwd("/source").unwrap().id, original);
        assert_eq!(store.latest_for_cwd("/destination").unwrap().id, branch);
        assert_eq!(store.load_events(&original).unwrap().events.len(), 1);
        assert_eq!(store.load_events(&branch).unwrap().events.len(), 2);
        assert_eq!(
            store.load_stash("/destination", &branch).unwrap(),
            ["original draft"]
        );
        store
            .save_stash_for_session(&branch, &["branch draft".into()])
            .unwrap();
        assert_eq!(
            store.load_stash("/source", &original).unwrap(),
            ["original draft"]
        );

        app.resume_latest_for_current_cwd();
        assert_eq!(
            app.session.current_session_id.as_deref(),
            Some(branch.as_str())
        );
        assert_eq!(app.session.drafts, ["branch draft"]);
    }

    #[test]
    fn preview_limits_each_side_and_marks_saved_drafts() {
        let mut app = make_app();
        app.runtime.queued_steering = vec!["s1".into(), "s2".into(), "s3".into()];
        app.session.drafts = vec!["d1".into(), "d2".into(), "d3".into()];
        app.runtime.queue_selection = Some(crate::agent_runtime::QueueSelection::StashedDraft(1));
        let (before, after) = app.queue_preview();
        assert_eq!(before.len(), 3);
        assert_eq!(before[0].0, "2 more...");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].0, "d3");
        assert!(after[0].1);
    }

    #[test]
    fn draft_stash_failure_keeps_composer_text() {
        let mut app = make_app();
        app.textarea.insert_str("must remain available");
        assert!(!app.stash_input());
        assert_eq!(app.textarea.lines().join("\n"), "must remain available");
    }

    /// Kill the whole composer line with Ctrl+K so `text` lands in the
    /// textarea's yank buffer, leaving the composer empty.
    fn kill_composer_line_into_yank(app: &mut App, text: &str) {
        app.textarea.insert_str(text);
        app.textarea.move_cursor(ratatui_textarea::CursorMove::Head);
        app.textarea.input(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('k'),
                crossterm::event::KeyModifiers::CONTROL,
            ),
        ));
        assert!(app.textarea.lines().join("\n").is_empty());
        assert_eq!(app.textarea.yank_text(), text);
    }

    #[test]
    fn draft_navigation_preserves_yank_buffer() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        app.textarea.insert_str("older draft");
        assert!(app.stash_input());
        assert!(app.textarea.lines().join("\n").is_empty());

        kill_composer_line_into_yank(&mut app, "killed text");

        // Alt+Down pulls the stashed draft into a fresh textarea; the killed
        // text must still be pasteable.
        app.navigate_queue_down();
        assert_eq!(app.textarea.lines().join("\n"), "older draft");
        assert_eq!(app.textarea.yank_text(), "killed text");

        app.textarea.paste();
        assert_eq!(app.textarea.lines().join("\n"), "older draftkilled text");
    }

    #[test]
    fn session_history_navigation_preserves_yank_buffer() {
        let mut app = make_app_with_events(vec![user_ev("first"), assistant_ev("reply")]);
        kill_composer_line_into_yank(&mut app, "killed text");

        app.step_back();
        assert_eq!(app.textarea.lines().join("\n"), "first");
        assert_eq!(app.textarea.yank_text(), "killed text");

        app.step_forward();
        assert!(app.textarea.lines().join("\n").is_empty());
        assert_eq!(app.textarea.yank_text(), "killed text");
    }

    #[test]
    fn reset_textarea_preserves_yank_buffer() {
        let mut app = make_app();
        kill_composer_line_into_yank(&mut app, "killed text");
        app.reset_textarea();
        assert!(app.textarea.lines().join("\n").is_empty());
        assert_eq!(app.textarea.yank_text(), "killed text");
    }

    #[tokio::test]
    async fn interrupt_while_editing_popped_steering_stashes_it_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        app.begin_agent_turn();
        app.runtime.queued_steering = vec!["older pending".into()];
        app.runtime.queue_selection = Some(crate::agent_runtime::QueueSelection::PendingSteering {
            text: "selected original".into(),
            consumed: false,
        });
        app.textarea = ratatui_textarea::TextArea::new(vec!["edited selection".to_string()]);
        install_test_agent_task(&mut app);

        app.apply_agent_event(crate::agent::types::AgentEvent::TurnEnd);
        app.apply_agent_event(crate::agent::types::AgentEvent::Cancelled);

        assert_eq!(app.session.drafts, ["older pending", "edited selection"]);
        assert!(app.runtime.queued_steering.is_empty());
        assert_eq!(
            app.runtime.withdrawn_steering,
            ["older pending", "selected original"]
        );
        let session_id = app.session.current_session_id.as_deref().unwrap();
        assert_eq!(
            app.session
                .session_store
                .as_ref()
                .unwrap()
                .load_stash("/repo", session_id)
                .unwrap(),
            ["older pending", "edited selection"]
        );
    }

    #[tokio::test]
    async fn interrupted_runner_error_recovers_unconsumed_steering() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        app.begin_agent_turn();
        install_test_agent_task(&mut app);
        app.runtime.abort_stage = crate::agent::CancelLevel::HardAbort;
        app.runtime.queued_steering = vec!["queued before error".into()];

        app.apply_agent_event(crate::agent::types::AgentEvent::Error {
            error: ProviderError::other("test", "cancelled"),
            diagnostics: Box::default(),
            partial_content: String::new(),
            partial_thinking: None,
        });

        assert_eq!(app.session.drafts, ["queued before error"]);
        assert!(app.runtime.queued_steering.is_empty());
    }

    #[tokio::test]
    async fn interrupted_runner_done_recovers_unconsumed_steering() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        app.begin_agent_turn();
        install_test_agent_task(&mut app);
        app.runtime.abort_stage = crate::agent::CancelLevel::SoftStop;
        app.runtime.queued_steering = vec!["first queued".into(), "second queued".into()];

        app.apply_agent_event(crate::agent::types::AgentEvent::Done);

        assert_eq!(app.session.drafts, ["first queued", "second queued"]);
        assert!(app.runtime.queued_steering.is_empty());
        let session_id = app.session.current_session_id.as_deref().unwrap();
        assert_eq!(
            app.session
                .session_store
                .as_ref()
                .unwrap()
                .load_stash("/repo", session_id)
                .unwrap(),
            ["first queued", "second queued"]
        );
    }

    #[tokio::test]
    async fn abort_recovers_pending_steering_and_delayed_consumption_removes_it_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        app.begin_agent_turn();
        install_test_agent_task(&mut app);
        app.runtime.queued_steering = vec!["same".into(), "same".into(), "later".into()];
        app.apply_agent_event(crate::agent::types::AgentEvent::TurnEnd);
        app.apply_agent_event(crate::agent::types::AgentEvent::Cancelled);
        assert!(app.runtime.queued_steering.is_empty());
        assert_eq!(app.session.drafts, ["same", "same", "later"]);

        app.apply_agent_event(crate::agent::types::AgentEvent::SteeringConsumed {
            text: "same".into(),
        });
        assert_eq!(app.session.drafts, ["same", "later"]);
        assert_eq!(app.runtime.withdrawn_steering, ["same", "later"]);
        let events = app.session.session_state.as_ref().unwrap().events();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, SessionEvent::UserMessage { content, .. } if content == "same"))
                .count(),
            1
        );
    }

    #[test]
    fn alt_down_from_steering_moves_it_to_stash_not_back_to_runner() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        app.begin_agent_turn();
        app.runtime.queued_steering = vec!["pending note".into()];

        app.navigate_queue_up();
        assert_eq!(app.textarea.lines().join("\n"), "pending note");
        assert!(app.runtime.queued_steering.is_empty());
        app.navigate_queue_down();

        assert!(app.textarea.lines().join("\n").is_empty());
        assert_eq!(app.session.drafts, ["pending note"]);
        assert!(app.runtime.queued_steering.is_empty());
        assert!(app.runtime.queue_selection.is_none());
    }

    #[test]
    fn unified_navigation_moves_steering_to_front_of_stash() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store =
            crate::session::SessionStore::open_at(tmp.path().join("sessions")).expect("open store");
        let mut app = make_app();
        app.session.session_store = Some(store);
        app.session.current_cwd = "/repo".to_string();
        let session_id = app.session.ensure_persistent_session_id().unwrap();
        app.session
            .session_store
            .as_ref()
            .unwrap()
            .save_stash("/repo", &session_id, &["older stash".into()])
            .unwrap();
        app.begin_agent_turn();
        app.runtime.queued_steering = vec!["A".into(), "B".into(), "C".into()];
        app.session.drafts = vec!["older stash".into()];

        app.navigate_queue_up();
        assert_eq!(app.textarea.lines().join("\n"), "C");
        assert_eq!(app.queued_steering(), ["A", "B"]);
        app.navigate_queue_up();
        assert_eq!(app.textarea.lines().join("\n"), "B");
        assert_eq!(app.session.drafts, ["C", "older stash"]);
        assert_eq!(app.queued_steering(), ["A"]);
        app.navigate_queue_down();
        assert_eq!(app.textarea.lines().join("\n"), "C");
        assert_eq!(app.session.drafts, ["B", "C", "older stash"]);
        assert_eq!(app.queued_steering(), ["A"]);
    }

    // ── commit_step_branch ask_user preservation ───────────────────────────

    #[test]
    fn commit_step_branch_preserves_ask_user_turn() {
        // When stepping back to an ask_user ToolResult and committing a
        // branch, the ask_user ToolCall (the question) must be preserved.
        // The old ToolResult is excluded; the caller (finish_pending_ask)
        // appends the replacement ToolResult.
        let tmp = tempfile::tempdir().expect("tempdir");
        let sessions_dir = tmp.path().join("sessions");
        let store = crate::session::SessionStore::open_at(sessions_dir).expect("open store");

        let mut app = make_app_with_events(vec![
            user_ev("start"),
            assistant_ev("thinking…"),
            // Completed tool call from the same turn (not ask_user).
            crate::session_event::SessionEvent::ToolCall {
                id: "bash1".to_string(),
                name: "bash".to_string(),
                args: serde_json::json!({"command": "ls"}),
                include_in_llm: true,
                timestamp: ts(),
            },
            crate::session_event::SessionEvent::ToolResult {
                id: "bash1".to_string(),
                name: "bash".to_string(),
                content: "output".to_string(),
                image_data: None,
                is_error: false,
                display_range: None,
                include_in_llm: true,
                timestamp: ts(),
            },
            // The ask_user turn:
            assistant_ev("which option?"),
            ask_user_call_ev("pick one"),
            ask_user_result_ev("ask_1", "old answer"),
            // More events after (should not be in branch):
            assistant_ev("thanks"),
            user_ev("next"),
        ]);
        app.session.session_store = Some(store);
        app.session.current_cwd = tmp.path().to_string_lossy().to_string();

        // Step back to the ask_user ToolResult boundary (index 6).
        // Boundaries: UserMsg(0), ask_user ToolResult(6), UserMsg(8)
        app.step_back(); // -> last UserMessage (8)
        app.step_back(); // -> ask_user ToolResult (6)
        assert_eq!(app.step_back.cursor, Some(6));

        // Set a new answer and commit the branch. A fresh projection starts
        // its display-generation counter over, so old per-message render
        // cache entries must not survive the session switch.
        app.log_view
            .expanded_blocks
            .insert("old-session-block".into());
        app.textarea = ratatui_textarea::TextArea::new(vec!["new answer".to_string()]);
        let committed = app.commit_step_branch();
        assert!(committed.is_some());
        assert!(app.log_view.expanded_blocks.is_empty());
        assert!(app.log_view.visual_baseline.is_none());

        let ss = app.session.session_state.as_ref().unwrap();
        // Events: user(0), asst(1), bash_call(2), bash_result(3),
        //         asst("which option?")(4), ask_user_call(5) = 6 events.
        // The ask_user turn is preserved; old ToolResult and everything after excluded.
        assert_eq!(ss.events().len(), 6);

        // Verify the ask_user ToolCall is present (unpaired — waiting for caller
        // to append the replacement ToolResult).
        let has_ask_call = ss.events().iter().any(|e| {
            matches!(e, crate::session_event::SessionEvent::ToolCall { id, name, .. }
                if id == "ask_1" && name == "ask_user")
        });
        assert!(has_ask_call, "ask_user ToolCall must be preserved");

        // The old ask_user ToolResult must not be present.
        let has_old_result = ss.events().iter().any(|e| {
            matches!(e, crate::session_event::SessionEvent::ToolResult { id, name, content, .. }
                if id == "ask_1" && name == "ask_user" && content == "old answer")
        });
        assert!(!has_old_result, "old ask_user ToolResult must be excluded");

        // The paired bash ToolCall still has its result.
        let has_bash_result = ss.events().iter().any(|e| {
            matches!(e, crate::session_event::SessionEvent::ToolResult { id, name, .. }
                if id == "bash1" && name == "bash")
        });
        assert!(has_bash_result, "bash ToolResult must be preserved");
    }
}
