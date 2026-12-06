# AGENTS.md

Development notes for Snail. Everything below is the exact, CI-enforced workflow.

## Toolchain

- Rust (edition 2024). MSRV is pinned in `Cargo.toml` under `rust-version` (see
  `rust-version` in `Cargo.toml`) — keep CI green on that toolchain.
- Stable toolchain with `rustfmt` and `clippy` components.

## Layout

- `src/main.rs` 舒 binary entry point: parse args, dispatch to subcommands, and select interactive vs headless mode.
- `src/lib.rs` — crate root: re-exports and crate-level docs.
- `src/cli.rs` 舒 clap definitions: top-level `--print` / `--json` / `--workspace` / `--server-command` flags plus subcommands: `ui` (live), `run` / `queue` (placeholder, Plan 05) and `acp` (live).
- `src/acp/` — ACP transport: events, transport, client facade, launcher, fs/terminal handlers.
  - `src/acp/transport.rs` — line-delimited JSON-RPC over byte streams (framing, id correlation, timeouts, handlers).
  - `src/acp/client.rs` — the AcpClient facade (initialize / sessions / prompt / cancel / delete).
  - `src/acp/events.rs` — typed session/update events.
  - `src/acp/launcher.rs` — spawns and shuts down the agent subprocess (stderr logged to `~/.snail/agent.log`, graceful stop).
  - `src/acp/tools/mod.rs` — fs/terminal handler registry (Plan 03).
  - `src/acp/tools/registry.rs` — session → workspace table and path normalization.
  - `src/acp/tools/fs.rs` — `fs/read_text_file` / `fs/write_text_file` (workspace-confined, UTF-8, 10 MB cap, atomic writes).
  - `src/acp/tools/terminal.rs` — `terminal/create|output|wait_for_exit|kill|release` (rolling output buffer, session-scoped registry).
- `src/config.rs` 舒 resolved configuration: CLI flags > env vars (SNAIL_ACP_SERVER_COMMAND, SNAIL_WORKSPACE, SNAIL_CONFIG) > ~/.snail/config.toml > defaults ([server], [session], [ui], [jobs]).
- `src/headless.rs` 舒 --print / --json headless one-shot modes (stdout purity, NDJSON events, exit codes).
- `src/sessions.rs` 舒 the snail-side session log (`~/.snail/sessions.toml`): records session ids per workspace for `/resume` / `/forget`; prunes to 50 entries / 30 days on every write.
- `src/ui/` 舒 interactive ratatui UI (Plan 04): app (pure state machine), viewport, timeline, input, header, git (status-bar repo summary), render (widgets) and tui (event loop).
- `tests/` 舒 integration tests (transport framing/id correlation, fake-server round trip, fs/terminal handlers, config resolution, headless print/json, CLI, smoke).
- `tests/fixtures/` — the in-process fake ACP agent fixture and shared test helpers.
- `tests/smoke.rs` — real-Terrapin smoke test (gated on `SNAIL_SMOKE=1` + `SNAIL_ACP_SERVER_COMMAND`).
- `Plans/` — the roadmap; each plan is implemented before the next starts.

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

The real-Terrapin smoke test is not part of the default suite; run it with
`SNAIL_SMOKE=1 SNAIL_ACP_SERVER_COMMAND="<terrapin command>" cargo test --locked --test smoke -- --nocapture`.

## Rules

- `Cargo.lock` is committed — Snail is a binary, not a library.
- CI must stay green on macOS, Linux, and Windows (see `.github/workflows/ci.yml`).
- Do not add dependencies beyond what the current plan declares; the manifest is intentionally minimal (`clap`, `tokio`, `serde`, `serde_json`, `ratatui`, `crossterm`, `toml` live; any new third-party dependency needs a plan first).
