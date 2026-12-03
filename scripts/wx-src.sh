#!/bin/sh
# Patched wxWidgets source for wxdragon-sys (WXWIDGETS_DIR in .cargo/config.toml):
# the release zip plus patches/*.patch. Run once before building on macOS (bundle-macos.sh does).
set -e
cd "$(dirname "$0")/.."
DIR=target/wx-3.3.4-patched
[ -f "$DIR/.patched" ] && exit 0
ZIP=target/wxWidgets-3.3.4.zip
mkdir -p target
[ -f "$ZIP" ] || curl -fsSL -o "$ZIP" https://github.com/wxWidgets/wxWidgets/releases/download/v3.3.4/wxWidgets-3.3.4.zip
echo "a604fe40a59e6515eac3efe58deca38b54b7ef7f3c1df0906559bde6de1e2f58  $ZIP" | shasum -a 256 -c -
rm -rf "$DIR"
unzip -q "$ZIP" -d "$DIR"
for p in patches/*.patch; do patch -d "$DIR" -p1 < "$p"; done
touch "$DIR/.patched"
