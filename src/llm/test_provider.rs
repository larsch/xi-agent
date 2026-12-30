//! A hidden test provider for exercising the xi-agent UI without a real API
//! connection.  Activated via `--provider=test` or `/provider test`.
//! Never appears in the provider selection menu.  Never persists to config.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use async_stream::stream;
use tokio::time::{Duration, sleep};

use super::{
    AssistantPhase, LlmEvent, LlmRequestContext, LlmStream, Message, ModelListFuture, Role,
    ToolDefinition,
};
use crate::llm::ProviderError;

pub struct TestProvider {
    /// Tracks the current step for scripted multi-turn sequences.
    /// 0 = idle (no sequence in progress).
    sequence_step: Arc<AtomicU8>,
    /// Whether a streaming ask_user command is awaiting its response.
    streaming_ask_response: Arc<AtomicBool>,
    /// PID captured from step 1 of bash-background-job, used in steps 2–4.
    sequence_pid: Arc<std::sync::atomic::AtomicU32>,
    /// Tracks the current step for the write-edit sequence.
    /// 0 = idle, 1 = waiting for write result, 2 = done.
    write_edit_step: Arc<AtomicU8>,
    /// Temp file path used by the write-edit sequence.
    write_edit_path: Arc<std::sync::Mutex<String>>,
    /// Tracks the current step for the long-lines sequence.
    /// 0 = idle, 1 = waiting for write result, 2 = waiting for grep result, 3 = done.
    long_lines_step: Arc<AtomicU8>,
    /// Temp file path used by the long-lines sequence.
    long_lines_path: Arc<std::sync::Mutex<String>>,
    /// When true, the write-edit sequence will delay 4s after the edit
    /// result before emitting the summary — enough to trigger the throbber.
    write_edit_throbber: Arc<std::sync::atomic::AtomicBool>,
    /// Tracks the edit-padding repro: 0 = idle, 1 = waiting for write result,
    /// 2 = waiting for read result, 3 = waiting for edit result,
    /// 4 = waiting for sleep result.
    edit_padding_step: Arc<AtomicU8>,
    /// Unique temp file path used by the edit-padding repro.
    edit_padding_path: Arc<std::sync::Mutex<String>>,
    /// Tracks the padding tour: 0 = idle, otherwise the step being streamed.
    padding_tour_step: Arc<AtomicU8>,
    /// Unique temp file path used by the padding tour.
    padding_tour_path: Arc<std::sync::Mutex<String>>,
}

impl TestProvider {
    pub fn new() -> Self {
        Self {
            sequence_step: Arc::new(AtomicU8::new(0)),
            streaming_ask_response: Arc::new(AtomicBool::new(false)),
            sequence_pid: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            write_edit_step: Arc::new(AtomicU8::new(0)),
            write_edit_path: Arc::new(std::sync::Mutex::new(String::new())),
            long_lines_step: Arc::new(AtomicU8::new(0)),
            long_lines_path: Arc::new(std::sync::Mutex::new(String::new())),
            write_edit_throbber: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            edit_padding_step: Arc::new(AtomicU8::new(0)),
            edit_padding_path: Arc::new(std::sync::Mutex::new(String::new())),
            padding_tour_step: Arc::new(AtomicU8::new(0)),
            padding_tour_path: Arc::new(std::sync::Mutex::new(String::new())),
        }
    }
}

// ── Pre-defined questions ─────────────────────────────────────────────────────

const ASK_QUESTION: &str = "Which option do you prefer?";
const ASK_CONTEXT_QUESTION: &str = "How should I proceed after reviewing the gathered evidence?";
const ASK_CONTEXT: &str = "Summary: reproduced the issue locally, narrowed it to the ask_user display path, and verified no unrelated warnings are present.";
const ASK_TYPE_QUESTION: &str = "Please type your answer:";
const ASK_NOTYPE_QUESTION: &str = "Select one of the following:";

// ── Long-option fixture ───────────────────────────────────────────────────────

/// Options whose text exceeds typical terminal widths, used to reproduce
/// larsch/xi-agent-planning#13 (options clipped to one line in the selection
/// menu). The first two entries are deliberately longer than eighty columns.
pub(crate) const LONG_OPTIONS: &[&str] = &[
    "A very long option title that definitely exceeds the width of an eighty-column terminal and must wrap onto continuation rows instead of being clipped at the right edge",
    "Another extremely verbose option label with a long description appended via the em-dash separator that also needs to wrap fully so nothing is hidden from the user",
    "Short",
];

// ── Markdown fixture ──────────────────────────────────────────────────────────

const MARKDOWN_FIXTURE: &str = r#"# Markdown Showcase

This document exercises **every** major markdown feature rendered by xi-agent. It is intentionally long and verbose so that scrolling, wrapping, and layout can all be verified in a single pass.

## Text styles

Normal text, **bold text**, *italic text*, ***bold and italic***, and `inline code`. You can also combine styles: **bold with `inline code` inside** or *italic with **nested bold** inside*.

Here is a second paragraph in the same section. Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris nisi ut aliquip ex ea commodo consequat.

## Headings

### Level 3 heading

Some text under a level-3 heading. This paragraph is here to verify that the heading renders at the correct weight and that subsequent body text is clearly distinguished from it.

#### Level 4 heading

Some text under a level-4 heading. Headings at this depth are less common but should still render distinctly from body text.

## Lists

Unordered:

- Alpha — the first item, with a moderately long description to check line wrapping inside a list bullet
- Beta — the second item
  - Nested item one
  - Nested item two, also with a longer description to ensure indented wrapping works correctly
  - Nested item three
- Gamma — the third item
- Delta — the fourth item, added to give the list more visual weight

Ordered:

1. First step — initialize the project and install dependencies
2. Second step — configure the environment and set the required variables
3. Third step — run the test suite and verify all assertions pass
4. Fourth step — build the release artifact and publish

## Code block

```rust
fn main() {
    // This is a moderately long code block to verify that horizontal
    // scrolling or wrapping behaves correctly inside a fenced block.
    let message = "Hello from the test provider!";
    let repeated: String = std::iter::repeat(message).take(3).collect::<Vec<_>>().join(", ");
    println!("{repeated}");
}
```

```json
{
  "provider": "test",
  "model": "test",
  "commands": ["help", "markdown", "echo", "slow", "thinking", "status", "error", "system", "ask", "bash", "exec"],
  "persistent": false
}
```

## Lists with preformatted blocks

The list below combines bullet items with fenced code blocks. This exercises the indentation and spacing required when preformatted content appears inside a list item.

- Rust example:
  ```rust
  let greeting = "hello from a list item";
  println!("{greeting}");
  ```
- JSON example:
  ```json
  {
    "nested": true,
    "inside": "a bullet item"
  }
  ```
- Shell example:
  ```bash
  printf 'preformatted output\\n'
  ```

## Blockquote

> The test provider exists so you can exercise the xi-agent UI without burning real tokens or requiring authentication. It simulates every kind of LLM event — text tokens, thinking tokens, tool calls, status updates, and errors — through a simple command interface.
>
> Nested quote:
>
> > This is a nested blockquote. It should be indented further than the outer quote and still wrap correctly at the terminal width.

## Commands table

