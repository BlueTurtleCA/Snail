# Dependency proposal: pulldown-cmark

**Date:** 2026-12-06
**Status:** Accepted (chosen over a hand-rolled parser during planning)
**Purpose:** Render assistant Markdown in the TUI viewport (bold, italics, inline
code, headings, fenced code blocks, lists, task lists, blockquotes, horizontal
rules, and GFM pipe tables) as styled spans instead of verbatim text.

## The crate

- **Name/version:** `pulldown-cmark` 0.13 (locked to 0.13.6)
- **License:** MIT (compatible with Snail's MIT license)
- **MSRV:** 1.71.1 — below Snail's pinned `rust-version = 1.85`
- **Maintenance:** the de-facto standard Rust CommonMark parser (by Raph Levien),
  heavily fuzzed, ~225M downloads.

## Manifest entry

```toml
pulldown-cmark = { version = "0.13", default-features = false }
```

`default-features = false` drops the crate's default `getopts` (only used by its
own CLI binary) and `html` features (HTML output support via
`pulldown-cmark-escape`; Snail renders styled spans, never HTML). The GFM
extensions we need — tables, strikethrough, task lists — are runtime
`Options::ENABLE_*` flags, not cargo features, so nothing extra is pulled in.

**Transitive dependencies:** pulldown-cmark needs `memchr`, `bitflags` and
`unicase`. `memchr` and `bitflags` were already in the lock (via ratatui), so
the net addition to `Cargo.lock` is pulldown-cmark + `unicase` — 2 crates.
`Cargo.lock` is updated accordingly.

## Why not hand-roll

A hand-rolled subset parser was the alternative (zero dependencies). It was
rejected because pipe tables and nested/block-quote emphasis edge cases are the
most bug-prone parts to get right, and a spec parser is exactly what
pulldown-cmark provides for a 3-crate footprint.

## Usage sketch

`src/ui/markdown.rs` pull-parses each assistant message with
`Options::ENABLE_TABLES | ENABLE_STRIKETHROUGH | ENABLE_TASKLISTS`, converts
events into a small block IR, and lays the IR out into styled `TextSpan` rows
for the viewport. `Ctrl+G` toggles between rendered and raw agent text.
