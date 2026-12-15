#!/bin/sh
# Builds the connector folder that OpenBoard installs: dist/device-sync.
set -e
cd "$(dirname "$0")"
PATH="/opt/homebrew/opt/rustup/bin:$PATH" cargo build --release --locked
mkdir -p dist/device-sync/bin
cp connector.json README.md dist/device-sync/
cp target/release/device-sync dist/device-sync/bin/
# The Keychain remembers who may read the key by signature, and an ad hoc one changes with every
# build. This Mac's Apple Development certificate, if it has one, stays the same.
if [ "$(uname)" = Darwin ]; then
  identity=${SIGN_IDENTITY:-$(security find-identity -v -p codesigning | sed -n 's/^ *[0-9]*) \([0-9A-F]\{40\}\) "Apple Development: .*"$/\1/p' | head -1)}
  codesign --force --identifier device-sync --sign "${identity:--}" dist/device-sync/bin/device-sync
fi
echo "Built dist/device-sync. Add it with: openboard connector add $PWD/dist/device-sync"
