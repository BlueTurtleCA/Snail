# Snail

Snail is an ACP client written in Rust — BYOA like Terrapin, but to the terminal.

It speaks ACP (Agent Client Protocol) over stdio. The project is being built out
in stages (see `Plans/`): Plan 01 is the scaffold and packaging baseline; Plan 02 is the ACP transport (client facade, launcher, `snail acp ping`); Plan 03 is the client-side fs and terminal handlers (workspace-confined); Plan 04 is the interactive TUI (`snail`) with headless `--print` / `--json` modes.

## Status

Plan 04 adds the interactive terminal UI (`src/ui/`) and the headless one-shot modes (`--print`, `--json`); Plan 03 implements the ACP transport and the fs/terminal handlers in `src/acp/`: the stdio client (`initialize`, sessions, prompt streams, cancellation), `snail acp ping` as a development tool, and the server-initiated `fs/read_text_file` / `fs/write_text_file` / `terminal/create` / `terminal/output` / `terminal/wait_for_exit` / `terminal/kill` / `terminal/release` requests. File and process access is mediated by the client, confined to the session's workspace root. See `Plans/03-client-tools.md` for the design and `AGENTS.md` for development commands.

## Install

From source (no prebuilt binaries yet):

```sh
cargo install --locked --path .
```

This builds and installs the `snail` binary into `~/.cargo/bin`.

## Develop

Requires a stable Rust toolchain (edition 2024, MSRV 1.85 — see `rust-version` in `Cargo.toml`).

```sh
cargo build                # build
cargo test --locked        # run the test suite
cargo fmt --check          # formatting check (run `cargo fmt` to fix)
cargo clippy --locked -- -D warnings   # lint
cargo doc --no-deps        # build docs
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
- In the TUI: Enter submits, Shift+Enter inserts a newline, Esc/Ctrl+C cancels
  the turn (or quits when idle), Tab toggles thoughts, PageUp/PageDown scroll,
  and `/help` / `/status` / `/quit` / `/new` / `/resume [id]` / `/forget <id|all>` manage the session. Sessions are logged in `~/.snail/sessions.toml` (capped at 50 entries / 30 days, pruned on every write); a session becomes resumable once it has a prompt — `/resume` lists the workspace's resumable sessions (the current one is excluded, since resuming it is a no-op) — and resuming replays the agent's stored history into the viewport when the agent supports `loadSession`. `/forget` drops entries from that same list; `/forget all` clears the log for the current workspace.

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
tool_timeline_limit = 20
startup_animation = true          # the snail slinking across the screen on launch
startup_animation_ms = 2000       # total animation length (the startup work runs during it)

[jobs]
concurrency = 1                   # placeholder; the job queue lands in Plan 05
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
