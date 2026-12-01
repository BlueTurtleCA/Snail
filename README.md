# Snail

Snail is an ACP client written in Rust — BYOA like Terrapin, but to the terminal.

It speaks ACP (Agent Client Protocol) over stdio. The project is being built out
in stages (see `Plans/`): Plan 01 is the scaffold and packaging baseline.

## Status

Early scaffolding. Subcommands are placeholders — see `Plans/01-scaffold-and-packaging.md`
for the roadmap and `AGENTS.md` for development commands.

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
