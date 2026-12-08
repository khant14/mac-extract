#!/bin/bash
# Build MacExtract.app into dist/.
#
#   scripts/bundle.sh                 Local build: app + mx CLI inside, ad-hoc signed.
#   UNIVERSAL=1 scripts/bundle.sh     Same, arm64 + x86_64.
#   SANDBOX=1 scripts/bundle.sh       Local build with the App Store sandbox
#                                     entitlements (ad-hoc signed) to test sandbox behaviour.
#   MAS=1 scripts/bundle.sh           Mac App Store build: universal, sandboxed, signed with
#                                     your distribution certificate, packaged as dist/MacExtract.pkg.
#
# MAS=1 needs (in the environment or packaging/mas.env, which is git-ignored):
#   TEAM_ID          10-character Apple team ID
#   MAS_APP_SIGN     e.g. "Apple Distribution: Your Name (TEAMID)"
#   MAS_PKG_SIGN     e.g. "3rd Party Mac Developer Installer: Your Name (TEAMID)"
#   MAS_PROFILE      path to the Mac App Store provisioning profile (.provisionprofile)
# Optional: SIGN_ID to sign local builds with a real identity instead of ad hoc.
set -euo pipefail
cd "$(dirname "$0")/.."

[[ -f packaging/mas.env ]] && source packaging/mas.env
MAS=${MAS:-0}
SANDBOX=${SANDBOX:-$MAS}
UNIVERSAL=${UNIVERSAL:-$MAS}
BUNDLE_ID=io.github.khant14.MacExtract
export MACOSX_DEPLOYMENT_TARGET=11.0

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
BUILD_NUMBER=${BUILD_NUMBER:-$VERSION}
APP=dist/MacExtract.app
BUILD=target/bundle
mkdir -p "$BUILD" dist

if [[ $MAS == 1 ]]; then
    for v in TEAM_ID MAS_APP_SIGN MAS_PKG_SIGN MAS_PROFILE; do
        [[ -n "${!v:-}" ]] || { echo "MAS=1 needs $v (see the top of this script)" >&2; exit 1; }
    done
    [[ -f "$MAS_PROFILE" ]] || { echo "MAS_PROFILE not found: $MAS_PROFILE" >&2; exit 1; }
fi

# ---- Build ------------------------------------------------------------------
BINS=(MacExtract)
[[ $SANDBOX == 1 ]] || BINS+=(mx) # the CLI can't run sandboxed from Terminal; ship it separately
pkgs=(-p mx-gui)
[[ $SANDBOX == 1 ]] || pkgs+=(-p mx-cli)

if [[ $UNIVERSAL == 1 ]]; then
    for t in aarch64-apple-darwin x86_64-apple-darwin; do
        cargo build --release --target "$t" "${pkgs[@]}"
    done
    for b in "${BINS[@]}"; do
        lipo -create -output "$BUILD/$b" target/{aarch64,x86_64}-apple-darwin/release/$b
    done
else
    cargo build --release "${pkgs[@]}"
    for b in "${BINS[@]}"; do cp target/release/$b "$BUILD/"; done
fi

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
for b in "${BINS[@]}"; do cp "$BUILD/$b" "$APP/Contents/MacOS/"; done

# ---- Icon: asset catalog (Assets.car) plus AppIcon.icns ----------------------
if [[ ! -f "$BUILD/icon.png" ]]; then
    swift scripts/make_icon.swift "$BUILD/icon.png"
fi
XC="$BUILD/Assets.xcassets"
rm -rf "$XC" && mkdir -p "$XC/AppIcon.appiconset"
echo '{"info":{"version":1,"author":"xcode"}}' > "$XC/Contents.json"
images=""
for s in 16 32 128 256 512; do
    for scale in 1 2; do
        px=$((s * scale))
        f="icon_${s}x${s}@${scale}x.png"
        sips -z $px $px "$BUILD/icon.png" --out "$XC/AppIcon.appiconset/$f" >/dev/null
        images+="{\"idiom\":\"mac\",\"size\":\"${s}x${s}\",\"scale\":\"${scale}x\",\"filename\":\"$f\"},"
    done
