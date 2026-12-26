# freehand-rs

A full Rust rewrite of [microsoft/FreeHand](https://github.com/microsoft/FreeHand)
(v0.1.6, main `e8dfbed`, synced 2026-12-22), behavior-compatible with the Python original:
same CLI, TUI, web UI, MCP/ACP, session/auth/snapshot file formats
(interoperable with the original in the same `FREEHAND_HOME`).

- Single binary, ~16 MB; web assets embedded, no Python runtime needed
  (except the optional Copilot bridge, still an external Python subprocess).
- 454 tests; see [REWRITE.md](REWRITE.md) for the subsystem mapping,
  phase log, and known deviations.

## Architecture

See [ARCHITECTURE.md](ARCHITECTURE.md) for responsibilities, dependency directions,
stable contracts, and the checks that protect the extracted boundaries.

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
Integrated terminals run on ConPTY (PowerShell, or `$SHELL` when set); file locks,
process-tree stops and junction handling follow upstream's Windows support
(e0e19cf). ACP `session/new` currently accepts only an empty `mcpServers` list
on Windows; session MCP servers and the Copilot Python bridge are not ported to
Windows yet. Builds on Windows; cross builds verified:
`x86_64-unknown-linux-musl` (static), `x86_64-pc-windows-gnu`,
`aarch64-unknown-linux-musl`. Desktop (Electron shell) bundles the Rust binary
via `desktop/scripts/bundle-cli.js`.

## License

MIT, same as upstream. See [LICENSE](LICENSE).