| Command                 | Arguments       | Description                                                                 |
|-------------------------|-----------------|-----------------------------------------------------------------------------|
| `help`                  | —               | Show a list of all available test provider commands                         |
| `markdown`              | —               | Stream this rich markdown document in full                                  |
| `echo <text>`           | text            | Stream the provided text back to the UI token by token without any delay    |
| `slow <text>`           | text            | Stream the provided text word by word with a 150 ms artificial delay        |
| `thinking <text>`       | text            | Emit a simulated chain-of-thought block followed by the provided answer     |
| `status <msg>`          | message         | Emit a transient StatusUpdate event and then confirm with a short response  |
| `error`                 | —               | Emit a provider error to test the error-display path in the UI              |
| `system`                | —               | Retrieve and display the full system prompt inside a fenced code block      |
| `ask [question]`        | question        | Invoke ask_user with three named options and freeform input enabled         |
| `ask-context [q]`       | question        | Invoke ask_user with context text, options, and freeform input enabled      |
| `ask-type [q]`          | question        | Invoke ask_user with freeform input only and no predefined option list      |
| `ask-notype [q]`        | question        | Invoke ask_user with three options and freeform input disabled              |
| `ask-long [q]`        | question        | Invoke ask_user with over-long options (repro for issue #13 clipping)       |
| `bash <cmd>`            | shell command   | Execute a real bash command and echo the result as a fenced code block      |
| `powershell <cmd>`      | shell command   | Execute a real powershell command and echo the result as a fenced code block |
| `cmd <cmd>`             | shell command   | Execute a real cmd command and echo the result as a fenced code block       |
| `exec <prog> [args…]`   | prog + args     | Execute a program via argv (shellword-split); no shell interpretation        |
| `bash-background-job`   | —               | 4-step scripted loop: start sleep 60, check running, kill, confirm gone     |
| `learn [name]`          | name            | Issue a learn tool call (defaults to xi-config-skills if no name given) |
| `write`                 | —               | Issue a write_file tool call that writes a file to the system temp directory |
| `write-edit`            | —               | Stream write_file then edit_file in streaming mode (~4-8 chars/chunk, 20 chunks/sec); uses 6 lines of context |

## Wide data table

This table has many columns and long cell values to stress-test column sizing and text wrapping behaviour.

| ID  | Component         | Status      | Owner              | Last Updated | Notes                                                                 |
|-----|-------------------|-------------|--------------------|--------------|-----------------------------------------------------------------------|
| 001 | LLM provider      | ✅ Complete  | @larsch            | 2026-04-06   | Supports streaming, tool calls, thinking tokens, and status updates   |
| 002 | Test provider     | ✅ Complete  | @larsch            | 2026-04-06   | Hidden from menu; never persists; activated via --provider=test       |
| 003 | Markdown renderer | 🔄 Ongoing  | @larsch            | 2026-04-05   | Tables, blockquotes, and nested lists under active refinement         |
| 004 | ask_user tool     | ✅ Complete  | @larsch            | 2026-03-20   | Supports options, freeform, and cancellation via Escape               |
| 005 | Session export    | ✅ Complete  | @larsch            | 2026-03-15   | Exports full conversation history to an HTML file with syntax highlighting |
| 006 | Thinking tokens   | ✅ Complete  | @larsch            | 2026-04-01   | Gemini, Codex, and Copilot Responses route all supported              |
| 007 | Token compaction  | 🔄 Ongoing  | @larsch            | 2026-04-04   | Reserve-based strategy; square-root budget curve                      |
| 008 | Windows support   | ⚠️ Partial  | @larsch            | 2026-03-28   | Bracketed paste heuristic in place; some edge cases remain on conhost |

## Done

End of markdown fixture. Scroll back up to verify that all sections rendered correctly.
"#;

// ── Emoji fixture ─────────────────────────────────────────────────────────────

/// A fixture that lists every emoji used in xi-agent's tool labels so that
/// rendering alignment can be verified visually in the terminal.
///
/// Each line shows: the emoji (as xi-agent would render it in a tool label),
/// a pipe, then a descriptive name.  The pipe should be vertically aligned
/// if all emojis advance the cursor by exactly 2 columns.
const EMOJI_FIXTURE: &str = "\
Emoji alignment test — the `|` column shows actual terminal cursor advance.\n\
Alignment may vary by terminal, font, and render state.\n\
\n\
```\n\
👀 | read_file  (U+1F440, wide)\n\
✏️ | write_file (U+270F+VS16)\n\
📝 | edit_file  (U+1F4DD, wide)\n\
💻 | bash       (U+1F4BB, wide)\n\
🔍 | find_files (U+1F50D, wide)\n\
❓ | ask_user   (U+2753, wide)\n\
🔧 | exec/other (U+1F527, wide)\n\
📣 | steering   (U+1F4E3, wide)\n\
⚠️ | warning    (U+26A0+VS16)\n\
✅ | checkmark  (U+2705, wide)\n\
❌ | red cross  (U+274C, wide)\n\
```\n\
";

// ── Help text ─────────────────────────────────────────────────────────────────

const HELP_TEXT: &str = r#"# Test Provider Commands

## General

| Command | Description |
|---------|-------------|
| `help` | Show this help |
| `markdown` | Stream a rich markdown document |
| `emoji` | Show emoji alignment test for all tool label glyphs |
| `echo <text>` | Stream text back token by token |
| `slow <text>` | Stream text with artificial delays |
| `stream-lines <seconds>` | Stream 10 numbered lines with the given delay between each |
| `stream-thinking <interval>` | Stream thinking tokens for 5 seconds with variable-length chunks and occasional line breaks/blank lines; `interval` overrides the base tick (default 0.02 s) |
| `thinking <text>` | Emit thinking tokens then a text answer |
| `status <msg>` | Emit a `StatusUpdate` event then confirm |
| `error` | Emit a provider error |
| `system` | Show the full system prompt |

## User interaction

| Command | Description |
|---------|-------------|
| `ask [question]` | `ask_user` with options + freeform |
| `ask-context [question]` | `ask_user` with context + options + freeform |
| `ask-type [question]` | `ask_user` freeform only (no options) |
| `ask-notype [question]` | `ask_user` options only (no freeform) |
| `ask-long [question]` | `ask_user` with over-long options (repro for issue #13 clipping) |
| `stream-ask [question]` | Streaming `ask_user` with options + freeform |
| `stream-ask-context [question]` | Streaming `ask_user` with context + options + freeform |
| `stream-ask-type [question]` | Streaming `ask_user` freeform only (no options) |
| `stream-ask-notype [question]` | Streaming `ask_user` options only (no freeform) |

## Shell commands

| Command | Description |
|---------|-------------|
| `bash <command>` | Execute a real bash command |
| `powershell <command>` | Execute a real PowerShell command |
| `cmd <command>` | Execute a real cmd command |
| `exec <prog> [args…]` | Execute a program via argv (shellword-split, no shell) |
| `bash-background-job` | 4-step scripted loop: start `sleep 60` in background, check it is running, kill it, confirm it is gone |
| `stream-bash` | Streaming `bash` tool call (~4–8 chars/chunk at 20/sec); runs a 10 s script with live output |
| `parallel-stream` | Three parallel `bash` tool calls in one batch; each prints a line per second and finishes in reverse order (10 s, 8 s, 6 s) |
| `stream-python` | Streaming `python` tool call (~4–8 chars/chunk at 20/sec); runs a 10 s script with live output |
| `python-program` | Streaming `python` tool call with a ~21-line stats program (streamed in chunks at 20/sec) |

## File tool calls

| Command | Description |
|---------|-------------|
| `python` | Issue a `python` tool call (quick single-output script) |

| Command | Description |
|---------|-------------|
| `write` | Issue a `write_file` tool call to the system temp directory |
| `write-edit` | Stream `write_file` then `edit_file` (~4–8 chars/chunk at 20 chunks/sec); edit uses 6 lines of context each side |
| `write-edit-throbber` | Same as `write-edit` but waits 4 s after edit result before summary — exercises throbber-after-shrink rendering |
| `edit-padding-repro` | Write/read an 8-line fixture, replace it with the same 8 lines plus a blank line, then run Python sleep 10 s |
| `long-lines` | 3-step sequence: write 10 very long lines (~200 chars each), grep all, read back (exercises wrapped-line limit in shell and read_file output) |
| `padding-tour` | 9-step tour of the streaming padding rules: growth, commit shrink/grow, padded growth, async multi-tool batch, idle activity row (see `docs/STREAMING-STABILITY-SPEC.md`) |
| `read` | Issue a `read_file` tool call on a short fixture (≤8 lines) |
| `read-long` | Issue a `read_file` tool call on a 20-line fixture (exercises head-truncation and range suffix) |
| `learn [name]` | Issue a `learn` tool call (defaults to `xi-config-skills` if no name given) |
| `find` | Issue a `find_files` tool call on the temp directory |
| `edit` | Issue an `edit_file` tool call with short old/new text (use after `write`; exercises compact diff body) |
| `edit-long` | Issue an `edit_file` tool call with 6 lines per side (exercises per-side truncation markers) |
"#;

// ── Thinking stream fixture ───────────────────────────────────────────────────

/// Prose used by `stream-thinking`. It is cut into randomly sized chunks and
/// restarted from the beginning when exhausted, so the stream never runs dry
/// during the 5 second run.
const THINKING_STREAM_FIXTURE: &str = "\
Let me work through this step by step. The request is to exercise the thinking \
renderer under a fast, uneven token cadence, so the interesting part is not \
the content but the shape of the stream itself. First, consider what the UI \
does with each incoming chunk: it appends the text, re-wraps the affected \
lines, and schedules a repaint. That means both very small chunks and \
occasional larger bursts are worth exercising, because they stress different \
paths. Second, the cadence should be far higher than a real provider so any \
per-chunk overhead becomes visible during a short session; a twenty millisecond \
default tick yields roughly five hundred chunks in five seconds. Third, chunk \
boundaries should not follow word boundaries, because real tokenizers split \
mid-word all the time and the renderer must not assume otherwise. So the \
generator picks a random length, snaps it forward to a character boundary, \
and emits that slice, which occasionally lands in the middle of a word or \
even inside a multi-byte character. That covers the awkward cases without \
special-casing them. Finally, summarize: fast tick, variable chunk length, \
smooth wrapping, no assumptions about token boundaries. ";

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Minimal xorshift PRNG so the test provider can vary chunk sizes and timing
/// without pulling in a random-number dependency.
struct TestRng(u64);

impl TestRng {
    fn new() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// Uniform value in the inclusive range `lo..=hi` (`lo < hi`).
    fn range(&mut self, lo: usize, hi: usize) -> usize {
        debug_assert!(lo < hi);
        lo + (self.next_u64() % ((hi - lo + 1) as u64)) as usize
    }
}

/// Stream a static string as word-sized tokens with an optional per-word delay.
fn stream_text(text: &'static str, delay: Option<Duration>) -> LlmStream {
    Box::pin(stream! {
        for word in text.split_inclusive(' ') {
            if let Some(d) = delay {
                sleep(d).await;
            }
            yield LlmEvent::Token {
                text: word.to_string(),
                phase: AssistantPhase::Final,
            };
        }
        yield LlmEvent::Done;
    })
}

/// Stream an owned string as word-sized tokens.
fn stream_owned(text: String) -> LlmStream {
    Box::pin(stream! {
        for word in text.split_inclusive(' ').map(ToOwned::to_owned).collect::<Vec<_>>() {
            yield LlmEvent::Token {
                text: word,
                phase: AssistantPhase::Final,
            };
        }
        yield LlmEvent::Done;
    })
}

/// Stream an owned response after an initial delay.
fn stream_owned_after_delay(text: String, delay: Duration) -> LlmStream {
    Box::pin(stream! {
        sleep(delay).await;
        for word in text.split_inclusive(' ').map(ToOwned::to_owned).collect::<Vec<_>>() {
            yield LlmEvent::Token {
                text: word,
                phase: AssistantPhase::Final,
            };
        }
        yield LlmEvent::Done;
    })
}

/// Build a tool call stream for `ask_user`.
fn ask_user_stream(
    question: String,
    context: Option<&'static str>,
    options: &'static [&'static str],
    allow_freeform: bool,
) -> LlmStream {
    let options_json: serde_json::Value = options
        .iter()
        .map(|s| serde_json::Value::String(s.to_string()))
        .collect::<Vec<_>>()
        .into();

    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "ask_user".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "ask_user".to_string(),
            args: serde_json::json!({
                "question": question,
                "context": context,
                "options": options_json,
                "allowFreeform": allow_freeform,
            }),
        };
        yield LlmEvent::Done;
    })
}