done
echo "{\"images\":[${images%,}],\"info\":{\"version\":1,\"author\":\"xcode\"}}" > "$XC/AppIcon.appiconset/Contents.json"
xcrun actool "$XC" --compile "$APP/Contents/Resources" --platform macosx \
    --minimum-deployment-target "$MACOSX_DEPLOYMENT_TARGET" --app-icon AppIcon \
    --output-partial-info-plist "$BUILD/icon-info.plist" >/dev/null

# ---- Info.plist ---------------------------------------------------------------
doc_type() { # name, role, rank, extensions...
    local name=$1 role=$2 rank=$3
    shift 3
    echo "    <dict>"
    echo "      <key>CFBundleTypeName</key><string>$name</string>"
    echo "      <key>CFBundleTypeRole</key><string>$role</string>"
    echo "      <key>LSHandlerRank</key><string>$rank</string>"
    echo "      <key>CFBundleTypeExtensions</key><array>"
    for e in "$@"; do echo "        <string>$e</string>"; done
    echo "      </array>"
    echo "    </dict>"
}

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>MacExtract</string>
  <key>CFBundleDisplayName</key><string>MacExtract</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleExecutable</key><string>MacExtract</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleIconName</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$BUILD_NUMBER</string>
  <key>CFBundleSupportedPlatforms</key><array><string>MacOSX</string></array>
  <key>LSMinimumSystemVersion</key><string>$MACOSX_DEPLOYMENT_TARGET</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>NSHumanReadableCopyright</key><string>© $(date +%Y) Aung Khant</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>CFBundleDocumentTypes</key>
  <array>
$(doc_type "7-Zip archive" Editor Owner 7z)
$(doc_type "RAR archive" Viewer Alternate rar r00 cbr)
$(doc_type "ZIP archive" Viewer Alternate zip zipx cbz jar)
$(doc_type "Tar archive" Viewer Alternate tar tgz tbz tbz2 txz tzst taz tlz)
$(doc_type "Compressed file" Viewer Alternate gz xz zst bz2 lzma lz z Z)
$(doc_type "Disk image or package" Viewer Alternate iso cab xar pkg cpio deb rpm lzh lha ar a)
$(doc_type "Archive volume" Viewer Alternate 001 z01)
    <dict>
      <key>CFBundleTypeName</key><string>Files to compress</string>
      <key>CFBundleTypeRole</key><string>Viewer</string>
      <key>LSHandlerRank</key><string>None</string>
      <key>LSItemContentTypes</key><array><string>public.item</string><string>public.folder</string></array>
    </dict>
  </array>
</dict>
</plist>
EOF
plutil -lint -s "$APP/Contents/Info.plist"

# ---- Sign ---------------------------------------------------------------------
# App Store Connect rejects bundles containing quarantine attributes.
xattr -cr "$APP"

if [[ $SANDBOX == 1 ]]; then
    ENT="$BUILD/entitlements.plist"
    cp packaging/MacExtract.entitlements "$ENT"
    if [[ $MAS == 1 ]]; then
        /usr/libexec/PlistBuddy -c "Add :com.apple.application-identifier string $TEAM_ID.$BUNDLE_ID" \
            -c "Add :com.apple.developer.team-identifier string $TEAM_ID" "$ENT"
        cp "$MAS_PROFILE" "$APP/Contents/embedded.provisionprofile"
        codesign --force --options runtime --timestamp --entitlements "$ENT" --sign "$MAS_APP_SIGN" "$APP"
    else
        codesign --force --entitlements "$ENT" --sign "${SIGN_ID:--}" "$APP"
    fi
else
    for b in "${BINS[@]}"; do
        [[ $b == MacExtract ]] || codesign --force --sign "${SIGN_ID:--}" "$APP/Contents/MacOS/$b"
    done
    codesign --force --sign "${SIGN_ID:--}" "$APP"
fi
codesign --verify --strict "$APP"

echo "Built $APP ($VERSION, build $BUILD_NUMBER$([[ $SANDBOX == 1 ]] && echo ', sandboxed'))"
du -sh "$APP"

# ---- Package for the App Store -------------------------------------------------
if [[ $MAS == 1 ]]; then
    PKG=dist/MacExtract-$VERSION.pkg
    productbuild --component "$APP" /Applications --sign "$MAS_PKG_SIGN" "$PKG"
    echo "Built $PKG"
    echo "Upload it with Transporter, or: xcrun altool --upload-package \"$PKG\" ..."
fi
