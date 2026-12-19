#!/bin/sh
# Builds the connector folder that OpenBoard installs: dist/local-network-sync.
set -e
cd "$(dirname "$0")"
PATH="/opt/homebrew/opt/rustup/bin:$PATH" cargo build --release --locked
mkdir -p dist/local-network-sync/bin
cp connector.json README.md dist/local-network-sync/
cp target/release/local-network-sync dist/local-network-sync/bin/
# The Keychain remembers who may read the key by signature, and an ad hoc one changes with every
# build. This Mac's Apple Development certificate, if it has one, stays the same.
# The identifier is part of it: the connector's first id, kept so a saved key stays readable.
if [ "$(uname)" = Darwin ]; then
  identity=${SIGN_IDENTITY:-$(security find-identity -v -p codesigning | sed -n 's/^ *[0-9]*) \([0-9A-F]\{40\}\) "Apple Development: .*"$/\1/p' | head -1)}
  codesign --force --identifier device-sync --sign "${identity:--}" dist/local-network-sync/bin/local-network-sync
fi
echo "Built dist/local-network-sync. Add it with: openboard connector add $PWD/dist/local-network-sync"
