#!/usr/bin/env bash
# terraphim_store_core must build without std (ADR-3756 revision 2,
# terraphim-ai#3756 comment 134090). Builds it for a bare-metal target with
# and without `alloc`, then proves the check can fail: with the planted cfg
# `terraphim_store_core_plant_std` the crate needs std, and that build must
# be refused.
set -euo pipefail
TARGET=${NO_STD_TARGET:-thumbv7em-none-eabihf}
if ! rustup target list --installed | rg -qx "$TARGET"; then
  echo "no-std-check: target $TARGET is not installed (rustup target add $TARGET)" >&2
  exit 2
fi
cargo build -p terraphim_store_core --target "$TARGET" --no-default-features
cargo build -p terraphim_store_core --target "$TARGET"
planted_log=$(mktemp)
trap 'rm -f "$planted_log"' EXIT
if RUSTFLAGS="--cfg terraphim_store_core_plant_std" \
   cargo build -p terraphim_store_core --target "$TARGET" --no-default-features >"$planted_log" 2>&1; then
  echo "no-std-check: the planted std dependency built for $TARGET; the check proves nothing" >&2
  cat "$planted_log" >&2
  exit 1
fi
if ! rg -q "can't find crate for .std." "$planted_log"; then
  echo "no-std-check: the planted build failed for another reason:" >&2
  cat "$planted_log" >&2
  exit 1
fi
echo "no-std-check: terraphim_store_core builds for $TARGET without std; the planted std dependency is refused"
