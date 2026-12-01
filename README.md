# Snail

Snail is an ACP client written in Rust — BYOA like Terrapin, but to the terminal.

It speaks ACP (Agent Client Protocol) over stdio. The project is being built out
in stages (see `Plans/`): Plan 01 is the scaffold and packaging baseline; Plan 02 is the ACP transport (client facade, launcher, `snail acp ping`).

## Status

Plan 02 implements the ACP transport in `src/acp/`: the stdio client (`initialize`, sessions, prompt streams, cancellation) plus `snail acp ping` as a development tool. See `Plans/02-acp-stdio-transport.md` for the design and `AGENTS.md` for development commands.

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

## ACP dev tooling

`snail acp ping` launches the configured ACP server, runs the ACP `initialize` handshake,
prints the negotiated protocol version, agent info and capabilities, then shuts the server
down cleanly. It is the fastest way to prove the client against a real agent.

```sh
snail acp ping --server-command "terrapin --server http://localhost:8080"
```

The server command is read from `--server-command`, falling back to the
`SNAIL_ACP_SERVER_COMMAND` environment variable. stderr from the server is forwarded line-by-line
to the user's stderr so the agent's diagnostics stay visible.
