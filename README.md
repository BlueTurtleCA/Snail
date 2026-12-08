<p align="center">
  <img src="assets/snail.jpg" width="256" alt="Snail">
</p>

# Snail

Snail is an ACP client written in Rust — BYOA like Terrapin, but to the terminal.

It speaks ACP (Agent Client Protocol) over stdio and works with any
ACP-compliant agent — Terrapin, for example. The agent brings its own model,
tools and session storage; Snail provides the terminal experience: an
interactive TUI, headless one-shot modes, and client-side file/process access
confined to the workspace.

## Features

- **Interactive TUI** (ratatui): streaming chat with user/assistant/thought
  blocks, collapsible thinking, a tool-call timeline, mouse scrolling, and a
  live git summary in the status bar.
- **Headless modes**: `--print` streams the answer to stdout; `--json` emits
  one NDJSON event per session update.
- **Client-side tools**: `fs/read_text_file`, `fs/write_text_file` and the
  `terminal/*` requests are served by Snail, confined to the session's
  workspace root.
- **Plan mode**: a `/plan` prompt runs that turn in a read-only sandbox —
  file writes and terminal commands are rejected.
- **Sessions**: a Snail-side log (`~/.snail/sessions.toml`) makes past
  sessions resumable (`/resume`, replaying the agent's stored history when
  the agent supports `loadSession`) and forgettable (`/forget`).

## Install

From source (no prebuilt binaries yet):

```sh
cargo install --locked --path .
```

This builds and installs the `snail` binary into `~/.cargo/bin`.

## Develop

Requires a stable Rust toolchain (edition 2024, MSRV 1.85 — see `rust-version` in `Cargo.toml`).

```sh
cargo build                                          # build
cargo test --locked                                  # run the test suite
cargo fmt --check                                    # formatting check (run `cargo fmt` to fix)
cargo clippy --locked --all-targets -- -D warnings   # lint
cargo doc --no-deps                                  # build docs
```

See `AGENTS.md` for the exact commands CI runs.

## Interactive and headless modes

`snail` opens an interactive terminal UI (ratatui) on a TTY. When stdout is
not a TTY it falls back to `--print` and reads the prompt from stdin. `snail ui`
forces the TUI and errors out on non-TTY stdout.

```sh
snail                                  # TUI on a TTY; stdin -> --print otherwise
snail --print "fix the failing test"   # one-shot: stream the answer to stdout
snail --json  "fix the failing test"   # one-shot: one NDJSON event per update
snail ui                               # explicit TUI (errors if stdout is not a TTY)
```

- `--print` streams the assistant text to stdout. Exit 0 on `end_turn`, 1 on
  cancelled/error, 2 on setup errors.
- `--json` emits one NDJSON object per session update (message chunks, tool
  calls, usage) followed by a final `{"type":"stop","stopReason":...}` line.

### TUI keys and commands

- **Keys**: Enter submits, Shift+Enter inserts a newline, Esc/Ctrl+C cancels
  the turn (or quits when idle), Tab toggles thinking blocks, the mouse wheel
  and PageUp/PageDown scroll, Ctrl+Home/End jump, Ctrl+P cycles plan mode,
  and clicking a block's chevron expands/collapses it.
- **Plan mode**: start a prompt with `/plan` to run that turn in a read-only
  sandbox (file writes and terminal commands are rejected); `/exit-plan`
  turns plan mode off.
- **Commands**: `/help`, `/status`, `/quit` (or `/exit`), `/new`,
  `/resume [id]`, `/forget <id|all>`.
- **Sessions**: sessions are logged in `~/.snail/sessions.toml` (capped at 50
  entries / 30 days, pruned on every write). A session becomes resumable once
  it has a prompt; `/resume` lists the workspace's resumable sessions (the
  current one is excluded, since resuming it is a no-op) and replays the
  agent's stored history into the viewport when the agent supports
  `loadSession`. `/forget` drops entries from that same list; `/forget all`
  clears the log for the current workspace.

## Configuration

Configuration lives in `~/.snail/config.toml` (or the file named by
`SNAIL_CONFIG`). Precedence: CLI flags > env vars > config file > defaults.

```toml
[server]
command = "terrapin"
args = ["--server", "http://localhost:8080"]

[session]
workspace = "/path/to/project"   # default: the current directory

[ui]
echo_thoughts = true
thoughts_collapsed = true        # thinking blocks start collapsed
tool_timeline_limit = 20
startup_animation = true         # the snail slinking across the screen on launch
startup_animation_ms = 2000      # total animation length (the startup work runs during it)

[jobs]
concurrency = 1                 # reserved; the job queue is not implemented yet
```

Env vars: `SNAIL_ACP_SERVER_COMMAND` (server command line; the same value
the top-level `--server-command` flag overrides), `SNAIL_WORKSPACE`
(workspace), and `SNAIL_CONFIG` (config file path override, used by tests).

## ACP dev tooling

`snail acp ping` launches the configured ACP server, runs the ACP `initialize` handshake,
prints the negotiated protocol version, agent info and capabilities, then shuts the server
down cleanly. It is the fastest way to prove the client against a real agent.

```sh
snail acp ping --server-command "terrapin --server http://localhost:8080"
```

The server command is read from `--server-command`, falling back to the
`SNAIL_ACP_SERVER_COMMAND` environment variable. stderr from the server is appended line-by-line to a log file (~/.snail/agent.log) so the
agent's diagnostics never corrupt the alternate-screen TUI.

## Smoke test (real Terrapin)

The end-to-end smoke test lives in `tests/smoke.rs` and is **not** run by default: it
requires both `SNAIL_SMOKE=1` and a reachable ACP agent, via the same var `snail acp ping`
uses:

```sh
SNAIL_SMOKE=1 SNAIL_ACP_SERVER_COMMAND="terrapin" cargo test --locked --test smoke -- --nocapture
```

It drives a real Terrapin through the default wiring (real fs/terminal handlers, wrapped in
counters), asks the agent to write a file, run a command and read the file back, and asserts
the calls went through the client. The test fails loudly if the agent falls back to its own
local tools or if the model server is unreachable.

## License

MIT — see [LICENSE](LICENSE).