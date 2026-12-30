use clap::{CommandFactory, FromArgMatches, Parser};
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate, PathCompleter};
use crossterm::{
    event::{Event, EventStream, MouseButton, MouseEventKind},
    execute,
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};
use futures_util::StreamExt;
use ratatui::Terminal;
use std::{
    io,
    io::ErrorKind,
    sync::{Arc, Mutex},
};

mod agent;
mod agent_runtime;
mod agents;
mod at_file;

mod atomic_file;

mod agent_turn_state;
mod app;
mod app_agent_handlers;
mod app_event;
mod app_interaction;
mod app_submission;
mod ask_user_state;
mod auth;
mod clipboard;
mod commands;
mod completion;
mod completion_state;
mod config;
mod context_view_state;
mod context_window;
mod debug_log;
mod desktop_notification;
mod dirs;
mod event_log;
mod export;
mod features;
mod hook_ipc;
mod hooks;
mod input;
mod keybindings;
mod live_turn;
mod llm;
mod log_view_state;
mod login_state;
mod markdown;
mod migrate;
mod mouse_select;
mod print_mode;
mod process;
mod projection;
mod provider;
mod provider_instance;
mod provider_manager;
mod provider_setup;
#[cfg(all(feature = "restart", unix))]
mod restart;
mod selection_state;
mod session;
mod session_event;
mod session_ipc;
mod session_manager;
mod session_state;
mod shell;
mod shell_state;
mod skills;
mod step_back_state;
#[cfg(unix)]
mod sudo_ipc;
#[cfg(unix)]
mod sudo_state;
mod terminal;
mod theme;
mod theme_demo;
mod thinking;
mod tool_presentation;
mod tracked;
pub(crate) mod ui;

use agent::tools::custom::custom_tool_dirs;
use agent::{
    AgentLoopConfig, FileTracker, ToolOutputLog,
    tools::{custom::load_custom_tools, register_builtin_tools},
};
use agents::load_agents;
use app::App;
use app_event::{AppEvent, SendIgnore};

use config::XiConfig;
use hook_ipc::HookIpcPublisherHandle;
use llm::{LlmProvider, Message};
use provider::{ThinkingSupport, build_provider_for_instance, thinking_support_for_instance};
use provider_instance::AuthMode;
use provider_instance::BackendPreset;
use provider_instance::ProviderInstance;
use provider_manager::PendingProviderSetup;
use provider_manager::ProviderSetupStep;
use thinking::ThinkingLevel;

// ── CLI definition ────────────────────────────────────────────────────────────

/// xi — a terminal-based AI coding agent
#[derive(Debug, Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// LLM provider to use (must match a configured provider instance id).
    #[arg(long, short = 'P', value_name = "PROVIDER")]
    provider: Option<String>,

    /// Agent profile to use (must match a discovered agent name).
    #[arg(long, value_name = "AGENT")]
    agent: Option<String>,

    /// Model name to use (e.g. gpt-4o, llama3.1).
    #[arg(long, short = 'm', value_name = "MODEL")]
    model: Option<String>,

    /// Run in non-interactive mode: print the response to stdout and exit
    /// without starting the UI.  Requires --prompt or --prompt-file.
    #[arg(
        long,
        short = 'p',
        conflicts_with_all = ["theme_demo", "print_system_prompt"]
    )]
    print: bool,

    /// Prompt to submit at startup (in the UI, or headless with --print).
    #[arg(long, value_name = "PROMPT", conflicts_with = "prompt_file")]
    prompt: Option<String>,

    /// Submit the UTF-8 contents of PATH as the initial prompt.
    #[arg(long, value_name = "PATH")]
    prompt_file: Option<std::path::PathBuf>,

    /// Auto-resume the most recent session for the current working directory.
    #[arg(long)]
    resume: bool,

    /// Resume a specific session by ID (used by the `restart_host` tool).
    #[cfg(all(feature = "restart", unix))]
    #[arg(long, value_name = "SESSION_ID")]
    resume_session: Option<String>,

    #[command(flatten)]
    features: features::FeatureArgs,

    /// Print the file-system paths xi uses and exit.
    #[arg(long)]
    print_dirs: bool,

    /// Render the system prompt and print it to stdout without starting a session.
    #[arg(
        long,
        conflicts_with_all = [
            "print_dirs",
            "print",
            "prompt",
            "prompt_file",
            "resume",
            "theme_demo"
        ]
    )]
    print_system_prompt: bool,

    /// Path to a theme.toml file. Overrides the `theme` key in config.toml.
    #[arg(long, value_name = "PATH")]
    theme: Option<std::path::PathBuf>,

    /// Start with a representative transcript using the local test provider.
    #[arg(long)]
    theme_demo: bool,
}

// ── Shell completion ──────────────────────────────────────────────────────────

/// Answer a shell completion request and exit, or return immediately when the
/// process was started normally.
///
/// `COMPLETE=zsh xi` prints the registration script the user sources from
/// their shell.  The completion calls that script makes later run with
/// `COMPLETE` set plus the words typed so far.  Called first thing in `main`
/// so a TAB press never migrates data, initialises logging, or fails loudly on
/// a broken config.
fn complete_shell_words() {
    clap_complete::CompleteEnv::with_factory(completion_command).complete();
}

/// The command definition used by the completion engine: the normal CLI plus
/// value completers for options whose candidates come from the user's
/// environment instead of from clap.
fn completion_command() -> clap::Command {
    Cli::command()
        // The binary users type is `xi`; the crate name would otherwise bind
        // the registration script to `xi-agent`.
        .name("xi")
        .mut_arg("provider", |arg| {
            arg.add(ArgValueCompleter::new(complete_providers))
        })
        .mut_arg("agent", |arg| {
            arg.add(ArgValueCompleter::new(complete_agents))
        })
        .mut_arg("model", |arg| {
            arg.add(ArgValueCompleter::new(complete_models))
        })
        .mut_arg("prompt_file", |arg| {
            arg.value_hint(clap::ValueHint::FilePath)
        })
        .mut_arg("theme", |arg| {
            arg.add(ArgValueCompleter::new(theme_completer()))
        })
}

fn complete_providers(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    // Completion never reports configuration problems to the terminal.
    let Ok(config) = XiConfig::load() else {
        return Vec::new();
    };
    filter_candidates(provider_candidates(&config), strip_value_prefix(current))
}

fn complete_agents(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    filter_candidates(
        agent_candidates(&load_agents()),
        strip_value_prefix(current),
    )
}

fn complete_models(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Ok(config) = XiConfig::load() else {
        return Vec::new();
    };
    filter_candidates(model_candidates(&config), strip_value_prefix(current))
}

/// `--provider=gpt` is a single shell word; the value being completed starts
/// after the option and its `=`.  Splitting is the shell's job, so do it
/// here rather than expecting every shell to hand over bare values.
fn strip_value_prefix(current: &std::ffi::OsStr) -> std::ffi::OsString {
    let Some(text) = current.to_str() else {
        return current.to_owned();
    };
    // Only `--provider=` introduces a value; `--provider=we` must keep its
    // leading dashes so the value prefix is still honoured.
    let Some(option_end) = text.rfind('=') else {
        return current.to_owned();
    };
    std::ffi::OsString::from(&text[option_end + 1..])
}

/// Themes are TOML files; directories stay visible so the user can descend.
fn theme_completer() -> PathCompleter {
    PathCompleter::any().filter(|path| {
        path.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension == "toml")
    })
}

/// Keep only candidates matching the word being completed, in a stable order.
fn filter_candidates(
    candidates: impl IntoIterator<Item = CompletionCandidate>,
    current: impl AsRef<std::ffi::OsStr>,
) -> Vec<CompletionCandidate> {
    let prefix = current.as_ref().to_string_lossy().into_owned();
    let mut candidates: Vec<CompletionCandidate> = candidates
        .into_iter()
        .filter(|candidate| {
            candidate
                .get_value()
                .to_string_lossy()
                .starts_with(&*prefix)
        })
        .collect();
    candidates.sort();
    candidates
}

