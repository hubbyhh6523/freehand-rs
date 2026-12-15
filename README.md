# freehand-rs

A full Rust rewrite of [microsoft/FreeHand](https://github.com/microsoft/FreeHand)
(v0.1.5, main `a5e3ebe`), behavior-compatible with the Python original:
same CLI, TUI, web UI, MCP/ACP, session/auth/snapshot file formats
(interoperable with the original in the same `FREEHAND_HOME`).

- Single binary, ~16 MB; web assets embedded, no Python runtime needed
  (except the optional Copilot bridge, still an external Python subprocess).
- 454 tests; see [REWRITE.md](REWRITE.md) for the subsystem mapping,
  phase log, and known deviations.

## Build

```bash
cargo build --release
./target/release/freehand --help
```

Cross builds verified: `x86_64-unknown-linux-musl` (static),
`x86_64-pc-windows-gnu`, `aarch64-unknown-linux-musl`.
Desktop (Electron shell) bundles the Rust binary via
`desktop/scripts/bundle-cli.sh`.

## License

MIT, same as upstream. See [LICENSE](LICENSE).
