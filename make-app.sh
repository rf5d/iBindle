#!/bin/sh
# Builds the command-line tool and "iBindle.app".
#
#   sh make-app.sh              build for this Mac, ad-hoc signature (local use)
#   SIGN_IDENTITY="iBindle Dev" sh make-app.sh
#                               sign with a fixed (e.g. self-signed) certificate
#   FAST=1 sh make-app.sh       build much faster, for trying a change out (the
#                               app is bigger; not for distribution)
#   BIN=path SKIP_BUILD=1 ...   package an already built app binary
#                               (release.sh uses this for universal builds)
set -e
cd "$(dirname "$0")"

PROFILE=release
[ -n "$FAST" ] && PROFILE=fast
if [ -z "$SKIP_BUILD" ]; then
  cargo build --locked --profile "$PROFILE" -p ibindle-cli -p ibindle-app
fi
BIN=${BIN:-target/$PROFILE/ibindle-app}

APP="target/iBindle.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/iBindle"
cp assets/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>iBindle</string>
  <key>CFBundleDisplayName</key><string>iBindle</string>
  <key>CFBundleIdentifier</key><string>com.ibindle.mac</string>
  <key>CFBundleExecutable</key><string>iBindle</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleLocalizations</key><array><string>en</string><string>ru</string></array>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>LSMultipleInstancesProhibited</key><true/>
  <key>NSHumanReadableCopyright</key><string>GPL-3.0-or-later</string>
</dict>
</plist>
EOF

# SIGN_IDENTITY: a stable certificate keeps the same code identity across
# rebuilds, so the Keychain does not ask again after every build. Default: ad-hoc.
IDENTITY="${SIGN_IDENTITY:--}"
if [ "$IDENTITY" != "-" ] && ! security find-identity -p codesigning | grep -qF "\"$IDENTITY\""; then
  echo "warning: certificate \"$IDENTITY\" not found in the Keychain; using an ad-hoc signature." >&2
  echo "         (create it once: see \"Подпись для разработки\" in README.md)" >&2
  IDENTITY="-"
fi
codesign --force --sign "$IDENTITY" "$APP"
echo "Built: $APP"
if [ -z "$SKIP_BUILD" ]; then
  echo "CLI:   target/$PROFILE/ibindle"
fi