/// Every provider instance xi would accept for `--provider`, annotated with
/// its backend.
fn provider_candidates(config: &XiConfig) -> Vec<CompletionCandidate> {
    config
        .resolve_effective_providers()
        .into_iter()
        .map(|instance| {
            CompletionCandidate::new(instance.id).help(Some(instance.backend_preset.label().into()))
        })
        .collect()
}

/// Selectable agent profiles; subagents are only reachable from the
/// orchestrator, so they are not offered as `--agent` values.
fn agent_candidates(agents: &[agents::AgentMeta]) -> Vec<CompletionCandidate> {
    agents
        .iter()
        .filter(|agent| agent.mode == agents::AgentMode::Primary)
        .map(|agent| {
            let candidate = CompletionCandidate::new(agent.name.clone());
            if agent.description.is_empty() {
                candidate
            } else {
                candidate.help(Some(agent.description.clone().into()))
            }
        })
        .collect()
}

/// Model names xi already knows about: the effective model of every provider
/// instance, annotated with the instances that would use it.
fn model_candidates(config: &XiConfig) -> Vec<CompletionCandidate> {
    let mut providers_by_model: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for instance in config.resolve_effective_providers() {
        providers_by_model
            .entry(instance.effective_model().to_string())
            .or_default()
            .push(instance.id);
    }
    providers_by_model
        .into_iter()
        .map(|(model, providers)| {
            CompletionCandidate::new(model).help(Some(providers.join(", ").into()))
        })
        .collect()
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Build a [`FileTracker`] pre-configured to ignore xi-agent's own generated files:
///
/// - Session files (data dir `sessions/` subtree).
/// - Debug logs (cache dir).
/// - Instruction files named `AGENTS.md` or `SKILL.md` (matched by filename).
fn build_file_tracker() -> FileTracker {
    let excluded_prefixes: Vec<std::path::PathBuf> = dirs::PROJECT_DIRS
        .as_ref()
        .map(|d| vec![d.data_dir().join("sessions"), d.cache_dir().to_path_buf()])
        .unwrap_or_default();

    FileTracker::with_exclusions(excluded_prefixes, &["AGENTS.md", "SKILL.md"])
}

fn read_initial_prompt(
    prompt: Option<String>,
    prompt_file: Option<std::path::PathBuf>,
) -> io::Result<Option<String>> {
    match (prompt, prompt_file) {
        (Some(text), None) => Ok(Some(text)),
        (None, Some(path)) => std::fs::read_to_string(&path).map(Some).map_err(|e| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("failed to read initial prompt file {}: {e}", path.display()),
            )
        }),
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(io::Error::new(
            ErrorKind::InvalidInput,
            "--prompt and --prompt-file cannot be used together",
        )),
    }
}

/// Minimal phase timer for startup profiling. Each `mark` logs the elapsed
/// time since the previous mark (and since process start) via `log::debug!`,
/// so it is a no-op unless `XI_DEBUG` enables the debug log.
struct StartupTimer {
    start: std::time::Instant,
    last: std::time::Instant,
}

impl StartupTimer {
    fn new() -> Self {
        let now = std::time::Instant::now();
        Self {
            start: now,
            last: now,
        }
    }

    fn mark(&mut self, name: &str) {
        let now = std::time::Instant::now();
        log::debug!(
            target: "startup",
            "phase={name} elapsed_ms={:.2} total_ms={:.2}",
            (now - self.last).as_secs_f64() * 1000.0,
            (now - self.start).as_secs_f64() * 1000.0,
        );
        self.last = now;
    }
}

fn main() -> io::Result<()> {
    // Completion is answered before the runtime exists so a TAB press pays for
    // neither runtime startup nor any other startup work in `run_main`.
    complete_shell_words();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime")
        .block_on(run_main())
}

