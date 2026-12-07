# Feature proposal: steering and message queue

**Date:** 2026-12-20
**Status:** Implemented (step 1 — queue — and step 2 — steering; the Terrapin
side landed as `Terrapin/Plans/07-steering.md`, see
`terrapin-steering.md`)
**Purpose:** Let the user "steer" a running turn by injecting a message at the
next possible moment, and "queue" messages that are delivered automatically once
the agent finishes the current turn(s).

## Problem

Until now, submitting while a turn is in flight was a no-op (`handle_submit` in
`src/ui/tui.rs` returned early "so the text stays in the box"). The user had to
watch the turn finish, then press Enter again — or cancel the turn to redirect
it. Both interactions are common with long agentic turns.

## Protocol reality (ACP v1)

- ACP v1 allows **one `session/prompt` per session at a time**; the client sends
  the next prompt only after the previous turn responds (`StopReason`).
- There is **no core mid-turn delivery channel**. Mid-turn steering exists as an
  emerging extension (used by `claude-agent-acp`):
  1. The agent advertises support at the **top-level `_meta.steering`** of the
     `initialize` result (a sibling of `agentCapabilities`):
     `{ "_meta": { "steering": { "supported": true } } }`.
  2. The client sends a **`_session/steering`** request with
     `{ sessionId, prompt }` while a turn is running.
  3. The agent replies with an `outcome`:
     - `injected` — the message joined the running turn (delivered between tool
       calls / at the next model step);
     - `startedNewTurn` — the turn had already settled; the agent started a new
       detached turn with the message;
     - `promptRequired` — the turn had settled and the agent explicitly opted
       into host-owned delivery: the message was **not** consumed and must be
       re-sent as an ordinary `session/prompt`.

So: **queueing is pure client-side logic** (always available), **steering is
capability-gated** (only when the agent advertises it).

## Design

### UX

- While `app.turning`, **Enter** enqueues the input buffer instead of doing
  nothing. This is the safe, spec-compliant default for every agent.
- **Ctrl+Enter** steers: attempts `_session/steering` when the agent advertised
  support; otherwise it behaves like Enter (queue). No new slash commands.
  *(step 2)*
- The queue is visible: the status bar shows `[queued N]` while N > 0, and each
  queued message is echoed in the viewport immediately (as a user line) so what
  will be sent is never a surprise.
- Turn-end auto-delivery: when a turn ends with a terminal `StopReason`, the
  front of the queue is sent automatically as the next prompt (same `begin_turn`,
  session-log `touch`, and plan-prefix handling as a manual submit; the message
  is not echoed twice — it was echoed when queued).
- `Ctrl+Q` clears the queue (with a system line confirming how many were
  dropped). The queue survives Esc/Ctrl+C cancel (see Edge cases).

### State (`src/ui/app.rs`)

- `queue: VecDeque<String>` plus a `turn_completed` flag (set only when a turn
  ended with a stop reason other than `cancelled`; cleared by errors, cancels
  and new turns) — kept in `App` so the state machine stays pure and
  unit-testable.
- Methods: `queue_message`, `queued_len`, `clear_queue`,
  `take_queued_after_turn`.
- `reset_conversation()` clears the queue (`/new`, `/resume`, `/forget` of the
  current session).

### Client (`src/acp/client.rs`) — step 2 only

- `InitializeResult` gains `steering_supported: bool`, parsed from the
  top-level `_meta.steering.supported` of the `initialize` response.
- New method:

  ```rust
  pub enum SteeringOutcome { Injected, StartedNewTurn, PromptRequired }

  pub async fn steer_session(
      &self,
      session_id: &str,
      text: &str,
  ) -> Result<SteeringOutcome, TransportError>;
  ```

  implemented with the existing `send_request_and_wait` against
  `_session/steering`. Prompt payload format: snail currently sends
  `session/prompt` with `prompt` as a plain string (not `ContentBlock[]`); the
  steering request mirrors that same format for consistency. **Open question:**
  the extension examples use `ContentBlock[]`; confirm what Terrapin (the
  target agent) expects and normalize both methods together if needed.

### TUI wiring (`src/ui/tui.rs`)

- `handle_submit`: the "no-op while turning" early return became a queue; a new
  Ctrl+Enter arm steers (step 2); Ctrl+Q clears the queue.
- The send logic (`note_user_message` → `begin_turn` → plan-mode switch →
  `client.prompt` → session-log `touch`) is factored into `start_prompt`,
  shared by manual submits and queued auto-sends.
- Turn-end hook: the main loop already tracks `was_turning` (for the git
  ticker); on a `turning → idle` transition it pops the queue (when the turn
  completed) and starts the next prompt through the same slash/prompt paths a
  manual submit uses.
- Steering result handling (step 2):
  - `Injected` → echo the user line with a `steered` marker; the running stream
    keeps delivering the agent's adapted output (no new stream).
  - `StartedNewTurn` → recommend re-prompting client-side so snail owns the
    turn and can cancel/stop it.
  - `PromptRequired` → push the message back onto the queue (host-owned
    delivery at turn end).
  - Transport error → fall back to queueing with a system line.

### Edge cases

- **Cancel (Esc / Ctrl+C):** queued messages survive but are *not* auto-sent
  after a `cancelled` stop reason (a user cancel means "stop", not "continue
  with the next thing"). They stay in the queue; the status bar keeps showing
  `[queued N]` and the user presses Enter to send or Ctrl+Q to drop.
- **Turn `Error`:** queue is retained, not auto-sent (don't stack prompts on a
  failing session); same manual escape hatch.
- **`/new`, `/resume`, `/forget <current>`:** queue cleared (messages belonged
  to the old session).
- **Slash commands in the queue:** delivered through the same `parse_slash`
  path as manual submits, so `/plan …` queued messages still drive the tool
  sandbox, and `/exit-plan` (bare) still works locally.
- **Plan mode:** unchanged semantics — the per-prompt sandbox switch already
  keys off the prompt text (`App::is_plan_prompt`), which the queued-send path
  reuses.
- **Headless mode:** out of scope (one-shot by definition).

## Tests

- Unit (`src/ui/app.rs`): queue push/pop/clear, reset clears the queue,
  `take_queued_after_turn` gating (stop reason vs `cancelled` vs error).
- Integration (step 2, `tests/fixtures` fake agent): advertise `_meta.steering`,
  handle `_session/steering` with configurable outcomes; cover
  steer → `injected`, steer → `promptRequired` → re-queue → auto-send, and
  cancel-keeps-queue.
- CI: unchanged command set (`cargo fmt --check`, `clippy -D warnings`,
  `cargo test`, release build) on all three platforms.

## Rollout

1. **Queue-only (Enter while turning)** — works with every agent, no capability
   gate; this alone delivers the "next message after the turn" behavior.
   *Implemented.*
2. **Steering behind `_meta.steering` detection** (Ctrl+Enter) — activates
   automatically for agents that implement the extension; everyone else keeps
   the queue path. *Implemented* (client) against Terrapin's
   `_session/steering` extension. Deviations from the sketch above: an
   unknown `outcome` value is read as `PromptRequired` (safe fallback);
   `StartedNewTurn` is re-sent as an ordinary prompt so snail owns the turn
   (the agent-side prompt supersedes any in-flight turn); steering requests
   time out after 10 s and fall back to the queue when snail believes a turn
   is still in flight.

## Non-goals

- Editing/reordering queued messages (v1: FIFO + clear-all).
- Persisting the queue across restarts.
- ACP v2 `prompt-lifecycle` semantics (snail speaks protocol version 1).