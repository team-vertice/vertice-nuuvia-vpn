#!/usr/bin/env bash
# Builds the Vértice-owned Nuuvia VPN binaries for the desktop app.
#
# Usage:
#   scripts/build-binaries.sh linux-x64
#   scripts/build-binaries.sh linux-arm64   # needs Docker for the musl cross build
#   scripts/build-binaries.sh windows-x64   # needs x86_64-w64-mingw32-gcc
#   scripts/build-binaries.sh all
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

build_linux() {
  local arch="$1" target="$2"
  if [ "$arch" = "x64" ]; then
    cargo build --release --locked --target "$target" -p nuvia-agent -p vertice-helper
    local out="target/$target/release"
  else
    command -v docker >/dev/null 2>&1 || {
      echo "Docker is required to cross-build linux/$arch" >&2
      exit 1
    }
    local cache="${CARGO_TARGET_DIR:-/tmp/vertice-nuuvia-vpn-target}"
    mkdir -p "$cache"
    docker run --rm \
      -v "$ROOT":/src -w /src \
      -v "$cache":/target -e CARGO_TARGET_DIR=/target \
      messense/rust-musl-cross:aarch64-musl \
      cargo build --release --locked --target "$target" -p nuvia-agent -p vertice-helper
    local out="$cache/$target/release"
  fi
  install -d -m 0755 "dist/linux/$arch"
  install -m 0755 "$out/nuvia-agent" "dist/linux/$arch/nuvia-agent"
  install -m 0755 "$out/vertice-helper" "dist/linux/$arch/vertice-helper"
}

build_linux_x64() {
  build_linux x64 x86_64-unknown-linux-musl
}

build_linux_arm64() {
  build_linux arm64 aarch64-unknown-linux-musl
}

build_windows_x64() {
  local target="x86_64-pc-windows-gnu"
  export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="${CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER:-x86_64-w64-mingw32-gcc}"
  cargo build --release --locked --target "$target" \
    -p nuvia-agent -p vertice-helper -p vertice-session
  local out="target/$target/release"
  install -d -m 0755 dist/win32
  install -m 0755 "$out/nuvia-agent.exe" "dist/win32/Vertice Agent.exe"
  install -m 0755 "$out/vertice-helper.exe" "dist/win32/vertice-helper.exe"
  install -m 0755 "$out/vertice-session.exe" "dist/win32/Vertice Session.exe"
}

case "${1:-all}" in
  linux-x64) build_linux_x64 ;;
  linux-arm64) build_linux_arm64 ;;
  windows-x64) build_windows_x64 ;;
  all)
    build_linux_x64
    build_linux_arm64
    build_windows_x64
    ;;
  *)
    echo "Usage: $0 [linux-x64|linux-arm64|windows-x64|all]" >&2
    exit 2
    ;;
esac