async fn run_main() -> io::Result<()> {
    #[cfg(unix)]
    if let Some(context) = sudo_ipc::helper_context() {
        let context = context.map_err(io::Error::other)?;
        let prompt = std::env::args_os()
            .nth(1)
            .map(|value| value.to_string_lossy().into_owned());
        return context.run(prompt).await;
    }

    let mut timer = StartupTimer::new();
    migrate::run();
    timer.mark("migrate::run");
    debug_log::init_logging();
    timer.mark("debug_log::init_logging");
    #[cfg(windows)]
    desktop_notification::pin_com_mta();

    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    let feature_overrides = cli.features.overrides(&matches);
    timer.mark("Cli::parse");

    if cli.print_dirs {
        dirs::print_dirs();
        return Ok(());
    }

    let initial_prompt = read_initial_prompt(cli.prompt, cli.prompt_file)?;
    timer.mark("read_initial_prompt");

    let mut config = XiConfig::load().map_err(|e| {
        eprintln!(
            "error: failed to load config.toml: {e}\n\
             Refusing to start with default config to prevent data loss.\n\
             Fix or restore ~/.config/xi/config.toml and try again."
        );
        io::Error::other("config load failed")
    })?;
    timer.mark("XiConfig::load");
    let features = features::FeatureState::new(config.feature_overrides(), feature_overrides);
    let session_ipc_enabled = features.enabled(features::Feature::SessionIpc);

    let discovered_agents = load_agents();
    let selected_agent = agents::select_startup_agent(
        &discovered_agents,
        cli.agent.as_deref(),
        config.agent.as_deref(),
    )?;
    let active_agent_name = selected_agent.as_ref().map(|agent| agent.name.clone());

    // --theme flag overrides config.toml theme path
    if let Some(theme_path) = cli.theme {
        config.theme = Some(theme_path);
    }

    if cli.print_system_prompt {
        // Resolve provider/model using the same precedence as interactive mode.
        // These selections do not alter today's prompt template, but resolving
        // them ensures CLI overrides and invalid provider IDs behave consistently.
        let instance = provider_setup::resolve_provider_instance(cli.provider.as_deref(), &config)
            .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
        let _instance = provider_setup::with_resolved_model(cli.model.as_deref(), &instance);

        let tracker = Arc::new(Mutex::new(build_file_tracker()));
        let ctx = load_context(None, &tracker, session_ipc_enabled);
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_string());
        let agent = selected_agent.as_ref();
        let mut tools = if let Some(agent) = agent {
            agents::filter_tools(&ctx.tools, &agent.include_tools, &agent.exclude_tools)
        } else {
            ctx.tools
        };
        let loaded_skills = agents::select_skills(&ctx.skills, agent);
        agent::tools::set_learnable_skills(&mut tools, ctx.skills.clone());
        let system_prompt = agent::build_system_prompt(&tools, &cwd, &loaded_skills, agent);
        println!("{system_prompt}");
        return Ok(());
    }

    // Load theme (missing file → built-in defaults)
    let theme_path = config.theme.clone().unwrap_or_else(|| {
        crate::dirs::project_dirs()
            .map(|d| d.config_dir().join("theme.toml"))
            .unwrap_or_else(|_| std::path::PathBuf::from("theme.toml"))
    });
    let theme = match crate::theme::Theme::load(&theme_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("warning: failed to load theme: {e}");
            crate::theme::Theme::default()
        }
    };
    timer.mark("theme load");

    // Built-in hosted providers are always available from the static catalog.
    // Config only stores user-configured instances and overrides.

    // ── Non-interactive (--print / -p) mode ───────────────────────────────────
    if cli.print {
        features.validate_print_mode()?;
        let Some(prompt) = initial_prompt else {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "--print requires a prompt: pass --prompt <PROMPT> or --prompt-file <PATH>",
            ));
        };
        return print_mode::run_print_mode(
            prompt,
            cli.provider.as_deref(),
            cli.model.as_deref(),
            selected_agent.as_ref(),
            &config,
            &features,
        )
        .await;
    }

    // Priority: --provider flag > config.toml > default.
    let initial_instance = if cli.theme_demo {
        provider_instance::ProviderInstance::new("test", BackendPreset::Test)
    } else {
        provider_setup::resolve_provider_instance(cli.provider.as_deref(), &config)
            .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?
    };

    // Priority: --model flag > config.toml > provider default. Theme demo
    // deliberately overrides both configured provider and model.
    let initial_instance = if cli.theme_demo {
        provider_setup::with_resolved_model(Some("test"), &initial_instance)
    } else {
        provider_setup::with_resolved_model(cli.model.as_deref(), &initial_instance)
    };
    timer.mark("resolve_provider_instance");
    let initial_model = initial_instance.effective_model().to_string();
    let initial_thinking =
        provider_setup::resolve_thinking_level_for_model(&config, &initial_model);
    let window_folder = std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| ".".to_string());
    let window_title = format!("ξ - {window_folder}");
    let initial_session_events = if cli.theme_demo {
        theme_demo::demo_events()
    } else {
        Vec::new()
    };

    let (mut terminal, mut keyboard_enhancements_enabled) = terminal::init_terminal(&window_title)?;
    timer.mark("terminal::init_terminal");

    let file_tracker = Arc::new(Mutex::new(build_file_tracker()));
    timer.mark("build_file_tracker");
    let tool_output_log = Arc::new(std::sync::Mutex::new(ToolOutputLog::new("init")));
    let mut hook_ipc_config = config.hook_ipc.clone();
    hook_ipc_config.enabled = features.enabled(features::Feature::HookIpc);
    let hook_ipc = HookIpcPublisherHandle::new(&hook_ipc_config);

    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string());

    let mut app = App::new(
        initial_instance,
        &initial_model,
        initial_thinking,
        AgentLoopConfig {
            tools: std::collections::HashMap::new(),
            file_tracker: Arc::clone(&file_tracker),
            tool_output_log: Arc::clone(&tool_output_log),
            session_events: initial_session_events.clone(),
            current_model: initial_model.clone(),
            auto_compaction_enabled: features.enabled(features::Feature::AutoCompaction),
            manual_compaction_requested: false,
            manual_compaction_instructions: None,
            executor: std::sync::Arc::new(crate::agent::DefaultToolExecutor::new()),
            system_prompt: None,
            hooks: crate::hooks::load_hooks(&cwd, &config.hooks),
            hook_ipc: hook_ipc.clone(),
            session_id: String::new(),
        },
        config.display.clone(),
        config.throbber.clone(),
        features,
    );
    timer.mark("App::new (incl. load_hooks)");
    app.theme = theme;
    app.notification_backend = config.notification_backend;

    let app_event_tx = app.app_event_tx();
    #[cfg(unix)]
    let _sudo_server = match sudo_ipc::Server::bind(app_event_tx.clone()) {
        Ok(server) => Some(server),
        Err(error) => {
            log::debug!("sudo IPC unavailable: {error}");
            None
        }
    };

    // Record the desired agent now; the actual system-prompt rebuild happens
    // once the context (tools, skills, agents) has been loaded, either by the
    // background task below or synchronously on first submit.
    app.active_agent = active_agent_name;

    // Load tools, skills, and agents on a background thread so the prompt
    // appears instantly. The result is applied when the `ContextLoaded` event
    // is received by the event loop. If the user submits before that happens
    // (e.g. `--prompt`), the submit path loads the context synchronously.
    {
        let tx = app_event_tx.clone();
        let ft = Arc::clone(&file_tracker);
        tokio::task::spawn_blocking(move || {
            let ctx = load_context(Some(tx.clone()), &ft, session_ipc_enabled);
            tx.send_ignore(AppEvent::ContextLoaded(ctx));
        });
    }
    timer.mark("spawn background context load");

    app.init_session_persistence(cwd.clone());
    timer.mark("init_session_persistence");

    // Resume needs the configured provider definitions available so a saved
    // provider id can be resolved before the first provider is built.
    app.provider.instances = config.resolve_effective_providers();
    if cli.resume {
        app.resume_latest_for_current_cwd();
    }
    #[cfg(all(feature = "restart", unix))]
    if let Some(session_id) = cli.resume_session.as_deref() {
        app.resume_session_by_id(session_id);
        app.pending_restart_continue = app.complete_pending_restart();
    }
    if !initial_session_events.is_empty() {
        let session_id = app.session.ensure_session_id();
        if let Some(store) = app.session.session_store.as_ref()
            && let Ok(path) = store.resolve_event_log_path(&session_id)
            && let Ok(log) =
                crate::event_log::EventLog::new_from_events(path, &initial_session_events)
        {
            app.session.session_state =
                Some(crate::session_state::SessionState::from_event_log(log));
        }
    }
    let _ipc_server = if session_ipc_enabled {
        match session_ipc::IpcServer::bind(std::path::Path::new(&cwd), app_event_tx.clone()) {
            Ok(server) => server,
            Err(error) => {
                log::debug!("session IPC unavailable: {error}");
                None
            }
        }
    } else {
        None
    };

    app.provider.instances = config.resolve_effective_providers();
    timer.mark("resolve_effective_providers");
    // Mark provider as explicitly selected when a provider was configured
    // (from config.toml or --provider flag), as opposed to the fallback.
    if config.provider.is_some() || cli.provider.is_some() || cli.theme_demo {
        app.provider.provider_selected = true;
    }
    provider_setup::maybe_warn_thinking_unsupported(&mut app);

    let mut initial_prompt = initial_prompt;

    loop {
        // Build (or re-build) the provider for the current instance.
        // When no provider has been explicitly selected, skip the build
        // to avoid spurious "not authenticated" notices on fresh install.
        timer.mark("pre provider build");
        let provider = if !app.provider.provider_selected {
            Arc::new(provider_setup::UnavailableProvider {
                message: String::new(),
            }) as Arc<dyn LlmProvider + Send + Sync>
        } else {
            match build_provider_for_instance(
                &app.provider.current_instance,
                app.provider.current_thinking,
                &config,
            ) {
                Ok(p) => p,
                Err(e) => {
                    let msg = format!("[provider unavailable: {e}]");
                    log::debug!(
                        "provider build failed: provider={} model={} err={}",
                        app.provider.current_instance.id,
                        app.provider.current_model,
                        e
                    );
                    app.push_notice(llm::Message::assistant(msg.clone()));
                    Arc::new(provider_setup::UnavailableProvider { message: msg })
                        as Arc<dyn LlmProvider + Send + Sync>
                }
            }
        };
        timer.mark("build_provider_for_instance");

        if app.login.retry_after_refresh {
            app.login.retry_after_refresh = false;
            app.retry_last_request(&provider);
        }

        if app.login.retry_model_fetch_after_refresh {
            app.login.retry_model_fetch_after_refresh = false;
            app.start_model_fetch(&provider);
        }

        if app.should_auto_query_model() {
            app.start_model_fetch(&provider);
        }

        // On clean install with no provider selected, show the login menu
        // automatically so the user can connect to a service.
        if !app.provider.provider_selected
            && !app.selection.active
            && app.provider.setup_step == ProviderSetupStep::Idle
        {
            app.enter_login_selection_mode();
        }

        if initial_prompt.is_some() && app.provider.provider_selected {
            let prompt = initial_prompt.take().expect("initial prompt was present");
            app.textarea = ratatui_textarea::TextArea::from(vec![prompt]);
            app.submit_chat_message(&provider);
        }

        #[cfg(all(feature = "restart", unix))]
        if app.pending_restart_continue && app.provider.provider_selected {
            app.pending_restart_continue = false;
            app.launch_turn(&provider);
        }

        match run(&mut terminal, &mut app, &provider, &config, &mut timer).await {
            Ok(RunResult::Quit) | Err(_) => {
                #[cfg(unix)]
                app.sudo.shutdown();
                break;
            }

            #[cfg(all(feature = "restart", unix))]
            Ok(RunResult::Restart) => {
                // The restart_host tool requested a re-exec.  Restore the
                // terminal, then exec the current binary resuming the session.
                let _ = terminal::shutdown_terminal(&mut terminal, keyboard_enhancements_enabled);
                let session_id = app.session.current_session_id.clone().unwrap_or_default();
                let err = crate::restart::exec_self(&session_id, &app.features.restart_args());
                // exec() returns only on failure.
                eprintln!("restart failed: {err}");
                std::process::exit(1);
            }

            #[cfg(unix)]
            Ok(RunResult::Terminate(code)) => {
                // OS signal received — completed turns are already persisted
                // via the event log.  Install a last-resort guard against hung
                // cleanup, then restore the terminal and exit.
                terminal::install_termination_guard();
                let _ = terminal::shutdown_terminal(&mut terminal, keyboard_enhancements_enabled);
                std::process::exit(code);
            }

            Ok(RunResult::RefreshScreen) => {
                terminal.clear()?;
            }

            Ok(RunResult::Suspend) => {
                terminal::suspend_interactive_ui(&mut terminal, keyboard_enhancements_enabled)?;
                terminal = terminal::recreate_terminal(
                    terminal,
                    &mut keyboard_enhancements_enabled,
                    &window_title,
                )?;
            }

            Ok(RunResult::RebuildProvider) => {}

            Ok(RunResult::ReloadContext) => {
                handle_reload_context(&mut app, &file_tracker, app_event_tx.clone());
            }

            Ok(RunResult::NewSession) => {
                handle_new_session(&mut app, &file_tracker, app_event_tx.clone());
            }

            Ok(RunResult::ChangeModel {
                name,
                prompt_thinking_selection,
            }) => {
                handle_change_model(&mut app, &mut config, name, prompt_thinking_selection);
            }

            Ok(RunResult::ChangeProvider(id)) => {
                if handle_change_provider(&mut app, &mut config, id) {
                    continue;
                }
            }

            Ok(RunResult::AddProvider(instance)) => {
                handle_add_provider(&mut app, &mut config, instance);
            }

            Ok(RunResult::UpdateProvider {
                original_id,
                instance,
            }) => {
                handle_update_provider(&mut app, &mut config, original_id, instance);
            }

            Ok(RunResult::RemoveProvider(id)) => {
                handle_remove_provider(&mut app, &mut config, id);
            }

            Ok(RunResult::ChangeThinking(level)) => {
                handle_change_thinking(&mut app, &mut config, level);
            }

            Ok(RunResult::ConfigureProvider {
                instance,
                url,
                api_key,
            }) => {
                handle_configure_provider(&mut app, &mut config, instance, url, api_key);
            }
        }
    }

    terminal::shutdown_terminal(&mut terminal, keyboard_enhancements_enabled)?;

    Ok(())
}