/// Build a tool call stream for `write_file` targeting the system temp directory.
fn write_file_stream() -> LlmStream {
    let path = std::env::temp_dir()
        .join("xi-test-write.txt")
        .to_string_lossy()
        .into_owned();
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "write_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "write_file".to_string(),
            args: serde_json::json!({
                "path": path,
                "content": "Hello from the xi-agent test provider!\n",
            }),
        };
        yield LlmEvent::Done;
    })
}

/// Temp file path used by write/read/edit test commands.
fn test_temp_path() -> String {
    std::env::temp_dir()
        .join("xi-test-write.txt")
        .to_string_lossy()
        .into_owned()
}

/// Fixture with 10 very long lines for the `long-lines` command.
/// Each line is ~400+ characters (wraps to 6+ visual lines at 80 cols).
const LONG_LINES_FIXTURE: &str = "\
line 01: The quick brown fox jumps over the lazy dog repeatedly without stopping for a break while the sun sets slowly over the horizon and the birds return to their nests for the evening chorus while the crickets begin their nightly symphony beneath the ancient oak tree that has stood watch over the meadow for more than three hundred years\n\
line 02: Pack my box with five dozen liquor jugs and then carefully arrange them in alphabetical order by brand name while simultaneously balancing a tray of champagne flutes on my head and reciting the complete works of Shakespeare from memory without missing a single syllable or forgetting where I left my car keys in the parking lot behind the theatre\n\
line 03: How vexingly quick daft zebras jump over fences made of bamboo and discarded typewriters that were once used by famous authors who wrote about the human condition in novels so long and complex that scholars still debate their true meaning decades after publication\n\
line 04: The five boxing wizards jump quickly through hoops of fire while reciting Shakespearean sonnets backwards in a language that has not been spoken for centuries except by the ancient order of librarians who guard the secrets of the universe in an underground archive protected by puzzles and riddles\n\
line 05: Sphinx of black quartz judge my vow and render a verdict based on the ancient laws of the desert kingdom where camels roam freely among the pyramids and oases while merchants trade spices and silk under the watchful eye of the pharaoh who demands tribute from every traveler\n\
line 06: Waltz nymph for quick jigs vex bud and then tango with the penguins who have been training for this dance competition since the last ice age ended and the glaciers retreated to reveal the hidden ballroom carved from crystal deep within the frozen mountains\n\
line 07: Blowzy red-haired vixens blow kisses to the crowd while juggling chainsaws and reciting the digits of pi to a thousand decimal places without error even as the marching band parades through the center ring playing a medley of sea shanties arranged for brass instruments\n\
line 08: Jumpy halfback vows to fix the broken scoreboard using only a roll of duct tape and a paperclip while the stadium erupts in chaos around the final play of the championship game with millions watching from home and the commentators losing their minds\n\
line 09: Plucky quarterback who zaps defenders with lightning bolts conjured from ancient runes found in a cave beneath the fifty-yard line during halftime when the marching band was performing and nobody noticed the strange glowing symbols on the turf\n\
line 10: quickly foxing the dizzy dog around the mulberry bush while the monkey chases the weasel through a labyrinth of mirrors and existential questions that would make even the most confident philosopher stop and reconsider everything they thought they knew about reality\n\
";

/// Short fixture content (≤8 lines) for `read` command.
const READ_SHORT_FIXTURE: &str = "\
line 1: Hello from the xi-agent test provider\n\
line 2: This file exercises read_file rendering\n\
line 3: It is short enough to display without truncation\n\
line 4: End of short fixture\n\
";

/// Fixture for the padding tour: twelve numbered lines, enough for the
/// head-truncated preview to be much taller than the `write_file` result.
const TOUR_FIXTURE: &str = "\
tour line 01\n\
tour line 02\n\
tour line 03\n\
tour line 04\n\
tour line 05\n\
tour line 06\n\
tour line 07\n\
tour line 08\n\
tour line 09\n\
tour line 10\n\
tour line 11\n\
tour line 12\n\
";

/// Long fixture content (>8 lines) for `read-long` command.
const READ_LONG_FIXTURE: &str = "\
line 01: The quick brown fox\n\
line 02: jumps over the lazy dog\n\
line 03: Pack my box with five\n\
line 04: dozen liquor jugs\n\
line 05: How vexingly quick\n\
line 06: daft zebras jump\n\
line 07: The five boxing wizards\n\
line 08: jump quickly\n\
line 09: Sphinx of black quartz\n\
line 10: judge my vow\n\
line 11: Waltz nymph for quick\n\
line 12: jigs vex bud\n\
line 13: Blowzy red-haired\n\
line 14: vixens blow\n\
line 15: Jumpy halfback\n\
line 16: vows to fix\n\
line 17: plucky quarterback\n\
line 18: who zaps\n\
line 19: quickly foxing\n\
line 20: the dizzy dog\n\
";

/// `read_file` tool call for a file that already exists.
fn read_file_stream_at(path: String) -> LlmStream {
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "read_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "read_file".to_string(),
            args: serde_json::json!({ "path": path }),
        };
        yield LlmEvent::Done;
    })
}

/// Stream thinking tokens for `duration_ms`, then a tool call.
///
/// The text is emitted in short chunks with deliberate line terminators: a
/// chunk that ends a line removes the provisional trailing row (the renderer
/// trims empty edges), so the block gets **shorter** between frames. The next
/// chunk adds a row again. That trailing-edge trim is the only shrink source a
/// provider can drive, and it is what the padding rules have to absorb.
fn tour_thinking_step(
    duration_ms: u64,
    tool_name: &'static str,
    args: serde_json::Value,
) -> LlmStream {
    Box::pin(stream! {
        let text = THINKING_STREAM_FIXTURE;
        let mut pos = 0usize;
        let mut tick = 0u32;
        let start = tokio::time::Instant::now();
        while start.elapsed() < Duration::from_millis(duration_ms) {
            if pos >= text.len() {
                pos = 0;
            }
            let end = (pos + 6..=text.len())
                .find(|&i| text.is_char_boundary(i))
                .unwrap_or(text.len());
            yield LlmEvent::ThinkingToken(text[pos..end].to_string());
            pos = end;
            tick += 1;
            // Finish the line now and then: this shrinks the block by a row.
            // Every so often take two rows at once.
            if tick.is_multiple_of(13) {
                yield LlmEvent::ThinkingToken("\n\n".to_string());
            } else if tick.is_multiple_of(4) {
                yield LlmEvent::ThinkingToken("\n".to_string());
            }
            sleep(Duration::from_millis(12)).await;
        }
        // Finish the line so the block shrinks once more, deterministically,
        // right before the tool call: the tour can rely on one padding row here.
        yield LlmEvent::ThinkingToken("\n".to_string());
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: tool_name.to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: tool_name.to_string(),
            args,
        };
        yield LlmEvent::Done;
    })
}

/// Asynchronous multi-tool batch for the padding tour: a shell body that grows
/// line by line, a `read_file` whose result is much taller than its arguments,
/// and a `write_file` whose preview streams while the other two run.
fn tour_batch_stream(bash_command: &str, path: String) -> LlmStream {
    let command = bash_command.to_string();
    let read_path = path.clone();
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "tour-bash".to_string(),
            name: "bash".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "tour-bash".to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({ "command": command }),
        };
        yield LlmEvent::ToolCallStart {
            id: "tour-read".to_string(),
            name: "read_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "tour-read".to_string(),
            name: "read_file".to_string(),
            args: serde_json::json!({ "path": read_path }),
        };
        yield LlmEvent::ToolCallStart {
            id: "tour-write".to_string(),
            name: "write_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "tour-write".to_string(),
            name: "write_file".to_string(),
            args: serde_json::json!({ "path": path, "content": TOUR_FIXTURE }),
        };
        yield LlmEvent::Done;
    })
}

/// Write content to the test temp file and return a read_file tool call stream.
fn read_file_stream(content: &'static str) -> LlmStream {
    let path = test_temp_path();
    Box::pin(stream! {
        // Write the fixture to the temp file first.
        if let Err(e) = std::fs::write(&path, content) {
            yield LlmEvent::Token {
                text: format!("Failed to write fixture: {e}\n"),
                phase: AssistantPhase::Final,
            };
            yield LlmEvent::Done;
            return;
        }
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "read_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "read_file".to_string(),
            args: serde_json::json!({ "path": path }),
        };
        yield LlmEvent::Done;
    })
}

/// Build a tool call stream for `learn`.
fn learn_stream(name: String) -> LlmStream {
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "learn".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "learn".to_string(),
            args: serde_json::json!({ "name": name }),
        };
        yield LlmEvent::Done;
    })
}

/// find_files tool call stream targeting the system temp directory.
fn find_files_stream() -> LlmStream {
    let path = std::env::temp_dir().to_string_lossy().into_owned();
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "find_files".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "find_files".to_string(),
            args: serde_json::json!({ "pattern": "*", "path": path }),
        };
        yield LlmEvent::Done;
    })
}

/// edit_file tool call stream — both sides within 4 lines.
fn edit_file_stream(old_text: String, new_text: String) -> LlmStream {
    let path = test_temp_path();
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "edit_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "edit_file".to_string(),
            args: serde_json::json!({ "path": path, "old_text": old_text, "new_text": new_text }),
        };
        yield LlmEvent::Done;
    })
}

