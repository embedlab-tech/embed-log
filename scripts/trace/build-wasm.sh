#!/usr/bin/env bash
# Builds crates/embed-log-trace-wasm/dist/trace.wasm. --check: build and compare with the committed file.
set -euo pipefail
cd "$(dirname "$0")/../.."
dist=crates/embed-log-trace-wasm/dist/trace.wasm
target=wasm32-unknown-unknown
[ -d "$(rustc --print sysroot)/lib/rustlib/$target" ] || { echo "missing: rustup target add $target" >&2; exit 1; }
export CARGO_PROFILE_RELEASE_{OPT_LEVEL=s,LTO=fat,CODEGEN_UNITS=1,PANIC=abort,STRIP=symbols}
# Paths of this machine must not end up in the file.
export RUSTFLAGS="--remap-path-prefix=$PWD=. --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo --remap-path-prefix=$(rustc --print sysroot)=rust"
cargo build --locked -q --release --target $target --target-dir target/wasm -p embed-log-trace-wasm
built=target/wasm/$target/release/embed_log_trace_wasm.wasm
if grep -aq "$HOME" "$built"; then echo "$built contains the path $HOME" >&2; exit 1; fi
if [ "${1:-}" = --check ]; then
  cmp "$built" "$dist" || { echo "$dist is not what the sources give: run scripts/trace/build-wasm.sh" >&2; exit 1; }
else
  mkdir -p "$(dirname "$dist")"; cp "$built" "$dist"; ls -l "$dist"
  rustc -vV | awk '/^release: /{r=$2} /^host: /{h=$2} END{print r, h}' > "$(dirname "$dist")/built-with"
fi