use input::{RunResult, apply_paste, handle_key_event, provider_setup_requires_api_key};

// ── Signal event abstraction ─────────────────────────────────────────────

/// A signal event delivered from the OS to the event loop.
enum SignalEvent {
    /// Process should terminate with the given exit code.
    #[cfg(unix)]
    Terminate(i32),
    /// Process should suspend (SIGTSTP).
    #[cfg(unix)]
    Suspend,
}

/// Wait for the next OS signal that requires action.
///
/// Registers handlers for SIGTERM, SIGINT, SIGHUP, SIGQUIT, and SIGTSTP,
/// then races them against each other on Unix. On other platforms, the future
/// never resolves.
async fn next_signal() -> SignalEvent {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
        let mut sigint =
            signal(SignalKind::interrupt()).expect("failed to register SIGINT handler");
        let mut sighup = signal(SignalKind::hangup()).expect("failed to register SIGHUP handler");
        let mut sigquit = signal(SignalKind::quit()).expect("failed to register SIGQUIT handler");
        let mut sigtstp = signal(SignalKind::from_raw(libc::SIGTSTP))
            .expect("failed to register SIGTSTP handler");

        tokio::select! {
            _ = sigterm.recv() => SignalEvent::Terminate(0),
            _ = sigint.recv() => SignalEvent::Terminate(130),   // 128 + SIGINT(2)
            _ = sighup.recv() => SignalEvent::Terminate(129),   // 128 + SIGHUP(1)
            _ = sigquit.recv() => SignalEvent::Terminate(131),  // 128 + SIGQUIT(3)
            _ = sigtstp.recv() => SignalEvent::Suspend,
        }
    }
    #[cfg(not(unix))]
    {
        // On non-Unix, never resolve — signals don't apply.
        std::future::pending().await
    }
}

// ── Inner event loop ──────────────────────────────────────────────────────────

async fn run(
    terminal: &mut Terminal<terminal::Backend>,
    app: &mut App,
    provider: &Arc<dyn LlmProvider + Send + Sync>,
    config: &XiConfig,
    timer: &mut StartupTimer,
) -> io::Result<RunResult> {
    let mut crossterm_events = EventStream::new();
    // The throbber animations are designed for 8 FPS (125 ms per frame).
    let mut tick_interval = tokio::time::interval(std::time::Duration::from_millis(125));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Timestamp of the most recent key Press event other than Enter itself.
    // Used on Windows to detect paste-injected Enter events (see above).
    #[cfg(windows)]
    let mut last_key_at: Option<std::time::Instant> = None;

    // Draw unconditionally on the first iteration; subsequent draws are only
    // performed when something actually changed (dirty flag).
    let mut needs_redraw = true;

    let draw_frame = |terminal: &mut Terminal<_>, app: &mut App| -> io::Result<()> {
        execute!(io::stdout(), BeginSynchronizedUpdate)?;
        terminal.draw(|f| ui::draw(f, app))?;
        execute!(io::stdout(), EndSynchronizedUpdate)?;
        Ok(())
    };

    let mut first_draw = true;

    loop {
        if needs_redraw {
            draw_frame(&mut *terminal, app)?;
            if first_draw {
                first_draw = false;
                timer.mark("first_draw (prompt visible)");
            }
            needs_redraw = false;
            if app.runtime.pending_finalize {
                app.finalize_submission(provider);
            }
        }

        tokio::select! {
            // ── Terminal input ────────────────────────────────────────────────
            Some(Ok(ev)) = crossterm_events.next() => {
                match ev {
                    Event::Key(key) => {
                        needs_redraw = true;
                        if let Some(result) = handle_key_event(
                            app,
                            provider,
                            config,
                            key,
                            #[cfg(windows)]
                            &mut last_key_at,
                        ) {
                            if matches!(result, RunResult::Suspend) {
                                drop(crossterm_events);
                            }
                            return Ok(result);
                        }
                    }
                    Event::Mouse(mouse) => {
                        match mouse.kind {
                            MouseEventKind::ScrollUp => {
                                if app.context_view.active {
                                    app.context_view.scroll_up(3);
                                } else {
                                    app.scroll_up_lines(3);
                                }
                                needs_redraw = true;
                            }
                            MouseEventKind::ScrollDown => {
                                if app.context_view.active {
                                    app.context_view
                                        .scroll_down(3, app.context_view.max_scroll);
                                } else {
                                    app.scroll_down_lines(3);
                                }
                                needs_redraw = true;
                            }
                            MouseEventKind::Down(MouseButton::Left) => {
                                let col = mouse.column;
                                let row = mouse.row;
                                if app.mouse_select.handle_mouse_down(
                                    col, row,
                                    app.log_view.auto_scroll,
                                ) {
                                    app.log_view.auto_scroll = false;
                                    needs_redraw = true;
                                }
                            }
                            MouseEventKind::Moved => {
                                if app.mouse_select.handle_mouse_move(mouse.column, mouse.row) {
                                    needs_redraw = true;
                                }
                            }
                            MouseEventKind::Drag(MouseButton::Left) => {
                                app.mouse_select.handle_mouse_drag(
                                    mouse.column, mouse.row,
                                );
                                needs_redraw = true;
                            }
                            MouseEventKind::Up(MouseButton::Left) => {
                                let clicked_block = app.mouse_select.clicked_block();
                                let text = app.mouse_select.handle_mouse_up();
                                if let Some(text) = text {
                                    let _ = crate::clipboard::set_clipboard(&text);
                                } else if let Some((identity, click_row)) = clicked_block {
                                    if !app.log_view.auto_scroll {
                                        let line_idx = app.mouse_select.log_scroll
                                            + click_row
                                                .saturating_sub(app.mouse_select.log_area_top)
                                                as usize;
                                        let block_top = app
                                            .log_view
                                            .log_cache
                                            .cached_layout
                                            .as_ref()
                                            .and_then(|(_, _, _, layout)| {
                                                layout.block_start_line(&identity)
                                            })
                                            .unwrap_or(line_idx);
                                        let block_screen_top = block_top as isize
                                            - app.mouse_select.log_scroll as isize;
                                        app.log_view.pending_anchor =
                                            Some((identity.clone(), block_screen_top));
                                    }
                                    app.log_view.toggle_expanded(identity);
                                }
                                if let Some(saved) = app.mouse_select.take_saved_auto_scroll() {
                                    app.log_view.auto_scroll = saved;
                                }
                                needs_redraw = true;
                            }
                            _ => {}
                        }
                    },
                    Event::Paste(text)
                        if !app.login.active => {
                            apply_paste(app, provider, &text);
                            needs_redraw = true;
                        },
                    Event::Resize(_, _) => {
                        needs_redraw = true;
                    }
                    Event::FocusGained => {
                        app.terminal_focused = true;
                    }
                    Event::FocusLost => {
                        app.terminal_focused = false;
                    }
                    _ => {}
                }

                // If submit() prepared a user message, draw it immediately
                // so the user sees the message appear in the log before we
                // do the disk I/O in finalize_submission().
                if app.runtime.pending_finalize {
                    draw_frame(&mut *terminal, app)?;
                    // Prevent a redundant redraw on the next loop iteration.
                    needs_redraw = false;
                    app.finalize_submission(provider);
                }
            }

            // ── Background app events ───────────────────────────────────────
            Some(ev) = app.recv_app_event() => {
                needs_redraw = true;
                app.apply_app_event(ev);
                if app.runtime.pending_graceful_quit && !app.runtime.is_running() {
                    app.runtime.pending_graceful_quit = false;
                    return Ok(RunResult::Quit);
                }
                if let Some(text) = app.ipc_notifications.first().cloned() {
                    app.ipc_notifications.remove(0);
                    app.submit_with_text(text, provider);
                }
                if let Some((_connection_id, text, reply)) = app.take_ipc_prompt() {
                    let turn_id = crate::session_ipc::new_turn_id();
                    let event_start = app.session.session_state.as_ref().map_or(0, |state| state.events().len());
                    app.ipc_turn = Some((turn_id.clone(), event_start));
                    app.submit_with_text(text, provider);
                    let accepted = app.runtime.pending_finalize;
                    if !accepted { app.ipc_turn = None; app.ipc_owner = None; }
                    let _ = reply.send(Ok(serde_json::json!({"accepted": accepted, "mode": "prompt", "turn_id": accepted.then_some(turn_id)})));
                }
                if app.login.needs_rebuild {
                    app.login.needs_rebuild = false;
                    return Ok(RunResult::RebuildProvider);
                }
                #[cfg(all(feature = "restart", unix))]
                if app.pending_restart {
                    return Ok(RunResult::Restart);
                }
            }

            // ── Throbber animation tick ───────────────────────────────────────
            _ = tick_interval.tick() => {
                app.tick();
                // Redraw when the turn is active or when a token refresh is in
                // flight — the throbber should animate in both cases.
                if app.streaming() || app.login.refresh_in_progress {
                    needs_redraw = true;
                }
            }

            // ── OS signals (Unix) ─────────────────────────────────────────────
            sig = next_signal() => {
                match sig {
                    #[cfg(unix)]
                    SignalEvent::Terminate(code) => return Ok(RunResult::Terminate(code)),
                    #[cfg(unix)]
                    SignalEvent::Suspend => return Ok(RunResult::Suspend),
                }
            }
        }
    }
}

