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

On Windows (native, no WSL2) build with the GNU toolchain
(`x86_64-pc-windows-gnu`) and run `freehand.exe`. `freehand acp` speaks ACP v1
over stdio so it can be added as a custom ACP agent (start command `freehand acp`).
The shell tool defaults to `cmd.exe /D /S /C`; set `shell` in config.json (or
`FREEHAND_SHELL`) to `bash` (Git Bash/MSYS2), `powershell` or `cmd` to override.
ACP `session/new`/`session/load` accept `mcpServers` on Windows: the broker listens
on loopback TCP (`tcp://127.0.0.1:<port>#<token>` in the binding marker) and the
client authenticates with a per-session bearer token; integrated terminals and the
Copilot Python bridge are not ported to Windows yet. Builds on Windows; cross builds verified:
`x86_64-unknown-linux-musl` (static), `x86_64-pc-windows-gnu`,
`aarch64-unknown-linux-musl`. Desktop (Electron shell) bundles the Rust binary
via `desktop/scripts/bundle-cli.sh`.

## License

MIT, same as upstream. See [LICENSE](LICENSE).