/// Stream the JSON args of a tool call in small chunks (~4-8 chars each) at
/// Stream tool call args in small chunks (~4-8 chars each).
///
/// Yields: `ToolCallStart`, N×`ToolCallArgsDelta`, then `ToolCall`, then `Done`.
fn streaming_tool_call(tool_name: String, args: serde_json::Value, delay_ms: u64) -> LlmStream {
    let args_str = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
    Box::pin(stream! {
        let id = "test-1".to_string();
        yield LlmEvent::ToolCallStart {
            id: id.clone(),
            name: tool_name.clone(),
        };
        // Chunk the JSON string into pieces of 4-8 chars, alternating.
        let bytes = args_str.as_bytes();
        let mut pos = 0;
        let mut chunk_size = 4usize;
        while pos < bytes.len() {
            let end = (pos + chunk_size).min(bytes.len());
            // Find a valid UTF-8 boundary at or before `end`.
            let end = (pos..=end).rev().find(|&i| args_str.is_char_boundary(i)).unwrap_or(end);
            let partial_json = args_str[pos..end].to_string();
            pos = end;
            chunk_size = if chunk_size == 4 { 8 } else { 4 };
            sleep(Duration::from_millis(delay_ms)).await;
            yield LlmEvent::ToolCallArgsDelta {
                id: id.clone(),
                partial_json,
            };
        }
        yield LlmEvent::ToolCall {
            id: id.clone(),
            name: tool_name,
            args,
        };
        yield LlmEvent::Done;
    })
}

/// The multi-line content written by the `write-edit` command.
const WRITE_EDIT_CONTENT: &str = "\
context line 1: The quick brown fox\n\
context line 2: jumps over the lazy dog\n\
context line 3: Pack my box with five\n\
context line 4: dozen liquor jugs\n\
context line 5: How vexingly quick\n\
context line 6: daft zebras jump\n\
TARGET LINE: original content to be replaced\n\
context line 7: The five boxing wizards\n\
context line 8: jump quickly\n\
context line 9: Sphinx of black quartz\n\
context line 10: judge my vow\n\
context line 11: Waltz nymph for quick\n\
context line 12: jigs vex bud\n\
";

/// Fixture for the edit-padding repro: eight prefix/context lines followed by
/// eight target lines that are replaced by themselves plus one blank line.
const EDIT_PADDING_PREFIX: &str = "\
prefix line 1\nprefix line 2\nprefix line 3\nprefix line 4\nprefix line 5\nprefix line 6\nprefix line 7\nprefix line 8\n";
const EDIT_PADDING_TARGET: &str = "\
target line 1\ntarget line 2\ntarget line 3\ntarget line 4\ntarget line 5\ntarget line 6\ntarget line 7\ntarget line 8\n";

/// Build the initial write call for the edit-padding repro.
fn edit_padding_write_stream(path: String) -> LlmStream {
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "write_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "write_file".to_string(),
            args: serde_json::json!({
                "path": path,
                "content": format!("{EDIT_PADDING_PREFIX}{EDIT_PADDING_TARGET}"),
            }),
        };
        yield LlmEvent::Done;
    })
}

/// Read the file before editing to satisfy the edit tool's freshness guard.
fn edit_padding_read_stream(path: String) -> LlmStream {
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "read_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "read_file".to_string(),
            args: serde_json::json!({ "path": path }),
        };
        yield LlmEvent::Done;
    })
}

/// Replace the eight target lines with themselves plus a trailing blank line,
/// including the eight prefix lines in the edit arguments as leading context.
/// Stream the arguments slowly enough to make the in-progress intent visible.
fn edit_padding_edit_stream(path: String) -> LlmStream {
    let old_text = format!("{EDIT_PADDING_PREFIX}{EDIT_PADDING_TARGET}");
    let new_text = format!("{old_text}\n");
    streaming_tool_call(
        "edit_file".to_string(),
        serde_json::json!({ "path": path, "old_text": old_text, "new_text": new_text }),
        100,
    )
}

/// Run Python after the edit so its output log remains visible during inspection.
fn edit_padding_sleep_stream() -> LlmStream {
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "run_python".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "run_python".to_string(),
            args: serde_json::json!({
                "script": "import time\ntime.sleep(10)\nprint('edit-padding repro complete')\n",
            }),
        };
        yield LlmEvent::Done;
    })
}

/// Build a write_file streaming tool call for the write-edit command.
fn write_edit_write_stream(path: String) -> LlmStream {
    streaming_tool_call(
        "write_file".to_string(),
        serde_json::json!({
            "path": path,
            "content": WRITE_EDIT_CONTENT,
        }),
        50,
    )
}

/// Build an edit_file streaming tool call for the write-edit command.
/// Uses 6 lines of context on each side of the change.
fn write_edit_edit_stream(path: String) -> LlmStream {
    let old_text = "\
context line 1: The quick brown fox\n\
context line 2: jumps over the lazy dog\n\
context line 3: Pack my box with five\n\
context line 4: dozen liquor jugs\n\
context line 5: How vexingly quick\n\
context line 6: daft zebras jump\n\
TARGET LINE: original content to be replaced\n\
context line 7: The five boxing wizards\n\
context line 8: jump quickly\n\
context line 9: Sphinx of black quartz\n\
context line 10: judge my vow\n\
context line 11: Waltz nymph for quick\n\
context line 12: jigs vex bud\n\
";
    let new_text = "\
context line 1: The quick brown fox\n\
context line 2: jumps over the lazy dog\n\
context line 3: Pack my box with five\n\
context line 4: dozen liquor jugs\n\
context line 5: How vexingly quick\n\
context line 6: daft zebras jump\n\
TARGET LINE: replaced content — edit succeeded!\n\
context line 7: The five boxing wizards\n\
context line 8: jump quickly\n\
context line 9: Sphinx of black quartz\n\
context line 10: judge my vow\n\
context line 11: Waltz nymph for quick\n\
context line 12: jigs vex bud\n\
";
    streaming_tool_call(
        "edit_file".to_string(),
        serde_json::json!({
            "path": path,
            "old_text": old_text,
            "new_text": new_text,
        }),
        50,
    )
}

/// Build a write_file tool call for the long-lines sequence's write step.
fn long_lines_write_stream(path: String) -> LlmStream {
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "write_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "write_file".to_string(),
            args: serde_json::json!({
                "path": path,
                "content": LONG_LINES_FIXTURE,
            }),
        };
        yield LlmEvent::Done;
    })
}

/// Build a read_file tool call for the long-lines sequence's read step.
fn long_lines_read_stream(path: String) -> LlmStream {
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "read_file".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "read_file".to_string(),
            args: serde_json::json!({ "path": path }),
        };
        yield LlmEvent::Done;
    })
}

/// Build a tool call stream for a shell tool (bash / powershell / cmd).
fn shell_tool_stream(tool_name: String, command: String) -> LlmStream {
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: tool_name.clone(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: tool_name,
            args: serde_json::json!({ "command": command }),
        };
        yield LlmEvent::Done;
    })
}

/// Build a tool call stream for the `exec` tool using an argv parsed from
/// `invocation` via simple shellword (shlex) splitting.
///
/// The first token is `program`; the remainder become `args`.
/// Returns an error stream if `invocation` is empty or unparseable.
fn exec_tool_stream(invocation: String) -> LlmStream {
    let tokens = match shlex::split(&invocation) {
        Some(t) if !t.is_empty() => t,
        _ => {
            let msg = if invocation.trim().is_empty() {
                "exec: no program specified\n".to_string()
            } else {
                format!("exec: failed to parse shellwords from: {invocation}\n")
            };
            return stream_owned(msg);
        }
    };
    let program = tokens[0].clone();
    let args: Vec<String> = tokens[1..].to_vec();
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "exec".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "exec".to_string(),
            args: serde_json::json!({ "program": program, "args": args }),
        };
        yield LlmEvent::Done;
    })
}

/// Build a streaming python tool call — a 10-second script that produces
/// output over time to exercise both the streaming headline and live output body.
fn streaming_python_stream() -> LlmStream {
    streaming_tool_call(
        "run_python".to_string(),
        serde_json::json!({
            "script": "import time\nfor i in range(1, 11):\n    print(f'line {i}: processing chunk {i}...')\n    time.sleep(1)\n"
        }),
        50,
    )
}

/// Build a streaming python tool call with a medium-length (~21 line) program
/// that computes descriptive statistics on a sample dataset.
fn streaming_python_program_stream() -> LlmStream {
    streaming_tool_call(
        "run_python".to_string(),
        serde_json::json!({
            "script": "import json, math, time\n\ndef stats(values):\n    n = len(values)\n    mean = sum(values) / n\n    sv = sorted(values)\n    var = sum((x - mean) ** 2 for x in values) / n\n    return {\n        \"n\": n,\n        \"mean\": round(mean, 2),\n        \"std\": round(math.sqrt(var), 2),\n        \"median\": sv[n // 2],\n        \"min\": sv[0],\n        \"max\": sv[-1],\n    }\n\nprint(\"Running stats demo...\", flush=True)\ntime.sleep(0.3)\ndata = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100]\nprint(f\"Data ({len(data)} values): {data}\", flush=True)\ntime.sleep(0.3)\nresult = stats(data)\nprint(json.dumps(result, indent=2))\nprint(\"Done.\", flush=True)"
        }),
        50,
    )
}

/// Build a streaming bash tool call — a 10-second script that produces
/// output over time to exercise both the streaming headline and live output body.
fn streaming_bash_stream() -> LlmStream {
    streaming_tool_call(
        "bash".to_string(),
        serde_json::json!({
            "command": "for i in $(seq 1 10); do echo \"line $i: $(date +%H:%M:%S)\"; sleep 1; done"
        }),
        50,
    )
}

/// Build a tool call stream that emits three parallel `bash` tool calls in a
/// single batch.
///
/// Each command prints a numbered line every second and finishes in reverse
/// order (10 s, 8 s, 6 s), so the streaming of all three blocks and their
/// out-of-order completion can be observed.
fn parallel_stream_bash_stream() -> LlmStream {
    let commands: [(&str, &str); 3] = [
        (
            "parallel-1",
            "for i in $(seq 1 10); do echo \"tool-1: line $i/10\"; sleep 1; done",
        ),
        (
            "parallel-2",
            "for i in $(seq 1 8); do echo \"tool-2: line $i/8\"; sleep 1; done",
        ),
        (
            "parallel-3",
            "for i in $(seq 1 6); do echo \"tool-3: line $i/6\"; sleep 1; done",
        ),
    ];
    Box::pin(stream! {
        for (id, command) in commands {
            yield LlmEvent::ToolCallStart {
                id: id.to_string(),
                name: "bash".to_string(),
            };
            yield LlmEvent::ToolCall {
                id: id.to_string(),
                name: "bash".to_string(),
                args: serde_json::json!({ "command": command }),
            };
        }
        yield LlmEvent::Done;
    })
}