// ── Context loading ──────────────────────────────────────────────────────

/// The result of loading the agent context (tools, skills, agents) from disk.
///
/// The system prompt is deliberately *not* included: it is rebuilt from the
/// active agent via [`App::apply_loaded_context`] so that agent filtering is
/// applied consistently regardless of which path loaded the context (startup
/// background task, first-submit fallback, or a reload).
struct LoadedContext {
    tools: agent::ToolRegistry,
    skills: Vec<skills::SkillMeta>,
    agents: Vec<agents::AgentMeta>,
    custom_tool_count: usize,
}

impl std::fmt::Debug for LoadedContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedContext")
            .field("tools", &self.tools.len())
            .field("skills", &self.skills.len())
            .field("agents", &self.agents.len())
            .field("custom_tool_count", &self.custom_tool_count)
            .finish()
    }
}

/// Load tools, skills, and agents from disk.  Blocking (file I/O + subprocess
/// spawns for custom-tool `--describe` and Python detection), so callers should
/// run this on a blocking thread where startup latency matters.
fn load_context(
    app_event_tx: Option<tokio::sync::mpsc::UnboundedSender<AppEvent>>,
    file_tracker: &Arc<Mutex<FileTracker>>,
    session_ipc_enabled: bool,
) -> LoadedContext {
    let custom_tools = load_custom_tools(&custom_tool_dirs());
    let custom_tool_count = custom_tools.len();
    let agents = load_agents();
    let loaded_skills = Arc::new(skills::load_skills_for_agents(&agents, session_ipc_enabled));
    let tools = register_builtin_tools(
        app_event_tx,
        Arc::clone(file_tracker),
        Arc::clone(&loaded_skills),
        custom_tools,
        session_ipc_enabled,
    );
    LoadedContext {
        tools,
        skills: (*loaded_skills).clone(),
        agents,
        custom_tool_count,
    }
}

// ── Event-loop handlers ──────────────────────────────────────────────────

fn handle_reload_context(
    app: &mut App,
    file_tracker: &Arc<Mutex<FileTracker>>,
    app_event_tx: tokio::sync::mpsc::UnboundedSender<AppEvent>,
) {
    let ctx = load_context(
        Some(app_event_tx),
        file_tracker,
        app.features.enabled(features::Feature::SessionIpc),
    );
    let skills_count = ctx.skills.len();
    let custom_count = ctx.custom_tool_count;
    app.apply_loaded_context(ctx);
    app.push_notice(Message::assistant(format!(
        "[reloaded context: {} skill{}, {} custom tool{}]",
        skills_count,
        if skills_count == 1 { "" } else { "s" },
        custom_count,
        if custom_count == 1 { "" } else { "s" },
    )));
    app.completion.available_models = None;
}

fn handle_new_session(
    app: &mut App,
    file_tracker: &Arc<Mutex<FileTracker>>,
    app_event_tx: tokio::sync::mpsc::UnboundedSender<AppEvent>,
) {
    file_tracker.lock().unwrap().reset();
    app.clear_session_state();

    let ctx = load_context(
        Some(app_event_tx),
        file_tracker,
        app.features.enabled(features::Feature::SessionIpc),
    );
    let skills_count = ctx.skills.len();
    let custom_count = ctx.custom_tool_count;
    app.apply_loaded_context(ctx);
    app.push_notice(Message::assistant(format!(
        "[new session: {} skill{}, {} custom tool{}]",
        skills_count,
        if skills_count == 1 { "" } else { "s" },
        custom_count,
        if custom_count == 1 { "" } else { "s" },
    )));
    app.completion.available_models = None;
}

fn handle_change_model(
    app: &mut App,
    config: &mut XiConfig,
    name: String,
    prompt_thinking_selection: bool,
) {
    app.provider.current_instance.model = Some(name.clone());
    app.provider.current_model = name.clone();
    app.provider.current_model = name;
    app.provider.current_thinking =
        provider_setup::resolve_thinking_level_for_model(config, &app.provider.current_model);
    app.record_model_changed();
    app.record_thinking_level_changed();
    app.completion.available_models = None;
    provider_setup::persist_provider_model_selection_v2(config, app);
    app.provider.instances = config.resolve_effective_providers();
    provider_setup::maybe_warn_thinking_unsupported(app);
    if prompt_thinking_selection
        && thinking_support_for_instance(
            &app.provider.current_instance,
            &app.provider.current_model,
        ) == ThinkingSupport::Applied
    {
        app.enter_thinking_selection_mode();
    }
}

