# AGENTS.md

Development notes for Snail. Everything below is the exact, CI-enforced workflow.

## Toolchain

- Rust (edition 2024). MSRV is pinned in `Cargo.toml` under `rust-version` —
  keep CI green on that toolchain.
- Stable toolchain with `rustfmt` and `clippy` components.

## Layout

- `src/main.rs` — binary entry point: parse args, dispatch to subcommands, and select interactive vs headless mode.
- `src/lib.rs` — crate root: re-exports and crate-level docs.
- `src/cli.rs` — clap definitions: top-level `--print` / `--json` / `--workspace` / `--server-command` flags plus subcommands: `ui` (live), `run` / `queue` (not-implemented placeholders), `acp` (live) and `mcp-bridge` (the stdio↔TCP MCP tunnel the agent launches; see `src/mcp/`).
- `src/acp/` — ACP transport: events, transport, client facade, launcher, fs/terminal handlers.
  - `src/acp/transport.rs` — line-delimited JSON-RPC over byte streams (framing, id correlation, timeouts, handlers).
  - `src/acp/client.rs` — the AcpClient facade (initialize / sessions / prompt / cancel / delete; `session/load` drains the agent's replayed history for `/resume`; parses the agent's `configOptions` — the model / reasoning selectors — and switches them via `session/set_config_option`).
  - `src/acp/events.rs` — typed session/update events (message/thought chunks, tool calls, the agent's `plan` working-plan entries, usage, compaction).
  - `src/acp/launcher.rs` — spawns and shuts down the agent subprocess (stderr logged to `~/.snail/agent.log`, graceful stop).
  - `src/acp/tools/mod.rs` — fs/terminal handler registry.
  - `src/acp/tools/registry.rs` — session → workspace table and path normalization.
  - `src/acp/tools/policy.rs` — plan-mode sandbox policy (read-only: writes and terminal commands rejected).
  - `src/acp/tools/fs.rs` — `fs/read_text_file` / `fs/write_text_file` (reads workspace-confined, writes unconfined; UTF-8, 10 MB cap, atomic writes).
  - `src/acp/tools/terminal.rs` — `terminal/create|output|wait_for_exit|kill|release` (rolling output buffer, session-scoped registry).
- `src/config.rs` — resolved configuration: CLI flags > env vars (SNAIL_ACP_SERVER_COMMAND, SNAIL_WORKSPACE, SNAIL_CONFIG) > ~/.snail/config.toml > defaults ([server], [session], [ui], [jobs]).
- `src/headless.rs` — --print / --json headless one-shot modes (stdout purity, NDJSON events, exit codes).
- `src/mcp/` — the MCP server offered to agents via `session/new`'s `mcpServers`
  (see `Plans/mcp-prompt-server.md`): `server.rs` (line-delimited JSON-RPC over
  loopback TCP + the endpoint listener), `tools.rs` (the `user_prompt` /
  `multiple_choice` tools and the prompt hub), `bridge.rs` (the stdio↔TCP
  tunnel the agent launches).
- `src/sessions.rs` — the snail-side session log (`~/.snail/sessions.toml`): records session ids per workspace for `/resume` / `/forget`; prunes to 50 entries / 30 days on every write. `/resume` and `/forget` share one resumable view: sessions with a recorded prompt, minus the current one.
- `src/ui/` — interactive ratatui UI: app (pure state machine; includes the MCP `PromptOverlay` state, the model/reasoning `ConfigSelector` (`/model`, `/reason`), the agent's working plan and the plan-mode flag), viewport, timeline, input, markdown (assistant Markdown → styled span rows via pulldown-cmark; `Ctrl+G` toggles raw/rendered), header, git (status-bar repo summary), animation (startup snail), paste (paste-burst coalescing), guard (terminal raw-mode guard), render (widgets; includes the prompt modal, the config-selector modal, the `/help` popup and the docked plan panel shown while the agent has an active plan; the status bar shows the model / reasoning labels left of the git summary) and tui (event loop; mirrors the MCP prompt hub into overlays and routes keys to them).
- `tests/` — integration tests (transport framing/id correlation, fake-server round trip, fs/terminal handlers, config resolution, headless print/json, CLI, git status, smoke).
- `tests/fixtures/` — the in-process fake ACP agent fixture and shared test helpers.
- `tests/smoke.rs` — real-Terrapin smoke test (gated on `SNAIL_SMOKE=1` + `SNAIL_ACP_SERVER_COMMAND`).

## Commands (exact CI commands)

Run from the repository root:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```

To fix formatting: `cargo fmt`.
To regenerate docs: `cargo doc --no-deps`.

CI (`.github/workflows/ci.yml`) runs these on macOS, Linux and Windows, plus an
MSRV job that builds on the pinned toolchain.

The real-Terrapin smoke test is not part of the default suite; run it with
`SNAIL_SMOKE=1 SNAIL_ACP_SERVER_COMMAND="<terrapin command>" cargo test --locked --test smoke -- --nocapture`.

## Rules

- `Cargo.lock` is committed — Snail is a binary, not a library.
- CI must stay green on macOS, Linux, and Windows (see `.github/workflows/ci.yml`).
- The manifest is intentionally minimal (`clap`, `tokio`, `serde`, `serde_json`, `ratatui`, `crossterm`, `toml`, `pulldown-cmark` live); do not add third-party dependencies without careful consideration and making 100% sure that the user realizes you are adding the dependency and has given full authorization to do so.