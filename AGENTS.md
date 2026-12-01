# AGENTS.md

Development notes for Snail. Everything below is the exact, CI-enforced workflow.

## Toolchain

- Rust (edition 2024). MSRV is pinned in `Cargo.toml` under `rust-version` (see
  `rust-version` in `Cargo.toml`) — keep CI green on that toolchain.
- Stable toolchain with `rustfmt` and `clippy` components.

## Layout

- `src/main.rs` — binary entry point: parse args, dispatch to subcommands.
- `src/lib.rs` — crate root: re-exports and crate-level docs.
- `src/cli.rs` — clap subcommand definitions (the four future subcommands: `ui`,
  `run`, `queue`, `acp`).
- `src/config.rs` — configuration placeholder (Plan 04).
- `tests/` — integration tests (placeholder for now).
- `Plans/` — the roadmap; each plan is implemented before the next starts.

## Commands (exact CI commands)

Run from the repository root:

```sh
cargo fmt --check
cargo clippy --locked -- -D warnings
cargo test --locked
cargo build --locked --release
```

To fix formatting: `cargo fmt`.
To regenerate docs: `cargo doc --no-deps`.

## Rules

- `Cargo.lock` is committed — Snail is a binary, not a library.
- CI must stay green on macOS, Linux, and Windows (see `.github/workflows/ci.yml`).
- Do not add dependencies beyond what the current plan declares; the manifest
  is intentionally minimal at Plan 01 (`clap` live; `tokio`, `serde`,
  `serde_json` declared for later plans).
