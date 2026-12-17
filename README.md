# Vértice — Nuuvia VPN components

Vértice-owned source for the virtual LAN integration with Nuuvia's mesh/relay.
This repository holds only the pieces maintained by Vértice; the upstream Nuuvia
GUI/CLI/helper stay in [`cesarzxk/nuuvia-vpn`](https://github.com/cesarzxk/nuuvia-vpn).

## Crates

- **`crates/nuvia-agent`** — headless Rust agent started by the Vértice desktop
  app (`desktop/vpn/agent.js`). Speaks JSON lines over stdio and joins/creates
  Nuuvia mesh rooms through `nuvia-core`/`nuvia-protocol`. Binary names shipped in
  the app: `nuvia-agent` (Linux) and `Vertice Agent.exe` (Windows).
- **`crates/vertice-helper`** — privileged TAP helper owned by Vértice: loopback
  port `4648`, adapter `vertice0`, service `vertice-helper`, state at
  `/etc/vertice/helper.json` / `C:\ProgramData\Vertice\helper.json`. It is
  independent from Nuuvia's `nuvia-helper` (port `4647`, adapter `nuvia0`).
- **`crates/vertice-session`** — Windows `Vertice Session.exe` Job Object helper
  that terminates the agent/audio helpers when the desktop app exits.

## Nuuvia dependency

The crates depend on `nuvia-core` and `nuvia-protocol` from
`https://github.com/cesarzxk/nuuvia-vpn`, pinned in `Cargo.toml` to the
`vertice-support` commit:

```text
86f51461adf9e6cf99345a42b82d852856939688
```

That branch adds generic core support used by Vértice: `nuvia_core::apps`,
`TapHub::unregister`, configurable TAP/firewall rule prefix and `NUVIA_MESH_BASE`.
Connections still use the same Nuuvia rendezvous/relay protocol and server; the
relay can be overridden with `VERTICE_VPN_RELAY` / `NUVIA_SERVER_URL` and
`VERTICE_VPN_UDP` / `NUVIA_SERVER_UDP`.

## Building

Requirements: Rust 1.85+, `rustup`; for Linux static builds, `musl-gcc` (x64) and
Docker for arm64 cross-compilation; for Windows, `x86_64-w64-mingw32-gcc`.

```bash
# Linux x64/arm64 (static musl)
scripts/build-binaries.sh linux-x64
scripts/build-binaries.sh linux-arm64

# Windows x64
scripts/build-binaries.sh windows-x64

# Everything
scripts/build-binaries.sh all
```

Outputs are written under `dist/`:

```text
dist/linux/x64/{nuvia-agent,vertice-helper}
dist/linux/arm64/{nuvia-agent,vertice-helper}
dist/win32/{Vertice Agent.exe,vertice-helper.exe,Vertice Session.exe}
```

Copy them into the Vértice repository layout
(`desktop/vpn/bin/linux/{x64,arm64}/` and `desktop/vpn/bin/win32/`) and run
`pnpm check` / `pnpm test:desktop` there. Installation scripts, service units,
TAP driver and packaging live in the Vértice repository under `desktop/vpn/` and
`build/`.

## License

MIT — see [LICENSE](LICENSE). Portions derive from Nuuvia (`MIT`), Copyright (c)
2026 Nuuvia contributors.
