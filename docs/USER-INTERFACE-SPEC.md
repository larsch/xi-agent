# User Interface Specification

## Command line interface

- Start in interactive mode by default.
- Support non-interactive mode with `-p/--print` flag, which prints the result of each command to stdout instead of rendering a UI.
- In interactive mode, `--provider <name>` must exactly match one of the configured provider instance names shown by `/provider`, or `test`; unknown values are an error.
- `--agent <name>` selects a discovered agent profile for the current invocation, overriding the agent configured in `config.toml`. The selected profile applies in interactive mode, `--print`, and `--print-system-prompt`; an unknown explicit name is an error. The CLI override is not persisted automatically.
- Interactive agent changes are saved with the active session and restored when that session is resumed. They never update `config.agent`; that setting remains the initial preference for sessions without a saved agent choice. The agent picker highlights the active session's agent.
- Provider, model, and thinking-level changes are saved with the active session and restored when it is resumed. Starting a new session keeps the current selection; a fresh xi instance starts with the system/configured selection.
- In non-interactive mode, `--print` requires `--provider <name>`.
- In non-interactive mode, `--provider <name>` must exactly match one of the configured provider instance names shown by `/provider`, or `test`; unknown values are an error.
- User-facing provider errors in both interactive and non-interactive modes should be rendered in natural English first, followed by the original provider message as supporting detail.
- Error text should identify the active backend/provider label (for example `Open WebUI`) rather than leaking the transport/API name used underneath.

# Interactive UI

- The primary chat interface is a vertical stack with fixed region order:
  1. output viewport
  2. control band
  3. input area
- The control band rows have a strict top-to-bottom order:
  1. activity row (throbber / spinner)
  2. pending steering rows
  3. provider-status row (provider/system status text)
  4. interactive rows
- Interactive rows are mutually exclusive by mode:
  - menu rows (completions / selection) in normal interaction mode
  - login panel rows during `/login <provider>`
- Any control-band row may be hidden when inactive, but relative ordering is invariant.
- Render a scrollable, paginated view of the session history, with the most recent command at the bottom.
- Tool invocations are rendered as "<icon> <args>", where <icon> is a visual representation of the tool (e.g. a terminal icon for `bash`, a pencil for `edit`, etc.).
  - Shell tool calls (`bash` / `cmd` / `powershell`) show the command with embedded newlines preserved, up to 5 lines. When truncated, the display shows `…` on its own line.
  - `👀` read_file
  - `✏️` write_file
  - `📝` edit_file
  - `🔍` find_files
  - `💻` shell tools (`bash` / `cmd` / `powershell`)
  - `❓` ask_user
- System message/status icons:
  - `ℹ️` system/info (neutral system message)
  - `⚙️` system/state (configuration/environment change)
  - `⚠️` system/warning (non-fatal issue)
  - `❌` system/error (failure)
  - `✅` system/success (completed successfully)
- Assistant output uses phase-aware icons:
  - `🧠` for model thinking tokens (rendered in dimmed style)
  - `💭` for provisional assistant output (tool intent/tool-calling turn)
  - `💬` for final assistant output
- Streaming/status-row behavior:
  - On turn start, the activity row is shown immediately to indicate the system is waiting for stream/tool activity.
  - While visible assistant/tool output is actively arriving, the activity row is hidden.
  - If a turn is still active but output is temporarily idle, the activity row may reappear after a short delay.
  - The output viewport remains bottom-aligned at all times. The UI must not render trailing empty rows after the current output.
  - Control-band row toggles (activity row, pending steering rows, provider-status row, interactive rows) should avoid abrupt one-line jumps at stream boundaries; transitions should preserve stable output positioning.
  - The activity row keeps a row of its own and trades it against anchor padding, so it never shifts the transcript by itself. The full rules for padding, throbber visibility, and their interaction are in [`STREAMING-STABILITY-SPEC.md`](STREAMING-STABILITY-SPEC.md).
- Assistant block rendering must be stable across streaming and committed states:
  - Leading and trailing empty lines/whitespace are not rendered.
  - If later chunks introduce non-whitespace text that makes previously hidden whitespace interior, that whitespace is rendered as part of the block.
  - The same trimming/presentation rules apply during streaming and after commit.
- User input is a text input field at the bottom of the screen, where users can type commands and submit them by pressing Enter.
- `/context` or `F2` opens a system-prompt reader as an alternative view mode, temporarily replacing the transcript area. The reader displays the current generated system prompt (including its embedded tool/guideline, AGENTS.md, and available-skills sections), wrapped to terminal width. Up/Down and Page Up/Page Down scroll; Home/End jump to the start/end; Esc or F2 closes and restores the transcript scroll position and input draft. If the prompt has not loaded, show an explicit unavailable message. This reader does not add session events or alter the conversation.
- `Ctrl+I` toggles a one-line info bar (provider, model, thinking level, and context window). When provider-reported token usage is available and the model context window is known, the context section shows utilization as `used / max (percent)`; otherwise it falls back to showing only max context (or `unknown`).
- When automatic or manual compaction runs, the UI shows a visible `compacting…` status and then a single `Session compacted to X tokens` line in the session log. Click it to show or hide the compaction summary beneath that line.
- Slash commands include `/compact [instructions]`, which triggers immediate context compaction and passes optional user guidance into the compaction summary prompt.
- While the agent loop is running, Enter enqueues the typed text as a **steering message**. Queued steering messages are shown at the bottom of the chat log with a `📣` icon. When the agent loop consumes a steering message at the next turn boundary, it is removed from the pinned area and inserted into the conversation as a regular user message after the completed assistant turn and before the next assistant turn begins. Queued steering does not cancel already-emitted tool calls in the current turn.

## Login panel

When `/login <provider>` is active (currently `copilot`, `codex`, or `gemini`) the input area is replaced by a login panel
injected at the bottom of the screen (the same vertical layout slot as the
selection menu).

Layout:

```
┌─ header row ──────────────────────────────────── Esc cancel ─┐
│  <status/progress line>                                       │
│                                                               │
│  URL: [open in browser →]   ← OSC 8 hyperlink                │
│  Code: XXXX-YYYY            ← device flow only               │
└───────────────────────────────────────────────────────────────┘
```

- The browser is opened automatically via `xdg-open` / `open` / `start`.
- The `open in browser →` label is an OSC 8 terminal hyperlink; clicking it
  opens the URL in terminals that support hyperlinks (Kitty, WezTerm, iTerm2,
  GNOME Terminal ≥ 3.26, foot, …). In other terminals it renders as underlined
  text.
- `Esc` cancels the flow; success or failure is appended to the chat log.
- The panel height adjusts automatically to the number of content rows.

