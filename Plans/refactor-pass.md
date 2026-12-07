# Plan: Refactor & performance pass

A review of the codebase (2026-02) focused on the files that have grown the
most: `src/ui/render.rs` (84 KB), `src/ui/app.rs` (80 KB),
`src/ui/viewport.rs` (57 KB), `src/ui/tui.rs` (53 KB), plus `src/acp/`. The
overall structure is sound — the pure-state / imperative split is clean, docs
are consistent, and test coverage is thorough — so this is a targeted pass,
not a rewrite. Two themes: make the render hot path cheap, and remove the
duplicated code the overlays and tool-body rendering accumulated.

## Background (why the hot path matters)

The TUI event loop draws a frame on every poll cycle (~12 fps): each frame
lays out the *entire* viewport — up to the 500-line limit — through
`Viewport::display_rows`. That pipeline re-runs pulldown-cmark for every
assistant/thought message and re-runs `TextDiff` for every expanded diff
block, per frame, even though only ~30 rows are visible. Streaming chunks
also pay two full layouts each (the scroll-offset bookkeeping calls
`row_count`, which is a full `display_rows`). On a long conversation this is
the difference between smooth scrolling and a UI that stalls; a pathological
diff can even block a frame for up to `DIFF_TIMEOUT` (250 ms) *per diff
block*.

## Performance work (in impact order)

### P1 — Cache the viewport layout

Cache `Viewport::display_rows` output keyed by a dirty-generation counter +
width; invalidate on push / append / update / collapse-toggle / markdown
toggle / line eviction. Streaming only ever mutates the last line, so a
cache hit makes the per-frame layout cost ~zero and fixes P3 for free.
Implementation notes:

- Keep the cache inside `Viewport` (`layout: Option<CachedLayout>` with
  `rows: Vec<DisplayRow>`, `width`, `live_ms` handling — the live thought
  timer changes only the header row, so either exclude `live_ms` from the
  cache key and re-stamp the header, or bust the cache when the open thought
  block is ticking; simplest correct option is to re-stamp one header row
  from the cached rows).
- `row_count` then reads the cached length instead of re-laying out.
- No behavioral change expected; the existing viewport unit tests should
  pass untouched.

### P2 — One layout per frame, shared by renderer and hit-test

`render_viewport` currently lays out three times: `viewport_geometry`
(one `display_rows`), then `sticky_header` calls `viewport_geometry` again
plus a direct `display_rows`. Mouse hit-testing (`collapsible_header_at`)
repeats the same work. With P1 in place this is mostly moot, but the
computation should still run once per frame and be threaded through,
mirroring the existing `screen_layout` pattern (shared by renderer and
hit-test).

### P3 — Cheap scroll-offset bookkeeping

`Viewport::push`, `append_text_to_last`, `update_tool_call`, and
`toggle_collapsed_at` each call `row_count` twice (old + new) to adjust the
scroll offset. P1 makes this cheap; if further work is wanted, track
per-line row counts so the delta only re-lays out the changed line.

### P4 — Minor hot-path cleanups

- `Viewport::push` drops evicted lines with `while len > limit { remove(0) }`
  — repeated O(n) memmoves. Use a single `drain(..overflow)` (or a
  `VecDeque`).
- `wrap_text` clones the remainder string on every iteration
  (`remaining = remaining[break_at..].trim_start().to_string()`) —
  quadratic on long lines. Operate on slices instead.
- Optionally skip the draw when nothing changed (the only unsolicited
  updates are the live thought timer and the git ticker). Lower priority —
  ratatui's buffer diffing already limits the damage.

## Refactoring work (code minimization)

### R1 — One modal renderer (`render.rs`, ~150 lines saved)

`render_prompt_overlay`, `render_config_selector`, and `render_help_overlay`
repeat the same boilerplate verbatim: the `width.clamp(12, 72)` /
`content_width` math, scroll-clamp + `visible` slice, centered modal `Rect`,
and the `Clear` + bordered `Block` + `Paragraph` stack. Extract
`render_modal(frame, title, border_color, lines, scroll) -> Rect` and have
the three overlays build their lines and hand off.

