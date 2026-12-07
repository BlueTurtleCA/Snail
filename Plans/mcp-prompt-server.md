# Plan: Snail-hosted MCP prompt server

Snail exposes an MCP server to its ACP agent, registered via `mcpServers` on
`session/new` (the same pattern Android Studio and Xcode use to hand IDE tools
to agents). The server exposes two human-in-the-loop tools, each with a
dedicated UI overlay in the Snail TUI:

| Tool | Params | Result |
| --- | --- | --- |
| `user_prompt` | `{ prompt: string }` | `{ content: [{ type: "text", text }] }` |
| `multiple_choice` | `{ question: string, options: string[], allow_freeform?: bool }` | `{ selected: string }` or `{ text: string }` (freeform) |

## Background (ACP spec)

- `session/new` (and `session/load` / `session/resume`) accept an `mcpServers`
  list; the agent connects to each and may use the tools. `initialize` only
  exchanges capabilities — the agent advertises `mcpCapabilities.http` /
  `mcpCapabilities.sse` there if it supports non-stdio transports.
- All agents MUST support the stdio MCP transport; HTTP/SSE is optional.
- Spec quote: "Clients MAY use this ability to provide tools directly to the
  underlying language model by including their own MCP server."

## Architecture

Snail hosts a small MCP server **in-process** and advertises it to the agent:

- **Transport (default)**: register a stdio MCP entry pointing at Snail
  re-invoked as a dumb tunnel:
  `{ name: "snail", command: std::env::current_exe(), args: ["mcp-bridge", "--port", <p>, "--token", <t>] }`.
  The bridge just shuttles bytes between its stdio and a localhost TCP port.
  The real MCP server is a line-delimited JSON-RPC dispatcher on
  `127.0.0.1:<ephemeral>` — same framing as `src/acp/transport.rs` (MCP stdio
  is newline-delimited JSON-RPC 2.0 too). Per-session token + loopback bind
  keep other local processes out. Bridge stdout carries only tunneled MCP
  traffic; diagnostics go to stderr.
- **Fast path (optional)**: if the agent advertises `mcpCapabilities.http`,
  register the HTTP endpoint directly and skip the subprocess. Whether Terrapin
  advertises this gets checked in the real-agent smoke test; the stdio tunnel
  is the always-works default either way.
- **Flow**: agent calls a tool → in-process MCP handler parks on a `oneshot` →
  TUI shows the prompt overlay → user answers (or cancels) → handler returns
  the MCP result. Agent-side cancellation (`notifications/cancelled`,
  `session/cancel`) dismisses the overlay.
- **No new dependencies**: `tokio` (full) already provides TCP, channels, and
  timers; framing code is reused from `acp/transport.rs`.

## Phases

### Phase 1 — `src/mcp/` (server core)

- `src/mcp/server.rs`: line-delimited JSON-RPC server over tokio TCP —
  `initialize`, `notifications/initialized`, `tools/list`, `tools/call`,
  `notifications/cancelled`; JSON-RPC errors for unknown methods; token check
  on connect.
- `src/mcp/tools.rs`: typed tool definitions, JSON schemas, param validation,
  result shapes; a `PromptRequest` queue (one prompt at a time; concurrent
  calls rejected) exposed to the TUI via channel/`oneshot`.
- `src/mcp/bridge.rs`: the `mcp-bridge` subcommand — a small stdio↔TCP tunnel.

### Phase 2 — wire into sessions

- `src/acp/client.rs`: extend `new_session` (and `load` / `resume` so
  reconnections re-register) to send `mcpServers` with the snail entry.
- `src/main.rs` / `src/ui/tui.rs`: start the MCP listener before session
  creation. UI mode only — headless `--print` / `--json` skip registration
  (there is no UI to answer prompts).
- Config: `[mcp] enabled = true` in `~/.snail/config.toml` (default on),
  respecting the existing precedence order (CLI > env > file > defaults).

### Phase 3 — TUI prompt overlays

- `src/ui/app.rs` (pure state): a `PromptOverlay` enum —
  `None | UserPrompt { question, input } | ChoicePrompt { question, options, cursor, freeform_active, input }`.
  - Choices navigate with ↑/↓ (and digits 1–9); Enter confirms.
  - "✏️ Other…" (when `allow_freeform`) flips to a freeform line reusing the
    existing `InputArea` buffer.
  - Esc cancels.
- `src/ui/render.rs`: modal overlay drawn above the viewport; the user's
  answer is echoed into the conversation (viewport user line).
- `src/ui/tui.rs`: drain the MCP prompt channel, route key events to the
  overlay while active (blocking normal chat input), resolve the `oneshot`.

### Phase 4 — robustness

- ~~Configurable prompt timeout~~ — decided **against**: prompts never time
  out client-side. A prompt lives until the user answers, the agent sends
  `notifications/cancelled` (or `session/cancel` kills the turn, closing the
  bridge), or Snail quits. The hub already resolves the call on cancel/EOF.
- Cancel on `session/cancel` / MCP `notifications/cancelled` (done in Phase 1).
- Clean shutdown of listener + bridge subprocess on quit (listener shutdown
  done in Phase 2; agent-side bridge teardown is the agent's business).
- Plan mode: prompt tools are read-only interactions, so they stay allowed
  (the MCP server is outside the ACP tool policy — verified in Phase 5).

### Phase 5 — tests & docs

- `tests/mcp.rs`: in-process duplex fake MCP client — handshake, `tools/list`
  schema shape, `tools/call` for both tools resolved via the channel, unknown
  method error, cancellation, token rejection; bridge tunnel round-trip.
- Fixture test: the fake ACP agent asserts `session/new` carries the
  `mcpServers` entry.
- Pure unit tests for overlay state transitions in `src/ui/app.rs`.
- Update `AGENTS.md` layout section.
- Full CI gate: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D
  warnings`, `cargo test --locked`, `cargo build --locked --release`.

## Open questions (defaults chosen if unanswered)

1. Tool names — `user_prompt` / `multiple_choice` (default), or e.g.
   `ask_user` / `ask_choice`? → **chosen: `user_prompt` / `multiple_choice`.**
2. Headless modes — skip registering the MCP server entirely (default), or
   register and auto-reject calls? → **chosen: skip entirely.**
3. `multiple_choice` freeform — per-call `allow_freeform` flag (default) vs
   always-on. → **chosen: per-call flag, default `true`.**

## Status

- **Phase 1 — done.** `src/mcp/` (server core, tools + hub, bridge) with 24
  unit tests.
- **Phase 2 — done.** `mcp-bridge` subcommand, `set_mcp_servers` on
  `AcpClient` (advertised on `session/new` and `session/load`), endpoint
  startup in UI mode, `[mcp] enabled` config.
- **Phase 3 — done.** `PromptOverlay` (pure state in `app.rs`), modal in
  `render.rs`, hub mirroring + key routing in `tui.rs`. Note: the overlay is
  a struct (`{ id, request, input, cursor, freeform_active }`) rather than an
  enum — equivalent state, fewer match arms.
- **Phase 4 — decided** (see above): no client-side timeout.
- **Phase 5 — pending.** Most of the test coverage already landed with Phases
  1–3; remaining: the real-terrapin smoke check of the full loop.