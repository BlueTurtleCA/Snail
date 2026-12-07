# Dependency proposal: similar

**Date:** 2026-12-06
**Status:** Proposed
**Purpose:** Render tool-call `diff` content blocks (the ACP
`{type: "diff", path, oldText, newText}` blocks carried on `tool_call` /
`tool_call_update`) as real line-level diffs — changed lines with a few
context lines around each hunk — instead of printing the entire old file as
`-` lines and the entire new file as `+` lines.

## The problem

The ACP wire format for a diff block carries the **full** `oldText`/`newText`
(file contents before/after; `oldText` is null for new files) — it is not a
unified diff. Clients are expected to compute the visual diff themselves (that
is what Zed does). Snail currently renders both sides verbatim, so a one-line
edit to a 500-line file shows 500 `-` lines and 500 `+` lines.

## The crate

- **Name/version:** `similar` 3 (locked to 3.2.1)
- **License:** Apache-2.0 (compatible with Snail's MIT license)
- **MSRV:** 1.85 — exactly Snail's pinned `rust-version` (edition 2024)
- **Maintenance:** Armin Ronacher's crate, built for the `insta` snapshot
  testing library — the same job we need (old text vs. new text, line-level,
  with context). Implements Myers, Patience, Hunt and LCS diffs.

## Manifest entry

```toml
similar = "3"
```

Default features are `std` + `text`, which is everything Snail needs
(`TextDiff::from_lines`). The crate's other features (`bytes`, `unicode`,
`serde`, `inline`, ...) stay off.

**Transitive dependencies:** none at build time. `Cargo.lock` records `bstr`
as a *potential* dependency of similar's `std` feature (the `bstr?/std`
reference), but it is optional and never enabled — `cargo tree` confirms it is
not in the build graph. Net addition to the compiled dependency set: 1 crate.

## Why not the alternatives

- **Hand-rolled Myers/LCS:** diff is a small algorithm with a long tail of
  edge cases (mixed CRLF/LF, missing trailing newline, empty files, repeated
  lines, pathological inputs). The crate has years of testing via `insta`;
  hand-rolling moves that risk into Snail for zero dependency savings that
  matter (one crate, zero transitive deps).
- **Naive LCS dynamic programming:** O(N·M) memory; Snail's fs write cap is
  10 MB, so large agent-written files could blow that up. Myers is O(ND).
- **Common prefix/suffix trimming:** O(N) but misleading — one edit at the top
  and one at the bottom of a file would show the whole middle as "changed".
- **`git diff --no-index`:** external tool dependency, fragile on Windows;
  Snail must not need git installed to render a diff.

## Usage sketch

`src/ui/viewport.rs` (`push_tool_content_rows`) keeps the `diff: {path}`
header, then renders the diff via `TextDiff::configure().timeout(...)` +
`diff_lines(old_text.unwrap_or(""), new_text)`:

- changed lines as the existing red `-` / green `+` row kinds;
- up to 3 unchanged context lines around each hunk (plain body rows);
- a `...` row between hunks separated by a longer gap;
- a render cap (400 changed rows per diff block) with a truncation notice, so
  a huge write cannot flood the viewport;
- a 250 ms diff timeout: for pathological inputs the algorithm gives up and
  approximates instead of stalling the render loop (rows are rebuilt per
  frame).

`oldText: null` (new files) diffs against the empty string, so the whole file
renders as `+` lines, as before.