### R2 — Shared list-overlay key handling (`tui.rs`, ~60 lines saved)

`handle_prompt_key` and `handle_config_selector_key` (and partly
`handle_help_key`) repeat identical Esc / Ctrl+C / Enter / Up / Down / 1-9
arms. Extract a small list-overlay key dispatcher (nav + confirm/cancel
closures) so the two overlays cannot drift.

### R3 — Unify `model_action` / `reasoning_action` (`app.rs`)

Near-clones: same validate-against-advertised-options → error-with-available-list
→ open-selector flow. Parameterize by option id + display label; the
"the agent offers no … selection" messages collapse too.

### R4 — One wrapped-body helper (`viewport.rs`)

`tool_call_rows`, `push_tool_content_rows`, and `push_diff_line` all do
`wrap_text` → `format!("  {wrapped}")` → `DisplayRow::plain`. Extract
`push_wrapped_body(rows, line_idx, kind, text, body_width)`.

### R5 — Session-creation helper (`tui.rs`)

`run_tui` (startup) and `handle_slash`'s `NewSession` duplicate the
`session/new` match (success → set session + config options + line; error →
error line + banner). Extract one helper.

### R6 — Shared cursor logic (`app.rs`)

`PromptOverlay` and `ConfigSelector` duplicate the wrapping `move_up` /
`move_down` / `select_digit` logic. Small shared helper (or a tiny
`ListCursor` struct both hold).

### R7 — File splits (optional, last)

- `render.rs` → `src/ui/render/` module: `mod.rs` (layout + frame),
  `overlays.rs` (the three modals), `panels.rs` (plan panel / tab /
  terminal pane).
- `tui.rs`: extract the input-drain loop out of `run_tui` (~200 lines) into
  a `poll_events` helper.
- `app.rs` is fine as-is — the bulk is its test module.

## Suggested order

1. P1 + P2 together (one caching change kills both — biggest user-visible
   win on long conversations).
2. R1 (biggest line reduction).
3. P3, P4, R2–R6 as opportunistic cleanups.
4. R7 only if the remaining files still feel large after the above.

Each phase must keep CI green: `cargo fmt --check`, `cargo clippy --locked
--all-targets -- -D warnings`, `cargo test --locked`, `cargo build --locked
--release`.

## Status

- **P1 — done.** `Viewport` caches its `display_rows` output
  (`LayoutCache`, keyed by width; `live_ms` changes re-stamp only the open
  thought's header). Every row-changing mutation drops the cache via
  `invalidate`.
- **P2 — done.** `render_viewport` and `collapsible_header_at` share one
  `viewport_frame` pass (pad + visible rows + sticky header computed from a
  single `display_rows`).
- **P3 — done** (falls out of P1: `row_count` reads the cache).
- **P4 — done.** `push` evicts with a single `drain`; `wrap_text` walks
  slices instead of cloning (and its cut point no longer overshoots the
  width by one char).
- **R1 — done.** `render_modal` + `modal_geometry` absorb the shared modal
  boilerplate; the three overlays now only build their lines.
- **R2 — done.** `list_nav_key` / `ListNav` back both overlays' nav keys.
- **R3 — done.** `model_action` / `reasoning_action` unified into
  `config_action`; `SlashAction::SelectModel` / `SelectReasoning` merged
  into `SelectConfig(id, value)`. (Side effect: the "not advertised"
  report for `/reason` now reads "no reasoning level selection".)
- **R4 — done.** `push_wrapped_body` backs the tool-body, tool-output and
  diff-row pushers.
- **R5 — done.** `create_session` helper; `run_tui`'s now-unused `config`
  parameter removed.
- **R6 — done.** `wrapped_cursor` / `digit_index` shared by `PromptOverlay`
  and `ConfigSelector`.
- **R7 — skipped** (conditional): render.rs shed ~150 lines in R1 and the
  remaining files no longer feel oversized.
- CI gate green after the pass (`fmt --check`, `clippy -D warnings`,
  `cargo test`, release build). The user's in-flight `Git:` / `Model:`
  status-bar label changes were kept; their test expectations were updated
  to match.