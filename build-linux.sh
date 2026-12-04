#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
bash vendor/hlog/scripts/install.sh
export LD_LIBRARY_PATH="$PWD/vendor/hlog/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
cargo build --workspace --locked
cargo test --workspace --locked