/// Build a streaming ask_user tool call with options and freeform.
fn streaming_ask_stream(question: String, context: Option<&'static str>) -> LlmStream {
    let options: serde_json::Value = vec!["Option A", "Option B", "Option C"]
        .into_iter()
        .map(|s| serde_json::Value::String(s.to_string()))
        .collect::<Vec<_>>()
        .into();
    let mut args = serde_json::json!({
        "question": question,
        "options": options,
        "allowFreeform": true,
    });
    if let Some(ctx) = context {
        args["context"] = serde_json::Value::String(ctx.to_string());
    }
    streaming_tool_call("ask_user".to_string(), args, 50)
}

/// Build a streaming ask_user tool call with context, options, and freeform.
fn streaming_ask_context_stream(question: String) -> LlmStream {
    streaming_ask_stream(question, Some(ASK_CONTEXT))
}

/// Build a streaming ask_user tool call with freeform only (no options).
fn streaming_ask_type_stream(question: String) -> LlmStream {
    streaming_tool_call(
        "ask_user".to_string(),
        serde_json::json!({
            "question": question,
            "options": [],
            "allowFreeform": true,
        }),
        50,
    )
}

/// Build a streaming ask_user tool call with options only (no freeform).
fn streaming_ask_notype_stream(question: String) -> LlmStream {
    let options: serde_json::Value = vec!["Choice 1", "Choice 2", "Choice 3"]
        .into_iter()
        .map(|s| serde_json::Value::String(s.to_string()))
        .collect::<Vec<_>>()
        .into();
    streaming_tool_call(
        "ask_user".to_string(),
        serde_json::json!({
            "question": question,
            "options": options,
            "allowFreeform": false,
        }),
        50,
    )
}

/// Build a non-streaming python tool call (quick, single output).
fn python_stream() -> LlmStream {
    Box::pin(stream! {
        yield LlmEvent::ToolCallStart {
            id: "test-1".to_string(),
            name: "run_python".to_string(),
        };
        yield LlmEvent::ToolCall {
            id: "test-1".to_string(),
            name: "run_python".to_string(),
            args: serde_json::json!({ "script": "print('hello from test provider')" }),
        };
        yield LlmEvent::Done;
    })
}

/// Collect the trailing tool results (the most recent tool batch) from the
/// message history, in order, as `(call_id, content)` pairs.
///
/// Walks backward from the end until it leaves the trailing run of
/// `ToolCall`/`ToolResult` messages, so a parallel batch yields every result
/// rather than only the last one.
fn collect_trailing_tool_results(messages: &[Message]) -> Vec<(String, String)> {
    let mut results = Vec::new();
    for m in messages.iter().rev() {
        match m.role {
            Role::ToolResult => {
                let id = m.tool_call_id.clone().unwrap_or_else(|| "tool".to_string());
                results.push((id, m.content.clone()));
            }
            Role::ToolCall => {}
            _ => break,
        }
    }
    results.reverse();
    results
}

// ── LlmProvider impl ──────────────────────────────────────────────────────────

impl TestProvider {
    /// Drive the bash-background-job scripted sequence.
    ///
    /// Steps (called with the tool result from the *previous* step):
    ///   1 → start `sleep 60` in the background and print its PID
    ///   2 → parse PID from result; check process is running with `ps -p <pid>`
    ///   3 → kill it with `kill <pid>`
    ///   4 → verify it is gone with `ps -p <pid>`
    ///   5 → emit final summary text, reset to idle
    fn advance_sequence(&self, step: u8, tool_result: &str) -> LlmStream {
        let seq = Arc::clone(&self.sequence_step);
        let pid_store = Arc::clone(&self.sequence_pid);
        match step {
            1 => {
                seq.store(2, Ordering::SeqCst);
                shell_tool_stream("bash".to_string(), "sleep 60 & echo $!".to_string())
            }
            2 => {
                // Parse PID from the tool result (first token on first non-empty line).
                let pid: u32 = tool_result
                    .lines()
                    .find_map(|l| l.split_whitespace().next()?.parse().ok())
                    .unwrap_or(0);
                pid_store.store(pid, Ordering::SeqCst);
                seq.store(3, Ordering::SeqCst);
                shell_tool_stream("bash".to_string(), format!("ps -p {pid}"))
            }
            3 => {
                let pid = pid_store.load(Ordering::SeqCst);
                seq.store(4, Ordering::SeqCst);
                shell_tool_stream("bash".to_string(), format!("kill {pid}"))
            }
            4 => {
                let pid = pid_store.load(Ordering::SeqCst);
                seq.store(5, Ordering::SeqCst);
                shell_tool_stream("bash".to_string(), format!("ps -p {pid}"))
            }
            _ => {
                // Sequence finished — emit a summary.
                seq.store(0, Ordering::SeqCst);
                pid_store.store(0, Ordering::SeqCst);
                stream_owned(
                    "Background-job sequence complete: started sleep 60, confirmed it was running, killed it, and confirmed it was gone.\n"
                        .to_string(),
                )
            }
        }
    }

    /// Drive the long-lines scripted sequence.
    ///
    /// Steps:
    ///   1 → write_file with 10 very long lines (~200 chars each)
    ///   2 → bash: grep for a pattern matching all lines
    ///   3 → read_file the temp file
    ///   4 → emit summary, reset to idle
    fn advance_long_lines(&self, step: u8, _tool_result: &str) -> LlmStream {
        let seq = Arc::clone(&self.long_lines_step);
        let path_guard = Arc::clone(&self.long_lines_path);
        match step {
            1 => {
                seq.store(2, Ordering::SeqCst);
                let path = path_guard.lock().unwrap().clone();
                long_lines_write_stream(path)
            }
            2 => {
                seq.store(3, Ordering::SeqCst);
                let path = path_guard.lock().unwrap().clone();
                // grep for a pattern that matches every line (they all contain "the").
                shell_tool_stream("bash".to_string(), format!("grep -n 'the' '{path}'"))
            }
            3 => {
                seq.store(4, Ordering::SeqCst);
                let path = path_guard.lock().unwrap().clone();
                long_lines_read_stream(path)
            }
            _ => {
                seq.store(0, Ordering::SeqCst);
                stream_owned(
                    "Long-lines sequence complete: wrote 10 very long lines, grepped them all, and read the file back.\n\
                     Scroll up to verify the wrapped-line limit is enforced in both shell output (grep) and read_file output.\n"
                        .to_string(),
                )
            }
        }
    }

    /// Drive the padding tour (see `docs/STREAMING-STABILITY-SPEC.md`).
    ///
    /// Each step streams some content and ends with a tool call so the loop
    /// continues; the tour advances when the result arrives. The last step
    /// answers and the loop ends.
    fn advance_padding_tour(&self, step: u8) -> LlmStream {
        let next = |step: u8| self.padding_tour_step.store(step, Ordering::SeqCst);
        let path = self.padding_tour_path.lock().unwrap().clone();
        match step {
            // Growth only: six lines, one a frame, then an idle gap that brings
            // the activity row back with no padding available.
            1 => {
                next(2);
                shell_tool_stream(
                    "bash".to_string(),
                    format!(
                        "for i in 1 2 3 4 5 6; do echo \"tour 1: line $i\"; sleep 0.3; done; \
                         {{ for i in 1 2 3 4 5 6 7 8; do echo \"prefix line $i\"; done; \
                         for i in 1 2 3 4 5 6 7 8; do echo \"target line $i\"; done; }} > '{path}'; \
                         sleep 2"
                    ),
                )
            }
            // Freshness read for the edit below; the body is much taller than
            // the one-line arguments.
            2 => {
                next(3);
                read_file_stream_at(path)
            }
            // streaming edit_file: the diff collapses as the new text arrives,
            // leaving several rows of padding.
            3 => {
                next(4);
                let original = format!("{EDIT_PADDING_PREFIX}{EDIT_PADDING_TARGET}");
                streaming_tool_call(
                    "edit_file".to_string(),
                    serde_json::json!({
                        "path": path,
                        "old_text": original,
                        "new_text": format!("{original}\n"),
                    }),
                    80,
                )
            }
            // Growth: the first rows are spent on the padding, the next steals
            // the activity row, the rest scrolls.
            4 => {
                next(5);
                shell_tool_stream(
                    "bash".to_string(),
                    "for i in 1 2 3 4 5 6 7; do echo \"tour 4: line $i\"; sleep 0.35; done"
                        .to_string(),
                )
            }
            // The other shrink source: a streaming block that trims its
            // trailing row, leaving one padding row.
            5 => {
                next(6);
                tour_thinking_step(2_000, "bash", serde_json::json!({ "command": "true" }))
            }
            // Idle: the activity row returns onto the padding row.
            6 => {
                next(7);
                shell_tool_stream(
                    "bash".to_string(),
                    "echo 'tour 6: line 1'; sleep 4".to_string(),
                )
            }
            // Asynchronous multi-tool batch: a growing shell body, a taller
            // read_file result and a write_file preview overlap in frames.
            7 => {
                next(8);
                tour_batch_stream(
                    "for i in 1 2 3 4 5 6 7 8; do echo \"tour 7: line $i\"; sleep 0.4; done",
                    path,
                )
            }
            // Local work with no output, then the answer.
            8 => {
                next(9);
                shell_tool_stream(
                    "bash".to_string(),
                    "sleep 5; echo 'tour 8: local work done'".to_string(),
                )
            }
            _ => {
                next(0);
                stream_owned(
                    "Padding tour complete. Growth should consume padding, then the activity row, and only \
                     residual growth should move existing content upward. The activity row keeps its own space.\n"
                        .to_string(),
                )
            }
        }
    }
}

