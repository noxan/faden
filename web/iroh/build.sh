#!/bin/sh
# Build the browser transport into pkg/ (gitignored): faden_iroh_web.js + _bg.wasm.
# Needs wasm-bindgen-cli 0.2.130 (the crate's wasm-bindgen), wasm-opt and llvm-ar; nix supplies them.
set -eu
cd "$(dirname "$0")"
self="$PWD/$(basename "$0")"
if ! command -v wasm-bindgen >/dev/null || ! command -v wasm-opt >/dev/null || ! command -v llvm-ar >/dev/null; then
  exec nix shell nixpkgs#wasm-bindgen-cli nixpkgs#binaryen nixpkgs#llvmPackages.bintools -c "$self" "$@"
fi
[ "$(wasm-bindgen --version)" = "wasm-bindgen 0.2.130" ] || { echo "wasm-bindgen-cli must be 0.2.130" >&2; exit 1; }
# Apple's ar cannot index wasm objects: ring's C code ends up unlinked, and the page fails with
# `Failed to resolve module specifier "env"`.
AR_wasm32_unknown_unknown="$(command -v llvm-ar)"
export AR_wasm32_unknown_unknown
cargo build --release --target wasm32-unknown-unknown
rm -rf pkg
wasm-bindgen --target web --no-typescript --out-dir pkg target/wasm32-unknown-unknown/release/faden_iroh_web.wasm
wasm-opt -Os -o pkg/faden_iroh_web_bg.wasm pkg/faden_iroh_web_bg.wasm
ls -l pkg
