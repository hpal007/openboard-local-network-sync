#!/bin/sh
# Builds the connector folder that OpenBoard installs: dist/device-sync.
set -e
cd "$(dirname "$0")"
PATH="/opt/homebrew/opt/rustup/bin:$PATH" cargo build --release --locked
mkdir -p dist/device-sync/bin
cp connector.json README.md dist/device-sync/
cp target/release/device-sync dist/device-sync/bin/
echo "Built dist/device-sync. Add it with: openboard connector add $PWD/dist/device-sync"