impl super::LlmProvider for TestProvider {
    fn stream_chat(&self, messages: Vec<Message>, context: LlmRequestContext) -> LlmStream {
        self.stream_chat_with_tools(messages, vec![], context)
    }

    fn stream_chat_with_tools(
        &self,
        messages: Vec<Message>,
        _tools: Vec<ToolDefinition>,
        _context: LlmRequestContext,
    ) -> LlmStream {
        // If a scripted sequence is in progress, advance it on every ToolResult.
        if let Some(last) = messages.last()
            && last.role == Role::ToolResult
        {
            if self.streaming_ask_response.swap(false, Ordering::SeqCst) && !last.is_error {
                let content = last.content.clone();
                return stream_owned_after_delay(
                    format!("Tool result:\n\n```\n{content}\n```\n"),
                    Duration::from_secs(1),
                );
            }

            let ep_step = self.edit_padding_step.load(Ordering::SeqCst);
            if ep_step == 1 {
                self.edit_padding_step.store(2, Ordering::SeqCst);
                let path = self.edit_padding_path.lock().unwrap().clone();
                return edit_padding_read_stream(path);
            }
            if ep_step == 2 {
                self.edit_padding_step.store(3, Ordering::SeqCst);
                let path = self.edit_padding_path.lock().unwrap().clone();
                return edit_padding_edit_stream(path);
            }
            if ep_step == 3 {
                self.edit_padding_step.store(4, Ordering::SeqCst);
                return edit_padding_sleep_stream();
            }
            if ep_step == 4 {
                self.edit_padding_step.store(0, Ordering::SeqCst);
                return stream_owned(
                    "Edit-padding repro complete: the file was rewritten with one extra blank line, then Python slept for 10 seconds.\n".to_string(),
                );
            }

            // Check write-edit sequence first.
            let we_step = self.write_edit_step.load(Ordering::SeqCst);
            if we_step == 1 {
                self.write_edit_step.store(2, Ordering::SeqCst);
                let path = self.write_edit_path.lock().unwrap().clone();
                return write_edit_edit_stream(path);
            }
            if we_step == 2 {
                // Edit result received — emit summary (after optional throbber delay).
                self.write_edit_step.store(0, Ordering::SeqCst);
                if self.write_edit_throbber.swap(false, Ordering::SeqCst) {
                    return Box::pin(stream! {
                        // Delay long enough for the edit_file result block to finish
                        // rendering and the throbber to appear (idle threshold).
                        sleep(Duration::from_secs(4)).await;
                        let summary = "write-edit sequence complete: wrote the file and edited it with 6 lines of context on each side.\n\
                                      (4 s delay inserted after edit to exercise throbber-after-shrink rendering.)\n";
                        for word in summary.split_inclusive(' ').map(ToOwned::to_owned).collect::<Vec<_>>() {
                            yield LlmEvent::Token { text: word, phase: AssistantPhase::Final };
                        }
                        yield LlmEvent::Done;
                    });
                }
                return stream_owned(
                    "write-edit sequence complete: wrote the file and edited it with 6 lines of context on each side.\n"
                        .to_string(),
                );
            }

            // Check long-lines sequence.
            let ll_step = self.long_lines_step.load(Ordering::SeqCst);
            if ll_step > 0 {
                return self.advance_long_lines(ll_step, &last.content.clone());
            }

            // Check padding tour.
            let tour_step = self.padding_tour_step.load(Ordering::SeqCst);
            if tour_step > 0 {
                return self.advance_padding_tour(tour_step);
            }

            let step = self.sequence_step.load(Ordering::SeqCst);
            if step > 0 {
                return self.advance_sequence(step, &last.content.clone());
            }
            // Not in a sequence — echo the batch's tool result(s).
            let results = collect_trailing_tool_results(&messages);
            if results.len() <= 1 {
                let content = last.content.clone();
                let response = format!("Tool result:\n\n```\n{content}\n```\n");
                return stream_owned(response);
            }
            let mut response = format!("Tool results ({}):\n", results.len());
            for (id, content) in results {
                response.push_str(&format!("\n### {id}\n\n```\n{content}\n```\n"));
            }
            return stream_owned(response);
        }

        // Otherwise parse the last user message as a command.
        let input = messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.content.trim().to_string())
            .unwrap_or_default();

        let (cmd, rest) = match input.split_once(char::is_whitespace) {
            Some((c, r)) => (c.to_ascii_lowercase(), r.trim().to_string()),
            None => (input.to_ascii_lowercase(), String::new()),
        };

        match cmd.as_str() {
            "help" => stream_text(HELP_TEXT, None),

            "markdown" => stream_text(MARKDOWN_FIXTURE, None),

            "echo" => {
                let text = if rest.is_empty() {
                    "(nothing to echo)".to_string()
                } else {
                    rest
                };
                stream_owned(text + "\n")
            }

            "slow" => {
                let text = if rest.is_empty() {
                    "(nothing to slow-stream)".to_string()
                } else {
                    rest
                };
                // stream_owned with a per-word delay
                Box::pin(stream! {
                    for word in text.split_inclusive(' ').map(ToOwned::to_owned).collect::<Vec<_>>() {
                        sleep(Duration::from_millis(150)).await;
                        yield LlmEvent::Token {
                            text: word,
                            phase: AssistantPhase::Final,
                        };
                    }
                    yield LlmEvent::Done;
                })
            }

            "stream-lines" => {
                // Stream 10 numbered lines, sleeping `interval` seconds between
                // each. `rest` is the interval as a float (e.g. "0.5").
                let interval = rest
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite() && *s >= 0.0)
                    .unwrap_or(0.5);
                let duration = Duration::from_secs_f64(interval);
                Box::pin(stream! {
                    for i in 1..=10 {
                        sleep(duration).await;
                        yield LlmEvent::Token {
                            text: format!("- line {i}/10\n"),
                            phase: AssistantPhase::Final,
                        };
                    }
                    yield LlmEvent::Done;
                })
            }

