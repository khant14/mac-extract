#!/bin/bash
# Build MacExtract.app (GUI + the `mx` CLI inside) into dist/.
#   scripts/bundle.sh            # native arch
#   UNIVERSAL=1 scripts/bundle.sh  # arm64 + x86_64 (needs both rustup targets)
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
APP=dist/MacExtract.app
BUILD=target/bundle
mkdir -p "$BUILD"

if [[ "${UNIVERSAL:-0}" == 1 ]]; then
    for t in aarch64-apple-darwin x86_64-apple-darwin; do
        cargo build --release --target "$t" -p mx-gui -p mx-cli
    done
    for b in MacExtract mx; do
        lipo -create -output "$BUILD/$b" target/{aarch64,x86_64}-apple-darwin/release/$b
    done
else
    cargo build --release -p mx-gui -p mx-cli
    cp target/release/MacExtract target/release/mx "$BUILD/"
fi

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BUILD/MacExtract" "$BUILD/mx" "$APP/Contents/MacOS/"

# Icon.
if [[ ! -f "$BUILD/AppIcon.icns" ]]; then
    swift scripts/make_icon.swift "$BUILD/icon.png"
    set_dir="$BUILD/AppIcon.iconset"
    rm -rf "$set_dir" && mkdir "$set_dir"
    for s in 16 32 128 256 512; do
        sips -z $s $s "$BUILD/icon.png" --out "$set_dir/icon_${s}x${s}.png" >/dev/null
        sips -z $((s * 2)) $((s * 2)) "$BUILD/icon.png" --out "$set_dir/icon_${s}x${s}@2x.png" >/dev/null
    done
    iconutil -c icns "$set_dir" -o "$BUILD/AppIcon.icns"
fi
cp "$BUILD/AppIcon.icns" "$APP/Contents/Resources/"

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
  <key>CFBundleIdentifier</key><string>io.github.khant14.MacExtract</string>
  <key>CFBundleExecutable</key><string>MacExtract</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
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

codesign --force --deep --sign - "$APP" 2>/dev/null
echo "Built $APP ($VERSION)"
du -sh "$APP"
