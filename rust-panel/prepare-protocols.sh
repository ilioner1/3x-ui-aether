#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
rev=c007ffce80f86aeca43737244b965ffc70d2abdd
dir=vendor/shoes
mkdir -p vendor
if [[ ! -d "$dir/.git" ]]; then
  git init -q "$dir"
  git -C "$dir" fetch --depth 1 https://github.com/cfal/shoes.git "$rev"
  git -C "$dir" checkout -q --detach FETCH_HEAD
fi
test "$(git -C "$dir" rev-parse HEAD)" = "$rev"
git -C "$dir" show HEAD:src/lib.rs > "$dir/src/lib.rs"
printf '\npub mod panel_adapter;\n' >> "$dir/src/lib.rs"
cp panel_adapter.rs "$dir/src/panel_adapter.rs"
git -C "$dir" show HEAD:Cargo.toml | sed 's/^crate-type = .*/crate-type = ["rlib"]/' > "$dir/Cargo.toml"
