#!/usr/bin/env bash
# Builds and signs target/bundle/Murdock.app.
set -euo pipefail

cd "$(dirname "$0")/.."
app="target/bundle/Murdock.app"

identities="$(security find-identity -v -p codesigning | awk '/"Developer ID Application: / { print $2 }' | sort -u)"
if [[ "$(grep -c . <<<"$identities")" != 1 ]]; then
  echo "the keychain must have exactly one Developer ID Application identity" >&2
  exit 1
fi

cargo build --release --locked --bin murdock
version="$(cargo metadata --no-deps --format-version 1 | plutil -extract packages.0.version raw -)"

mkdir -p "$app/Contents/MacOS"
install -m 755 target/release/murdock "$app/Contents/MacOS/murdock"
sed "s/__VERSION__/$version/" Info.plist.template >"$app/Contents/Info.plist"
plutil -lint -s "$app/Contents/Info.plist"
codesign --force --sign "$identities" --options runtime --timestamp "$app"
codesign --verify --strict --verbose=2 "$app"
