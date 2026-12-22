#!/bin/sh
# Release build for distribution outside the App Store:
#   universal binaries (Apple Silicon + Intel), Developer ID signature with the
#   hardened runtime, a DMG, Apple notarization and stapling.
#
# Needs (see RELEASING.md):
#   DEVELOPER_ID    e.g. "Developer ID Application: Ivan Petrov (ABCDE12345)"
#   NOTARY_PROFILE  a notarytool keychain profile, created once with
#                   xcrun notarytool store-credentials <name> --apple-id … --team-id … --password …
set -eu
cd "$(dirname "$0")"
: "${DEVELOPER_ID:?set DEVELOPER_ID}"
: "${NOTARY_PROFILE:?set NOTARY_PROFILE}"

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
DIST=target/dist
rm -rf "$DIST"
mkdir -p "$DIST/universal"

echo "== Building for Apple Silicon and Intel"
rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
for T in aarch64-apple-darwin x86_64-apple-darwin; do
  cargo build --locked --release --target "$T" -p ibindle-cli -p ibindle-app
done
for B in ibindle-app ibindle; do
  lipo -create -output "$DIST/universal/$B" \
    "target/aarch64-apple-darwin/release/$B" "target/x86_64-apple-darwin/release/$B"
done

echo "== Packaging the app"
BIN="$DIST/universal/ibindle-app" SKIP_BUILD=1 sh make-app.sh >/dev/null
APP="target/iBindle.app"

echo "== Signing (Developer ID, hardened runtime)"
codesign --force --timestamp --options runtime --sign "$DEVELOPER_ID" "$APP"
codesign --verify --strict --verbose=2 "$APP"
cp "$DIST/universal/ibindle" "$DIST/ibindle"
codesign --force --timestamp --options runtime --sign "$DEVELOPER_ID" "$DIST/ibindle"

echo "== Building the DMG"
STAGE="$DIST/dmg"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
DMG="$DIST/iBindle-$VERSION.dmg"
hdiutil create -volname "iBindle $VERSION" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
codesign --force --timestamp --sign "$DEVELOPER_ID" "$DMG"

echo "== Notarizing the DMG (usually a few minutes)"
xcrun notarytool submit "$DMG" --keychain-profile "$NOTARY_PROFILE" --wait
xcrun stapler staple "$DMG"
spctl --assess --type open --context context:primary-signature --verbose "$DMG"

echo "== Notarizing the command-line tool"
CLI_ZIP="$DIST/ibindle-cli-$VERSION-macos-universal.zip"
ditto -c -k --keepParent "$DIST/ibindle" "$CLI_ZIP"
xcrun notarytool submit "$CLI_ZIP" --keychain-profile "$NOTARY_PROFILE" --wait

shasum -a 256 "$DMG" "$CLI_ZIP" | tee "$DIST/SHA256SUMS.txt"
echo "Done: $DMG"