/// Returns `true` if the outer loop should `continue` (skip provider rebuild).
fn handle_change_provider(app: &mut App, config: &mut XiConfig, id: String) -> bool {
    if let Some(inst) = config.resolve_provider(&id) {
        app.provider.provider_selected = true;

        let requires_api_key = provider_setup_requires_api_key(&inst);
        if requires_api_key && inst.api_key.as_deref().unwrap_or("").is_empty() {
            app.provider.pending_setup = Some(PendingProviderSetup::from_instance(&inst));
            app.enter_provider_api_key_input_mode();
            return true;
        }

        if inst.backend_preset.def().auth_mode == AuthMode::OAuthLogin {
            let has_creds = match inst.backend_preset {
                BackendPreset::Copilot => auth::AuthStore::load_default()
                    .ok()
                    .and_then(|s| s.get_copilot())
                    .is_some(),
                BackendPreset::Codex => auth::AuthStore::load_default()
                    .ok()
                    .and_then(|s| s.get_codex())
                    .is_some(),
                BackendPreset::Gemini => auth::AuthStore::load_default()
                    .ok()
                    .and_then(|s| s.get_gemini())
                    .is_some(),
                _ => false,
            };
            if !has_creds {
                app.provider.current_instance = inst;
                app.provider.current_model = provider_setup::resolve_model_for_instance(
                    None,
                    &app.provider.current_instance,
                );
                app.provider.current_thinking = provider_setup::resolve_thinking_level_for_model(
                    config,
                    &app.provider.current_model,
                );
                app.start_login(&id);
                return true;
            }
        }

        app.provider.current_instance = inst;
        app.provider.current_model =
            provider_setup::resolve_model_for_instance(None, &app.provider.current_instance);
        app.provider.current_thinking =
            provider_setup::resolve_thinking_level_for_model(config, &app.provider.current_model);
        app.record_model_changed();
        app.record_thinking_level_changed();
        app.completion.available_models = None;
        provider_setup::persist_provider_model_selection_v2(config, app);
        app.provider.instances = config.resolve_effective_providers();
        provider_setup::maybe_warn_thinking_unsupported(app);
    }
    false
}

fn handle_add_provider(app: &mut App, config: &mut XiConfig, instance: ProviderInstance) {
    app.clear_pending_provider_setup();
    let instance_id = instance.id.clone();
    let current_model_for_instance = provider_setup::resolve_model_for_instance(None, &instance);
    config.upsert_provider(instance.clone());
    config.provider = Some(instance_id);
    app.provider.provider_selected = true;
    if let Err(e) = config.save() {
        log::debug!("failed to persist new provider config: {e}");
        app.push_notice(Message::assistant(format!(
            "[failed to persist config.toml: {e}]"
        )));
    }
    app.provider.current_instance = config.resolve_provider(&instance.id).unwrap_or(instance);
    app.provider.current_model = current_model_for_instance;
    app.provider.current_thinking =
        provider_setup::resolve_thinking_level_for_model(config, &app.provider.current_model);
    app.record_model_changed();
    app.record_thinking_level_changed();
    app.provider.instances = config.resolve_effective_providers();
    app.completion.available_models = None;
    provider_setup::maybe_warn_thinking_unsupported(app);
    app.push_notice(Message::assistant(format!(
        "[added provider {} ({})]",
        app.provider.current_instance.id,
        app.provider.current_instance.backend_preset.label(),
    )));
}

fn handle_update_provider(
    app: &mut App,
    config: &mut XiConfig,
    original_id: Option<String>,
    instance: ProviderInstance,
) {
    app.clear_pending_provider_setup();
    let instance_id = instance.id.clone();
    app.provider.provider_selected = true;
    let current_model_for_instance = provider_setup::resolve_model_for_instance(None, &instance);
    if let Some(original_id) = original_id.as_deref()
        && original_id != instance.id
    {
        config.remove_provider(original_id);
    }
    config.upsert_provider(instance.clone());
    config.provider = Some(instance_id);
    if let Err(e) = config.save() {
        log::debug!("failed to persist updated provider config: {e}");
        app.push_notice(Message::assistant(format!(
            "[failed to persist config.toml: {e}]"
        )));
    }
    app.provider.current_instance = config.resolve_provider(&instance.id).unwrap_or(instance);
    app.provider.current_model = current_model_for_instance;
    app.provider.current_thinking =
        provider_setup::resolve_thinking_level_for_model(config, &app.provider.current_model);
    app.record_model_changed();
    app.record_thinking_level_changed();
    app.provider.instances = config.resolve_effective_providers();
    app.completion.available_models = None;
    provider_setup::maybe_warn_thinking_unsupported(app);
    app.push_notice(Message::assistant(format!(
        "[edited provider {} ({})]",
        app.provider.current_instance.id,
        app.provider.current_instance.backend_preset.label(),
    )));
}

fn handle_remove_provider(app: &mut App, config: &mut XiConfig, id: String) {
    app.clear_pending_provider_setup();
    app.clear_pending_provider_removal();
    if config.remove_provider(&id) {
        if config.provider.as_deref() == Some(id.as_str()) {
            config.provider = config
                .resolve_effective_providers()
                .first()
                .map(|p| p.id.clone());
        }
        if let Err(e) = config.save() {
            log::debug!("failed to persist provider removal: {e}");
            app.push_notice(Message::assistant(format!(
                "[failed to persist config.toml: {e}]"
            )));
        }
        app.provider.current_instance = provider_setup::resolve_default_provider_instance(config);
        app.provider.current_model =
            provider_setup::resolve_model_for_instance(None, &app.provider.current_instance);
        app.provider.current_thinking =
            provider_setup::resolve_thinking_level_for_model(config, &app.provider.current_model);
        app.record_model_changed();
        app.record_thinking_level_changed();
        app.provider.instances = config.resolve_effective_providers();
        app.completion.available_models = None;
        provider_setup::maybe_warn_thinking_unsupported(app);
        app.push_notice(Message::assistant(format!("[removed provider {id}]")));
    }
}

fn handle_change_thinking(app: &mut App, config: &mut XiConfig, level: ThinkingLevel) {
    app.provider.current_thinking = level;
    app.provider.current_thinking = level;
    app.record_thinking_level_changed();
    provider_setup::persist_provider_model_selection_v2(config, app);
    app.provider.instances = config.resolve_effective_providers();
    provider_setup::maybe_warn_thinking_unsupported(app);
}

fn handle_configure_provider(
    app: &mut App,
    config: &mut XiConfig,
    instance: ProviderInstance,
    url: Option<String>,
    api_key: Option<String>,
) {
    app.clear_pending_provider_setup();
    let mut inst = config.resolve_provider(&instance.id).unwrap_or(instance);
    if let Some(url) = url.as_deref() {
        inst.base_url = Some(url.to_string());
    }
    if let Some(api_key) = api_key {
        inst.api_key = Some(api_key.clone());
    }
    config.upsert_provider(inst.clone());
    config.provider = Some(inst.id.clone());
    app.provider.provider_selected = true;
    if let Err(e) = config.save() {
        log::debug!("failed to persist provider config: {e}");
        app.push_notice(Message::assistant(format!(
            "[failed to persist config.toml: {e}]"
        )));
    }
    app.provider.current_instance = inst;
    app.provider.instances = config.resolve_effective_providers();
    app.provider.current_model =
        provider_setup::resolve_model_for_instance(None, &app.provider.current_instance);
    app.provider.current_thinking =
        provider_setup::resolve_thinking_level_for_model(config, &app.provider.current_model);
    app.record_model_changed();
    app.record_thinking_level_changed();
    app.completion.available_models = None;
    provider_setup::maybe_warn_thinking_unsupported(app);
    let endpoint_msg = url
        .map(|u| format!(" endpoint set to {u}"))
        .unwrap_or_default();
    app.push_notice(Message::assistant(format!(
        "[provider {}{endpoint_msg}]",
        app.provider.current_instance.id,
    )));
}