            "stream-thinking" => {
                // Stream simulated thinking tokens for 5 seconds. The default
                // tick is 20 ms — far faster than a real provider — so per-chunk
                // overhead shows up quickly. Chunk lengths vary: mostly short
                // slices, with occasional larger bursts, and boundaries fall
                // anywhere (including mid-word and mid-character).
                //
                // `rest` overrides the base tick in seconds. A single tick may
                // emit several chunks, and every chunk is followed by a delay of
                // 0.5×–1.5× the tick so the cadence is uneven as well.
                let interval = rest
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite() && *s > 0.0 && *s <= 1.0)
                    .unwrap_or(0.02);
                let total = Duration::from_secs(5);
                Box::pin(stream! {
                    let start = tokio::time::Instant::now();
                    let mut rng = TestRng::new();
                    let text = THINKING_STREAM_FIXTURE;
                    let mut pos = 0usize;
                    while start.elapsed() < total {
                        // 1–3 chunks per tick.
                        let chunks = rng.range(1, 3);
                        for _ in 0..chunks {
                            if pos >= text.len() {
                                pos = 0;
                            }
                            // Most chunks are 1–12 chars; roughly one in six is
                            // a larger burst of 20–100 chars.
                            let want = if rng.range(0, 5) == 0 {
                                rng.range(20, 100)
                            } else {
                                rng.range(1, 12)
                            };
                            let end = (pos + want..=text.len())
                                .find(|&i| text.is_char_boundary(i))
                                .unwrap_or(text.len());
                            // Every so often end the chunk with a line break,
                            // and more rarely with a blank line, so the
                            // renderer also sees multi-line thinking output.
                            let trailer = match rng.range(0, 19) {
                                0 => "\n\n",
                                1..=6 => "\n",
                                _ => "",
                            };
                            let chunk = format!("{}{trailer}", &text[pos..end]);
                            pos = end;
                            yield LlmEvent::ThinkingToken(chunk);
                        }
                        // Jitter the delay between 0.5× and 1.5× the base tick.
                        let factor = 0.5 + rng.range(0, 1000) as f64 / 1000.0;
                        sleep(Duration::from_secs_f64(interval * factor)).await;
                    }
                    yield LlmEvent::Done;
                })
            }

            "thinking" => {
                let answer = if rest.is_empty() {
                    "Thinking complete.".to_string()
                } else {
                    rest
                };
                Box::pin(stream! {
                    let thought = "Let me consider this carefully... The test provider is exercising the thinking UI path. This simulated chain-of-thought is intentionally verbose to give the UI something to render.";
                    for chunk in thought.split_inclusive(' ') {
                        yield LlmEvent::ThinkingToken(chunk.to_string());
                    }
                    for word in answer.split_inclusive(' ').map(ToOwned::to_owned).collect::<Vec<_>>() {
                        yield LlmEvent::Token {
                            text: word,
                            phase: AssistantPhase::Final,
                        };
                    }
                    yield LlmEvent::Done;
                })
            }

            "status" => {
                let msg = if rest.is_empty() {
                    "Test status message".to_string()
                } else {
                    rest
                };
                Box::pin(stream! {
                    yield LlmEvent::StatusUpdate(msg);
                    let confirmation = "Status sent.\n";
                    for word in confirmation.split_inclusive(' ') {
                        yield LlmEvent::Token {
                            text: word.to_string(),
                            phase: AssistantPhase::Final,
                        };
                    }
                    yield LlmEvent::Done;
                })
            }

            "error" => Box::pin(stream! {
                yield LlmEvent::Error(ProviderError::other("test", "test error triggered by 'error' command"));
            }),

            "system" => {
                let system_content = messages
                    .iter()
                    .find(|m| m.role == Role::System)
                    .map(|m| m.content.clone())
                    .unwrap_or_else(|| "(no system prompt found)".to_string());
                let response = format!("System prompt:\n\n```\n{system_content}\n```\n");
                stream_owned(response)
            }

            "ask" => {
                let question = if rest.is_empty() {
                    ASK_QUESTION.to_string()
                } else {
                    rest
                };
                ask_user_stream(question, None, &["Option A", "Option B", "Option C"], true)
            }

            "ask-context" => {
                let question = if rest.is_empty() {
                    ASK_CONTEXT_QUESTION.to_string()
                } else {
                    rest
                };
                ask_user_stream(
                    question,
                    Some(ASK_CONTEXT),
                    &["Quick pass", "Full pass", "Investigate further"],
                    true,
                )
            }

            "ask-type" => {
                let question = if rest.is_empty() {
                    ASK_TYPE_QUESTION.to_string()
                } else {
                    rest
                };
                ask_user_stream(question, None, &[], true)
            }

            "ask-notype" => {
                let question = if rest.is_empty() {
                    ASK_NOTYPE_QUESTION.to_string()
                } else {
                    rest
                };
                ask_user_stream(question, None, &["Choice 1", "Choice 2", "Choice 3"], false)
            }

            "ask-long" => {
                let question = if rest.is_empty() {
                    ASK_NOTYPE_QUESTION.to_string()
                } else {
                    rest
                };
                // Repro for larsch/xi-agent-planning#13: option titles wider
                // than the terminal must wrap, not clip. Freeform disabled so
                // only the options exercise the selection menu.
                ask_user_stream(question, None, LONG_OPTIONS, false)
            }

            "stream-ask" => {
                let question = if rest.is_empty() {
                    ASK_QUESTION.to_string()
                } else {
                    rest
                };
                self.streaming_ask_response.store(true, Ordering::SeqCst);
                streaming_ask_stream(question, None)
            }

            "stream-ask-context" => {
                let question = if rest.is_empty() {
                    ASK_CONTEXT_QUESTION.to_string()
                } else {
                    rest
                };
                self.streaming_ask_response.store(true, Ordering::SeqCst);
                streaming_ask_context_stream(question)
            }

            "stream-ask-type" => {
                let question = if rest.is_empty() {
                    ASK_TYPE_QUESTION.to_string()
                } else {
                    rest
                };
                self.streaming_ask_response.store(true, Ordering::SeqCst);
                streaming_ask_type_stream(question)
            }

            "stream-ask-notype" => {
                let question = if rest.is_empty() {
                    ASK_NOTYPE_QUESTION.to_string()
                } else {
                    rest
                };
                self.streaming_ask_response.store(true, Ordering::SeqCst);
                streaming_ask_notype_stream(question)
            }

            "bash" => {
                let command = if rest.is_empty() {
                    "echo 'hello from test provider'".to_string()
                } else {
                    rest
                };
                shell_tool_stream("bash".to_string(), command)
            }

            "powershell" => {
                let command = if rest.is_empty() {
                    "Write-Host 'hello from test provider'".to_string()
                } else {
                    rest
                };
                shell_tool_stream("powershell".to_string(), command)
            }

            "cmd" => {
                let command = if rest.is_empty() {
                    "echo hello from test provider".to_string()
                } else {
                    rest
                };
                shell_tool_stream("cmd".to_string(), command)
            }

            "exec" => exec_tool_stream(rest),

            "emoji" => stream_text(EMOJI_FIXTURE, None),

            "bash-background-job" => {
                self.sequence_step.store(1, Ordering::SeqCst);
                self.advance_sequence(1, "")
            }

            "stream-bash" => streaming_bash_stream(),

            "parallel-stream" => parallel_stream_bash_stream(),

            "stream-python" => streaming_python_stream(),

            "python-program" => streaming_python_program_stream(),

            "run_python" => python_stream(),

            "write" => write_file_stream(),

            "write-edit" => {
                // Generate a random temp file path, store it, then stream write_file.
                let fname = format!(
                    "xi-test-write-edit-{}.txt",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos())
                        .unwrap_or(0)
                );
                let path = std::env::temp_dir()
                    .join(fname)
                    .to_string_lossy()
                    .into_owned();
                *self.write_edit_path.lock().unwrap() = path.clone();
                self.write_edit_step.store(1, Ordering::SeqCst);
                write_edit_write_stream(path)
            }

            "edit-padding-repro" => {
                // Write fixture, perform an identity edit plus one blank line,
                // then run Python sleep so the completed output stays visible.
                let fname = format!(
                    "xi-test-edit-padding-{}.txt",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos())
                        .unwrap_or(0)
                );
                let path = std::env::temp_dir()
                    .join(fname)
                    .to_string_lossy()
                    .into_owned();
                *self.edit_padding_path.lock().unwrap() = path.clone();
                self.edit_padding_step.store(1, Ordering::SeqCst);
                edit_padding_write_stream(path)
            }

            "write-edit-throbber" => {
                // Same as write-edit but inserts a 4 s delay after the edit
                // result so the throbber appears while the bottom gap is visible.
                self.write_edit_throbber.store(true, Ordering::SeqCst);
                let fname = format!(
                    "xi-test-write-edit-throbber-{}.txt",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos())
                        .unwrap_or(0)
                );
                let path = std::env::temp_dir()
                    .join(fname)
                    .to_string_lossy()
                    .into_owned();
                *self.write_edit_path.lock().unwrap() = path.clone();
                self.write_edit_step.store(1, Ordering::SeqCst);
                write_edit_write_stream(path)
            }

            "long-lines" => {
                // 3-step sequence: write 10 very long lines, grep all, read back.
                let fname = format!(
                    "xi-test-long-lines-{}.txt",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos())
                        .unwrap_or(0)
                );
                let path = std::env::temp_dir()
                    .join(fname)
                    .to_string_lossy()
                    .into_owned();
                *self.long_lines_path.lock().unwrap() = path.clone();
                self.long_lines_step.store(1, Ordering::SeqCst);
                self.advance_long_lines(1, "")
            }

            "padding-tour" => {
                // Nine-step tour of the streaming padding rules; see
                // docs/STREAMING-STABILITY-SPEC.md for the expected geometry per step.
                let fname = format!(
                    "xi-test-padding-tour-{}.txt",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos())
                        .unwrap_or(0)
                );
                let path = std::env::temp_dir()
                    .join(fname)
                    .to_string_lossy()
                    .into_owned();
                *self.padding_tour_path.lock().unwrap() = path;
                self.padding_tour_step.store(1, Ordering::SeqCst);
                self.advance_padding_tour(1)
            }

            "read" => read_file_stream(READ_SHORT_FIXTURE),

            "read-long" => read_file_stream(READ_LONG_FIXTURE),

            "find" => find_files_stream(),

            "learn" => {
                let name = if rest.is_empty() {
                    "xi-config-skills".to_string()
                } else {
                    rest
                };
                learn_stream(name)
            }

            "edit" => {
                // Short edit: both sides within the 4-line diff limit.
                let old = "Hello from the xi-agent test provider\n".to_string();
                let new = "Hello from the xi-agent test provider — edited!\n".to_string();
                edit_file_stream(old, new)
            }

            "edit-long" => {
                // Long edit: 6 lines per side to exercise per-side truncation.
                let old =
                    "old line 1\nold line 2\nold line 3\nold line 4\nold line 5\nold line 6\n"
                        .to_string();
                let new =
                    "new line 1\nnew line 2\nnew line 3\nnew line 4\nnew line 5\nnew line 6\n"
                        .to_string();
                edit_file_stream(old, new)
            }

            "" => stream_text("Type 'help' for a list of test provider commands.\n", None),

            _ => {
                let msg = format!("Unknown command: '{cmd}'. Type 'help' for a list.\n");
                stream_owned(msg)
            }
        }
    }

    fn list_models(&self) -> ModelListFuture {
        Box::pin(async { Ok(vec!["test".to_string()]) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::LlmProvider;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn streaming_ask_response_waits_one_second_after_user_reply() {
        let provider = TestProvider::new();
        let _ask_events: Vec<LlmEvent> = provider
            .stream_chat(
                vec![Message::user("stream-ask")],
                LlmRequestContext::default(),
            )
            .collect()
            .await;

        let start = tokio::time::Instant::now();
        let response: Vec<LlmEvent> = provider
            .stream_chat(
                vec![
                    Message::user("stream-ask"),
                    Message::tool_result("test-1", "Option A", false),
                ],
                LlmRequestContext::default(),
            )
            .collect()
            .await;

        assert!(start.elapsed() >= Duration::from_secs(1));
        assert!(
            response
                .iter()
                .any(|event| matches!(event, LlmEvent::Token { .. }))
        );
        assert!(response.iter().any(|event| matches!(event, LlmEvent::Done)));
    }

    #[tokio::test]
    async fn ask_long_command_emits_over_long_options() {
        let provider = TestProvider::new();
        let events: Vec<LlmEvent> = provider
            .stream_chat(
                vec![Message::user("ask-long")],
                LlmRequestContext::default(),
            )
            .collect()
            .await;

        let tool_call = events
            .iter()
            .find_map(|event| match event {
                LlmEvent::ToolCall { name, args, .. } if name == "ask_user" => Some(args),
                _ => None,
            })
            .expect("expected ask_user tool call");

        let options = tool_call
            .get("options")
            .and_then(serde_json::Value::as_array)
            .expect("expected options array");
        assert_eq!(options.len(), LONG_OPTIONS.len());
        for (option, expected) in options.iter().zip(LONG_OPTIONS) {
            assert_eq!(option.as_str(), Some(*expected));
        }
        // The fixture must actually exercise the clipping repro: at least one
        // option is wider than eighty columns.
        assert!(
            LONG_OPTIONS.iter().any(|o| o.len() > 80),
            "fixture should include an over-long option"
        );
    }

    #[tokio::test]
    async fn ask_context_command_emits_context_argument() {
        let provider = TestProvider::new();
        let events: Vec<LlmEvent> = provider
            .stream_chat(
                vec![Message::user("ask-context")],
                LlmRequestContext::default(),
            )
            .collect()
            .await;

        let tool_call = events
            .iter()
            .find_map(|event| match event {
                LlmEvent::ToolCall { name, args, .. } if name == "ask_user" => Some(args),
                _ => None,
            })
            .expect("expected ask_user tool call");

        assert_eq!(
            tool_call.get("context").and_then(serde_json::Value::as_str),
            Some(ASK_CONTEXT)
        );
        assert_eq!(
            tool_call
                .get("question")
                .and_then(serde_json::Value::as_str),
            Some(ASK_CONTEXT_QUESTION)
        );
    }

    #[tokio::test]
    async fn edit_padding_repro_emits_write_edit_and_python_sleep() {
        let provider = TestProvider::new();
        let initial: Vec<LlmEvent> = provider
            .stream_chat(
                vec![Message::user("edit-padding-repro")],
                LlmRequestContext::default(),
            )
            .collect()
            .await;
        let write_args = initial
            .iter()
            .find_map(|event| match event {
                LlmEvent::ToolCall { name, args, .. } if name == "write_file" => Some(args),
                _ => None,
            })
            .expect("expected initial write_file call");
        let original = format!("{EDIT_PADDING_PREFIX}{EDIT_PADDING_TARGET}");
        assert_eq!(write_args["content"].as_str(), Some(original.as_str()));
        let path = write_args["path"].as_str().unwrap().to_string();

        let read: Vec<LlmEvent> = provider
            .stream_chat(
                vec![
                    Message::user("edit-padding-repro"),
                    Message::tool_result("test-1", "written", false),
                ],
                LlmRequestContext::default(),
            )
            .collect()
            .await;
        assert!(read.iter().any(|event| matches!(
            event,
            LlmEvent::ToolCall { name, .. } if name == "read_file"
        )));

        let edited: Vec<LlmEvent> = provider
            .stream_chat(
                vec![
                    Message::user("edit-padding-repro"),
                    Message::tool_result("test-1", "written", false),
                    Message::tool_result("test-1", "read", false),
                ],
                LlmRequestContext::default(),
            )
            .collect()
            .await;
        let edit_args = edited
            .iter()
            .find_map(|event| match event {
                LlmEvent::ToolCall { name, args, .. } if name == "edit_file" => Some(args),
                _ => None,
            })
            .expect("expected edit_file call");
        assert_eq!(edit_args["path"].as_str(), Some(path.as_str()));
        assert_eq!(edit_args["old_text"].as_str(), Some(original.as_str()));
        let edited_text = format!("{original}\n");
        assert_eq!(edit_args["new_text"].as_str(), Some(edited_text.as_str()));

        let slept: Vec<LlmEvent> = provider
            .stream_chat(
                vec![
                    Message::user("edit-padding-repro"),
                    Message::tool_result("test-1", "written", false),
                    Message::tool_result("test-1", "read", false),
                    Message::tool_result("test-1", "edited", false),
                ],
                LlmRequestContext::default(),
            )
            .collect()
            .await;
        let script = slept
            .iter()
            .find_map(|event| match event {
                LlmEvent::ToolCall { name, args, .. } if name == "run_python" => {
                    args["script"].as_str()
                }
                _ => None,
            })
            .expect("expected Python sleep call");
        assert!(script.contains("time.sleep(10)"));
    }

    #[tokio::test]
    async fn parallel_stream_command_emits_three_bash_tool_calls() {
        let provider = TestProvider::new();
        let events: Vec<LlmEvent> = provider
            .stream_chat(
                vec![Message::user("parallel-stream")],
                LlmRequestContext::default(),
            )
            .collect()
            .await;

        let calls: Vec<(String, String)> = events
            .iter()
            .filter_map(|event| match event {
                LlmEvent::ToolCall { id, name, args } if name == "bash" => {
                    let command = args.get("command").and_then(serde_json::Value::as_str);
                    Some((id.clone(), command.unwrap_or_default().to_string()))
                }
                _ => None,
            })
            .collect();

        assert_eq!(calls.len(), 3, "expected exactly three bash tool calls");
        assert_eq!(calls[0].0, "parallel-1");
        assert_eq!(calls[1].0, "parallel-2");
        assert_eq!(calls[2].0, "parallel-3");

        // Durations finish in reverse order: 10 s, 8 s, 6 s.
        assert!(
            calls[0].1.contains("seq 1 10"),
            "first command should run 10 s"
        );
        assert!(
            calls[1].1.contains("seq 1 8"),
            "second command should run 8 s"
        );
        assert!(
            calls[2].1.contains("seq 1 6"),
            "third command should run 6 s"
        );

        // All three intents must precede the single Done event.
        let done_idx = events
            .iter()
            .position(|e| matches!(e, LlmEvent::Done))
            .expect("expected Done");
        let last_call_idx = events
            .iter()
            .rposition(|e| matches!(e, LlmEvent::ToolCall { .. }))
            .expect("expected a ToolCall");
        assert!(last_call_idx < done_idx, "all tool calls must precede Done");
    }

    #[tokio::test]
    async fn stream_lines_command_emits_ten_lines() {
        let provider = TestProvider::new();
        let events: Vec<LlmEvent> = provider
            .stream_chat(
                vec![Message::user("stream-lines 0")],
                LlmRequestContext::default(),
            )
            .collect()
            .await;

        let tokens: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                LlmEvent::Token { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();

        assert_eq!(tokens.len(), 10, "expected exactly ten lines");
        for (i, t) in tokens.iter().enumerate() {
            assert_eq!(t, &format!("- line {}/10\n", i + 1));
        }
        assert!(events.iter().any(|e| matches!(e, LlmEvent::Done)));
    }

    #[tokio::test]
    async fn padding_tour_walks_every_step() {
        let provider = TestProvider::new();
        let mut messages = vec![Message::user("padding-tour")];
        let mut batches: Vec<Vec<String>> = Vec::new();

        // Eight tool steps; the tour advances on their results and then answers.
        let expected = [
            vec!["bash"],
            vec!["read_file"],
            vec!["edit_file"],
            vec!["bash"],
            vec!["bash"],
            vec!["bash"],
            vec!["bash", "read_file", "write_file"],
            vec!["bash"],
        ];
        for (step, expected_calls) in expected.iter().enumerate() {
            let events: Vec<LlmEvent> = provider
                .stream_chat(messages.clone(), LlmRequestContext::default())
                .collect()
                .await;
            let calls: Vec<String> = events
                .iter()
                .filter_map(|event| match event {
                    LlmEvent::ToolCall { name, .. } => Some(name.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                calls,
                expected_calls
                    .iter()
                    .map(|name| (*name).to_string())
                    .collect::<Vec<_>>(),
                "padding tour tool sequence drifted at step {}",
                step + 1
            );
            messages.push(Message::assistant(""));
            for (i, name) in calls.iter().enumerate() {
                let id = format!("tour-{i}");
                messages.push(Message::tool_call(&id, name, serde_json::json!({})));
                messages.push(Message::tool_result(&id, "ok", false));
            }
            batches.push(calls);
        }

        assert_eq!(
            batches[6].len(),
            3,
            "the multi-tool batch streams three tool calls"
        );

        // The final step ends the turn with text.
        let events: Vec<LlmEvent> = provider
            .stream_chat(messages, LlmRequestContext::default())
            .collect()
            .await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LlmEvent::Token { .. })),
            "the tour ends with a summary"
        );
    }

    #[tokio::test]
    async fn stream_thinking_command_emits_thinking_tokens() {
        let provider = TestProvider::new();
        let mut stream = std::pin::pin!(provider.stream_chat(
            vec![Message::user("stream-thinking 0.001")],
            LlmRequestContext::default(),
        ));
        let first = stream.next().await;
        assert!(matches!(first, Some(LlmEvent::ThinkingToken(_))));
    }

    #[tokio::test]
    async fn stream_thinking_chunks_vary_in_length() {
        let provider = TestProvider::new();
        let mut stream = std::pin::pin!(provider.stream_chat(
            vec![Message::user("stream-thinking 0.001")],
            LlmRequestContext::default(),
        ));

        let mut lengths = Vec::new();
        let mut text = String::new();
        while lengths.len() < 300 {
            match stream.next().await {
                Some(LlmEvent::ThinkingToken(chunk)) => {
                    lengths.push(chunk.chars().count());
                    text.push_str(&chunk);
                }
                _ => break,
            }
        }

        assert_eq!(lengths.len(), 300, "expected 300 thinking chunks");
        let min = *lengths.iter().min().unwrap();
        let max = *lengths.iter().max().unwrap();
        assert!(min < max, "chunk lengths should vary, got {lengths:?}");
        assert!(
            max >= 20,
            "expected at least one burst chunk, got {lengths:?}"
        );
        assert!(
            text.contains('\n'),
            "expected occasional line breaks in the thinking stream"
        );
        assert!(
            text.contains("\n\n"),
            "expected the occasional blank line in the thinking stream"
        );
    }

    #[tokio::test]
    async fn parallel_tool_results_echo_all_results() {
        let provider = TestProvider::new();
        let messages = vec![
            Message::user("parallel-stream"),
            Message::assistant("running tools"),
            Message::tool_call(
                "parallel-1",
                "bash",
                serde_json::json!({"command": "cmd-1"}),
            ),
            Message::tool_result("parallel-1", "result-1", false),
            Message::tool_call(
                "parallel-2",
                "bash",
                serde_json::json!({"command": "cmd-2"}),
            ),
            Message::tool_result("parallel-2", "result-2", false),
            Message::tool_call(
                "parallel-3",
                "bash",
                serde_json::json!({"command": "cmd-3"}),
            ),
            Message::tool_result("parallel-3", "result-3", false),
        ];

        let events: Vec<LlmEvent> = provider
            .stream_chat(messages, LlmRequestContext::default())
            .collect()
            .await;

        let text: String = events
            .iter()
            .filter_map(|e| match e {
                LlmEvent::Token { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();

        for expected in ["result-1", "result-2", "result-3"] {
            assert!(text.contains(expected), "missing {expected} in: {text}");
        }
    }
}
