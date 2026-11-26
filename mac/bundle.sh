#!/bin/sh
# Builds "Align Link.app" around a universal align-helper binary and zips it for download. Align Link is the
# product name; the bundle id and the folder keep align-helper. The program
# inside the bundle is named Align Link too: an ad hoc signed app has no Team ID, so macOS cannot use the
# LaunchAgent's AssociatedBundleIdentifiers and names the background item by its executable (measured on a Mac, 24 Nov 2026:
# the notice and Login Items then read "Align Link", not "align-helper").
#   sh mac/bundle.sh <universal binary> <out dir>
# Writes <out dir>/Align Link.app and <out dir>/Align-Link-mac.zip, and prints the zip's sha256.
#
# Signed ad hoc by default (no Apple account): macOS then asks once through Open Anyway, but the bundle has a
# signature its microphone permission can be tied to.
#
# SIGNED AND NOTARIZED once NETLCO has a Developer ID, set by the
# environment, so the same script serves both:
#   ALIGN_SIGN_IDENTITY   the Developer ID Application identity (its SHA-1 hash or full name), in the default
#                         keychain list or ALIGN_SIGN_KEYCHAIN
#   ALIGN_NOTARY_KEY      path to the App Store Connect API key (.p8), with ALIGN_NOTARY_KEY_ID and
#                         ALIGN_NOTARY_ISSUER (a Team key's issuer; left empty for an Individual key)
# Apple's order (Customizing the notarization workflow, read 24 Nov 2026 12:55 AM): sign with the hardened runtime
# and a secure timestamp, zip with ditto, submit and wait, staple the ticket to the app (a zip cannot be stapled),
# then zip the stapled app again. ditto keeps the bundle whole in the zip.
set -eu
bin="$1"
out="$2"
here="$(cd "$(dirname "$0")" && pwd)"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml" | head -n 1)"
app="$out/Align Link.app"
zip="$out/Align-Link-mac.zip"
rm -rf "$app" "$zip"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/Align Link"
chmod 755 "$app/Contents/MacOS/Align Link"
sed "s/@VERSION@/$version/g" "$here/Info.plist" > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"
plutil -lint "$app/Contents/Info.plist"

# Align's logo as the app icon: AppIcon.png is the open wave from
# align-lockup-wave.png on Align's dark, an 824 px rounded square inside 1024 as Apple's macOS grid sets it.
# iconutil wants every size of an .iconset, each named for its point size and scale.
iconset="$out/AppIcon.iconset"
rm -rf "$iconset"
mkdir -p "$iconset"
for s in 16 32 128 256 512; do
  sips -z "$s" "$s" "$here/AppIcon.png" --out "$iconset/icon_${s}x${s}.png" > /dev/null
  d=$((s * 2))
  sips -z "$d" "$d" "$here/AppIcon.png" --out "$iconset/icon_${s}x${s}@2x.png" > /dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AppIcon.icns"
rm -rf "$iconset"
echo "icon: $(wc -c < "$app/Contents/Resources/AppIcon.icns" | tr -d ' ') bytes of AppIcon.icns"

identity="${ALIGN_SIGN_IDENTITY:-}"
if [ -z "$identity" ]; then
  codesign --force --deep --sign - "$app"
  codesign --verify --deep --strict "$app"
  (cd "$out" && ditto -c -k --keepParent "Align Link.app" Align-Link-mac.zip)
  echo "signed ad hoc: no ALIGN_SIGN_IDENTITY, so a Mac asks once through Open Anyway"
  shasum -a 256 "$zip"
  exit 0
fi

set -- --force --options runtime --timestamp --entitlements "$here/Align-Link.entitlements" --sign "$identity"
if [ -n "${ALIGN_SIGN_KEYCHAIN:-}" ]; then set -- "$@" --keychain "$ALIGN_SIGN_KEYCHAIN"; fi
codesign "$@" "$app"
codesign --verify --deep --strict --verbose=2 "$app"
(cd "$out" && ditto -c -k --keepParent "Align Link.app" Align-Link-mac.zip)

if [ -z "${ALIGN_NOTARY_KEY:-}" ]; then
  echo "signed with a Developer ID, not notarized: no ALIGN_NOTARY_KEY"
  shasum -a 256 "$zip"
  exit 0
fi

set -- --key "$ALIGN_NOTARY_KEY" --key-id "${ALIGN_NOTARY_KEY_ID:?ALIGN_NOTARY_KEY_ID is needed with ALIGN_NOTARY_KEY}"
if [ -n "${ALIGN_NOTARY_ISSUER:-}" ]; then set -- "$@" --issuer "$ALIGN_NOTARY_ISSUER"; fi
# Most answers come within 5 minutes and 98 percent within 15 (Apple, same page); the timeout keeps a stalled one
# from holding the job to its limit.
result="$(xcrun notarytool submit "$zip" "$@" --wait --timeout 30m --output-format json)" || true
echo "$result"
id="$(printf '%s' "$result" | sed -n 's/.*"id" *: *"\([^"]*\)".*/\1/p')"
if [ -n "$id" ]; then xcrun notarytool log "$id" "$@" "$out/notary-log.json" || true; fi
printf '%s' "$result" | grep -q '"status" *: *"Accepted"' || {
  echo "notarization was not accepted"
  cat "$out/notary-log.json" 2>/dev/null || true
  exit 1
}
xcrun stapler staple "$app"
xcrun stapler validate "$app"
spctl -a -t exec -vvv "$app"
rm -f "$zip"
(cd "$out" && ditto -c -k --keepParent "Align Link.app" Align-Link-mac.zip)
echo "signed with a Developer ID, notarized and stapled: opens on any Mac with no Open Anyway step"
shasum -a 256 "$zip"