#[cfg(test)]
mod tests {
    use super::print_mode::provider_display_name;
    use super::provider_setup::{self, with_resolved_model};
    use crate::input::normalize_paste_text;
    use crate::{
        config::XiConfig,
        llm::ProviderError,
        provider_instance::{BackendPreset, ProviderInstance},
        provider_manager::format_provider_error_for_display,
        thinking::ThinkingLevel,
    };

    fn parse_features(args: &[&str]) -> crate::features::FeatureOverrides {
        use clap::{CommandFactory, FromArgMatches};
        let matches = super::Cli::command().try_get_matches_from(args).unwrap();
        super::Cli::from_arg_matches(&matches)
            .unwrap()
            .features
            .overrides(&matches)
    }

    #[test]
    fn feature_flags_respect_command_line_order() {
        use crate::features::Feature;
        for (args, enabled) in [
            (
                vec!["xi", "--enable=session-ipc", "--disable=session-ipc"],
                false,
            ),
            (
                vec!["xi", "--disable=session-ipc", "--enable=session-ipc"],
                true,
            ),
            (
                vec!["xi", "--enable-session-ipc", "--disable=session-ipc"],
                false,
            ),
            (
                vec!["xi", "--disable=session-ipc", "--enable-session-ipc"],
                true,
            ),
            (
                vec![
                    "xi",
                    "--enable-session-ipc",
                    "--disable=session-ipc",
                    "--enable-session-ipc",
                ],
                true,
            ),
        ] {
            assert_eq!(
                parse_features(&args)[&Feature::SessionIpc],
                enabled,
                "{args:?}"
            );
        }
        let overrides = parse_features(&[
            "xi",
            "--enable",
            "session-ipc",
            "--disable=auto-compaction",
            "--enable=hook-ipc",
            "--enable=auto-compaction",
            "--disable=desktop-notifications",
        ]);
        assert_eq!(overrides.len(), 4);
        assert!(overrides[&Feature::SessionIpc]);
        assert!(overrides[&Feature::HookIpc]);
        assert!(overrides[&Feature::AutoCompaction]);
        assert!(!overrides[&Feature::DesktopNotifications]);
        assert!(parse_features(&["xi"]).is_empty());
    }

    #[test]
    fn terminal_bell_cli_switches_are_independent_and_last_wins() {
        use crate::features::Feature;

        let overrides = parse_features(&[
            "xi",
            "--disable=desktop-notifications",
            "--enable=terminal-bell",
        ]);
        assert!(overrides[&Feature::TerminalBell]);
        assert!(!overrides[&Feature::DesktopNotifications]);
        assert!(
            !parse_features(&["xi", "--enable=terminal-bell", "--disable=terminal-bell",])
                [&Feature::TerminalBell]
        );
    }

    #[test]
    fn legacy_ipc_flag_works_but_is_hidden_from_help() {
        use crate::features::Feature;
        use clap::CommandFactory;
        assert!(parse_features(&["xi", "--enable-session-ipc"])[&Feature::SessionIpc]);
        let mut command = super::Cli::command();
        for help in [
            command.render_help().to_string(),
            command.render_long_help().to_string(),
        ] {
            assert!(help.contains("--enable <FEATURE>"));
            assert!(help.contains("--disable <FEATURE>"));
            assert!(!help.contains("--enable-session-ipc"));
        }
    }

    #[test]
    fn unknown_or_missing_features_are_rejected() {
        use clap::CommandFactory;
        for arg in ["--enable=typo", "--disable=typo", "--enable", "--disable"] {
            assert!(
                super::Cli::command()
                    .try_get_matches_from(["xi", arg])
                    .is_err()
            );
        }
    }

    #[test]
    fn normalize_paste_text_converts_crlf_and_cr_to_lf() {
        let pasted = "a\r\nb\rc\n";
        assert_eq!(normalize_paste_text(pasted), "a\nb\nc\n");
    }

    #[test]
    fn read_initial_prompt_takes_a_single_value() {
        assert_eq!(
            super::read_initial_prompt(Some("fix tests".into()), None).unwrap(),
            Some("fix tests".into())
        );
    }

    #[test]
    fn read_initial_prompt_rejects_both_sources() {
        let err = super::read_initial_prompt(
            Some("inline".into()),
            Some(std::path::PathBuf::from("prompt.txt")),
        )
        .unwrap_err();
        assert!(err.to_string().contains("cannot be used together"));
    }

    #[test]
    fn print_flag_composes_with_prompt_sources_and_takes_no_value() {
        use clap::{CommandFactory, FromArgMatches};

        let matches = super::Cli::command()
            .try_get_matches_from(["xi", "--print", "--prompt", "fix tests"])
            .expect("--print composes with --prompt");
        let cli = super::Cli::from_arg_matches(&matches).unwrap();
        assert!(cli.print);
        assert_eq!(cli.prompt.as_deref(), Some("fix tests"));

        let matches = super::Cli::command()
            .try_get_matches_from(["xi", "-p", "--prompt-file", "task.txt"])
            .expect("--print composes with --prompt-file");
        let cli = super::Cli::from_arg_matches(&matches).unwrap();
        assert!(cli.print);
        assert_eq!(
            cli.prompt_file.as_deref(),
            Some(std::path::Path::new("task.txt"))
        );

        // Words after the prompt are extra arguments, not part of the prompt.
        assert!(
            super::Cli::command()
                .try_get_matches_from(["xi", "--prompt", "fix", "tests"])
                .is_err()
        );
        // --print no longer accepts an inline prompt.
        assert!(
            super::Cli::command()
                .try_get_matches_from(["xi", "--print", "fix tests"])
                .is_err()
        );
        assert!(
            super::Cli::command()
                .try_get_matches_from(["xi", "--prompt", "a", "--prompt-file", "b"])
                .is_err()
        );
    }

    #[test]
    fn provider_candidates_cover_builtins_and_configured_instances() {
        let mut config = XiConfig::default();
        config.providers.push(ProviderInstance::new(
            "work-webui",
            BackendPreset::OpenWebUi,
        ));

        let candidates = super::provider_candidates(&config);
        let values: Vec<String> = candidates
            .iter()
            .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
            .collect();

        assert!(values.contains(&"work-webui".to_string()));
        assert!(values.contains(&"openai".to_string()));
        let webui = candidates
            .iter()
            .find(|candidate| candidate.get_value() == "work-webui")
            .expect("configured instance is offered");
        assert_eq!(
            webui
                .get_help()
                .map(|help| help.to_string().trim().to_string()),
            Some(BackendPreset::OpenWebUi.label().to_string())
        );
    }

    #[test]
    fn agent_candidates_offer_only_primary_agents_with_descriptions() {
        let agent = |name: &str, mode: crate::agents::AgentMode, description: &str| {
            crate::agents::AgentMeta {
                name: name.into(),
                description: description.into(),
                mode,
                include_tools: vec![],
                exclude_tools: vec![],
                include_skills: vec![],
                exclude_skills: vec![],
                system_prompt: String::new(),
                agents_md: None,
                path: std::path::PathBuf::from("/agents"),
                base_dir: std::path::PathBuf::from("/agents"),
            }
        };
        let agents = vec![
            agent("helper", crate::agents::AgentMode::Primary, "helps out"),
            agent("worker", crate::agents::AgentMode::Subagent, "hidden"),
            agent("plain", crate::agents::AgentMode::Primary, ""),
        ];

        let candidates = super::agent_candidates(&agents);
        let values: Vec<String> = candidates
            .iter()
            .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
            .collect();

        assert_eq!(values, ["helper", "plain"]);
        assert_eq!(
            candidates[0]
                .get_help()
                .map(|help| help.to_string().trim().to_string()),
            Some("helps out".to_string())
        );
        assert!(candidates[1].get_help().is_none());
    }

    #[test]
    fn model_candidates_deduplicate_and_name_their_providers() {
        let mut config = XiConfig::default();
        let mut custom = ProviderInstance::new("work", BackendPreset::OpenWebUi);
        custom.model = Some("shared-model".into());
        config.providers.push(custom);
        config.providers.push(ProviderInstance::new(
            "local",
            BackendPreset::OpenAiCompatible,
        ));

        let candidates = super::model_candidates(&config);
        let shared = candidates
            .iter()
            .find(|candidate| candidate.get_value() == "shared-model")
            .expect("configured model is offered");

        assert_eq!(
            shared
                .get_help()
                .map(|help| help.to_string().trim().to_string()),
            Some("work".to_string())
        );
    }

    #[test]
    fn strip_value_prefix_removes_only_an_option_assignment() {
        let prefix = |word: &str| -> String {
            super::strip_value_prefix(std::ffi::OsStr::new(word))
                .to_string_lossy()
                .into_owned()
        };

        assert_eq!(prefix("--provider="), "");
        assert_eq!(prefix("--provider"), "--provider");
        assert_eq!(prefix("--provider=we"), "we");
        assert_eq!(prefix("--provider=openai-compatible"), "openai-compatible");
        assert_eq!(prefix(""), "");
        // A word that is not an option assignment is passed through unchanged.
        assert_eq!(prefix("plain"), "plain");
    }

    #[test]
    fn filter_candidates_matches_prefix_and_sorts() {
        let values = |current: &str| -> Vec<String> {
            let candidates =
                ["zebra", "alpha", "alps"].map(clap_complete::engine::CompletionCandidate::new);
            super::filter_candidates(candidates, std::ffi::OsStr::new(current))
                .iter()
                .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
                .collect()
        };

        assert_eq!(values("al"), ["alpha", "alps"]);
        assert_eq!(values(""), ["alpha", "alps", "zebra"]);
    }

    #[test]
    fn completion_command_offers_long_flags_and_feature_values() {
        let mut command = super::completion_command();
        let complete = |command: &mut clap::Command, args: &[&str], index: usize| -> Vec<String> {
            clap_complete::engine::complete(
                command,
                args.iter().map(std::ffi::OsString::from).collect(),
                index,
                None,
            )
            .expect("completion succeeds")
            .into_iter()
            .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
            .collect()
        };

        let longs = complete(&mut command, &["xi", "--"], 1);
        assert!(longs.contains(&"--print".to_string()));
        assert!(longs.contains(&"--prompt-file".to_string()));
        assert!(!longs.contains(&"--enable-session-ipc".to_string()));

        let features = complete(&mut command, &["xi", "--enable", "s"], 2);
        assert_eq!(features, ["session-ipc"]);
    }

    #[test]
    fn resolve_provider_instance_accepts_exact_configured_provider_id() {
        let mut cfg = XiConfig::default();
        cfg.providers.push(ProviderInstance::new(
            "work-webui",
            BackendPreset::OpenWebUi,
        ));

        let instance = provider_setup::resolve_provider_instance(Some("work-webui"), &cfg)
            .expect("provider should resolve");

        assert_eq!(instance.id, "work-webui");
        assert_eq!(instance.backend_preset, BackendPreset::OpenWebUi);
    }

    #[test]
    fn resolve_provider_instance_accepts_hidden_test_provider() {
        let cfg = XiConfig::default();

        let instance = provider_setup::resolve_provider_instance(Some("test"), &cfg)
            .expect("test should resolve");

        assert_eq!(instance.id, "test");
        assert_eq!(instance.backend_preset, BackendPreset::Test);
    }

    #[test]
    fn resolve_provider_instance_rejects_unknown_cli_provider() {
        let mut cfg = XiConfig::default();
        cfg.providers
            .push(ProviderInstance::new("copilot", BackendPreset::Copilot));
        cfg.providers.push(ProviderInstance::new(
            "work-webui",
            BackendPreset::OpenWebUi,
        ));

        let err = provider_setup::resolve_provider_instance(Some("does-not-exist"), &cfg)
            .expect_err("unknown provider should be rejected");

        assert_eq!(
            err,
            "unknown provider 'does-not-exist'. Expected one of: codex, copilot, gemini, ollama-com, openai, openrouter, work-webui, test"
        );
    }

    #[test]
    fn resolve_default_provider_instance_prefers_configured_default() {
        let mut cfg = XiConfig {
            provider: Some("work-webui".to_string()),
            ..XiConfig::default()
        };
        cfg.providers
            .push(ProviderInstance::new("copilot", BackendPreset::Copilot));
        cfg.providers.push(ProviderInstance::new(
            "work-webui",
            BackendPreset::OpenWebUi,
        ));

        let instance = provider_setup::resolve_default_provider_instance(&cfg);

        assert_eq!(instance.id, "work-webui");
        assert_eq!(instance.backend_preset, BackendPreset::OpenWebUi);
    }

    #[test]
    fn resolve_default_provider_instance_falls_back_to_first_effective() {
        let cfg = XiConfig::default();

        let instance = provider_setup::resolve_default_provider_instance(&cfg);

        // First effective provider is the first built-in alphabetically: codex.
        assert_eq!(instance.id, "codex");
        assert_eq!(instance.backend_preset, BackendPreset::Codex);
    }

    #[test]
    fn resolve_model_uses_instance_model() {
        let mut inst = ProviderInstance::new("copilot", BackendPreset::Copilot);
        inst.model = Some("gpt-5.3-codex".to_string());
        let model = provider_setup::resolve_model_for_instance(None, &inst);
        assert_eq!(model, "gpt-5.3-codex");
    }

    #[test]
    fn resolve_model_falls_back_to_service_default() {
        let inst = ProviderInstance::new("copilot", BackendPreset::Copilot);
        let model = provider_setup::resolve_model_for_instance(None, &inst);
        assert_eq!(model, BackendPreset::Copilot.default_model());
    }

    #[test]
    fn with_resolved_model_applies_cli_override() {
        let mut inst = ProviderInstance::new("copilot", BackendPreset::Copilot);
        inst.model = Some("gpt-4o".to_string());

        let resolved = with_resolved_model(Some("gpt-5"), &inst);

        assert_eq!(resolved.model.as_deref(), Some("gpt-5"));
        assert_eq!(resolved.effective_model(), "gpt-5");
    }

    #[test]
    fn with_resolved_model_preserves_instance_model_without_override() {
        let mut inst = ProviderInstance::new("copilot", BackendPreset::Copilot);
        inst.model = Some("gpt-4o".to_string());

        let resolved = with_resolved_model(None, &inst);

        assert_eq!(resolved.model.as_deref(), Some("gpt-4o"));
        assert_eq!(resolved.effective_model(), "gpt-4o");
    }

    #[test]
    fn resolve_thinking_uses_model_specific_config() {
        let mut cfg = XiConfig {
            thinking: Some("minimal".to_string()),
            ..XiConfig::default()
        };
        cfg.thinking_by_model
            .insert("gpt-5".to_string(), "high".to_string());

        let level = provider_setup::resolve_thinking_level_for_model(&cfg, "gpt-5");
        assert_eq!(level, ThinkingLevel::High);
    }

    #[test]
    fn resolve_thinking_falls_back_to_global_config() {
        let cfg = XiConfig {
            thinking: Some("minimal".to_string()),
            ..XiConfig::default()
        };
        let level = provider_setup::resolve_thinking_level_for_model(&cfg, "gpt-4o");
        assert_eq!(level, ThinkingLevel::Minimal);
    }

    #[test]
    fn resolve_thinking_defaults_to_off() {
        let cfg = XiConfig::default();
        let level = provider_setup::resolve_thinking_level_for_model(&cfg, "gpt-4o");
        assert_eq!(level, ThinkingLevel::Off);
    }

    #[test]
    fn provider_display_name_uses_backend_label() {
        let instance = ProviderInstance::new("work-webui", BackendPreset::OpenWebUi);
        assert_eq!(provider_display_name(&instance), "Open WebUI");
    }

    #[test]
    fn print_mode_error_format_uses_backend_label() {
        let instance = ProviderInstance::new("work-webui", BackendPreset::OpenWebUi);
        let err = ProviderError::server_error("OpenAI", 524, "error code: 524");

        let rendered = format_provider_error_for_display(&provider_display_name(&instance), &err);

        assert_eq!(
            rendered,
            "Open WebUI timed out on the backend (524).\nProvider message: error code: 524"
        );
    }
}
