#!/bin/bash
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "Usage: $0 /path/to/hexa-agent /path/to/HexaAgent.app" >&2
  exit 2
fi

binary=$1
app=$2
contents="$app/Contents"
packaging=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$packaging/../.." && pwd)
version=${HEXA_AGENT_VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)}

[[ -f "$binary" ]] || { echo "Binary not found: $binary" >&2; exit 1; }
command -v codesign >/dev/null || { echo "codesign is required to create a macOS app bundle" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
iconset="$work/AppIcon.iconset"
mkdir -p "$contents/MacOS" "$contents/Resources" "$iconset"
icon_svg="$work/AppIcon.svg"
icon_master="$work/AppIcon.png"
# Pad artwork to Apple macOS HIG icon grid (824x824 squircle inside 1024x1024)
# so the Dock icon matches neighboring apps instead of rendering oversized.
/usr/bin/perl -0777 -pe '
  s/^<\?xml[^>]*\?>\s*//s;
  s/\srx="24\.05"\s+ry="24\.05"/ rx="38.25" ry="38.25"/;
  s{(<svg\b[^>]*>)}{my $tag = $1; $tag =~ s/\s+(?:width|height|x|y)=["\x27][^"\x27]*["\x27]//g; $tag =~ s/<svg\b/<svg x="100" y="100" width="824" height="824"/; $tag}e;
  $_ = qq{<?xml version="1.0" encoding="UTF-8"?>\n<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024">\n$_\n</svg>\n};
' "$repo/assets/hexa-icons.svg" > "$icon_svg"
sips -s format png -z 1024 1024 "$icon_svg" --out "$icon_master" >/dev/null
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" "$icon_master" --out "$iconset/icon_${size}x${size}.png" >/dev/null
  doubled=$((size * 2))
  sips -z "$doubled" "$doubled" "$icon_master" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns -o "$contents/Resources/AppIcon.icns" "$iconset"
test -s "$contents/Resources/AppIcon.icns"
cp "$repo/LICENSE" "$contents/Resources/LICENSE"
cp "$packaging/uninstall.sh" "$contents/Resources/uninstall.sh"
chmod 755 "$contents/Resources/uninstall.sh"
if [[ -n ${HEXA_AGENT_NOTICES:-} ]]; then
  cp "$HEXA_AGENT_NOTICES" "$contents/Resources/THIRD-PARTY-NOTICES.txt"
fi
cp "$binary" "$contents/MacOS/hexa-agent"
chmod 755 "$contents/MacOS/hexa-agent"
cat > "$contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleDevelopmentRegion</key><string>en</string>
<key>CFBundleDisplayName</key><string>HexaAgent</string>
<key>CFBundleExecutable</key><string>hexa-agent</string>
<key>CFBundleIconFile</key><string>AppIcon.icns</string>
<key>CFBundleIdentifier</key><string>com.hexatech.hexa-agent</string>
<key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
<key>CFBundleName</key><string>HexaAgent</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleURLTypes</key>
<array>
  <dict>
    <key>CFBundleURLName</key><string>com.hexatech.hexa-agent.url</string>
    <key>CFBundleURLSchemes</key>
    <array>
      <string>hexa-agent</string>
    </array>
  </dict>
</array>
<key>NSServices</key>
<array>
  <dict>
    <key>NSMenuItem</key>
    <dict>
      <key>default</key><string>Send with Hexa LocalSend</string>
    </dict>
    <key>NSMessage</key><string>sendWithHexaLocalSend</string>
    <key>NSPortName</key><string>HexaAgent</string>
    <key>NSSendFileTypes</key>
    <array>
      <string>public.item</string>
    </array>
  </dict>
</array>
<key>LSUIElement</key><true/>
<key>UIDesignRequiresCompatibility</key><true/>
<key>NSAutoFillRequiresTextContentTypeForOneTimeCodeOnMac</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>HexaAgent connects to Home Assistant and your MQTT broker on the local network.</string>
<key>NSLocationUsageDescription</key><string>HexaAgent uses Location Services only to read your connected Wi-Fi network name (SSID) for Home Assistant.</string>
<key>NSAppleEventsUsageDescription</key><string>HexaAgent uses Apple Events for Home Assistant power controls and Now Playing media info.</string>
<key>NSDesktopFolderUsageDescription</key><string>HexaAgent accesses your Desktop folder to watch and organize files with HexaFlow rules.</string>
<key>NSDocumentsFolderUsageDescription</key><string>HexaAgent accesses your Documents folder to watch and organize files with HexaFlow rules.</string>
<key>NSDownloadsFolderUsageDescription</key><string>HexaAgent accesses your Downloads folder to watch and organize files with HexaFlow rules.</string>
<key>NSRemovableVolumesUsageDescription</key><string>HexaAgent accesses removable volumes to watch and organize files with HexaFlow rules.</string>
<key>NSNetworkVolumesUsageDescription</key><string>HexaAgent accesses network volumes to watch and organize files with HexaFlow rules.</string>
</dict></plist>
PLIST

plutil -replace CFBundleVersion -string "$version" "$contents/Info.plist"
plutil -insert CFBundleShortVersionString -string "$version" "$contents/Info.plist"

codesign_identity=${HEXA_AGENT_CODESIGN_IDENTITY:-}
if [[ -z "$codesign_identity" ]]; then
  # Prefer Developer ID Application, then Apple Development, so WidgetKit AppEntity pickers
  # have a TeamIdentifier for linkd; fall back to ad-hoc "-" when no signing cert is installed.
  codesign_identity=$(security find-identity -v -p codesigning 2>/dev/null \
    | awk '/"Developer ID Application:/ { print $2; exit }' || true)
  if [[ -z "$codesign_identity" ]]; then
    codesign_identity=$(security find-identity -v -p codesigning 2>/dev/null \
      | awk '/"Apple Development:/ { print $2; exit }' || true)
  fi
  codesign_identity=${codesign_identity:--}
fi

# Build & embed macOS WidgetKit / Control Center extension and Finder Share Extension when Swift toolchain is present.
if command -v swiftc >/dev/null; then
  bin_arch=$(lipo -archs "$binary" 2>/dev/null | awk '{print $1}' || uname -m)
  if [[ "${HEXA_AGENT_SKIP_WIDGETS:-0}" != "1" ]]; then
    HEXA_AGENT_CODESIGN_IDENTITY="$codesign_identity" \
      bash "$packaging/build_widgets.sh" "$app" "$bin_arch" "$version"
  fi
  if [[ "${HEXA_AGENT_SKIP_SHARE_EXT:-0}" != "1" ]]; then
    bash "$packaging/build_share_extension.sh" "$app" "$bin_arch" "$version"
  fi
fi

if [[ -f "$contents/Frameworks/libHexaWidgetBridge.dylib" ]]; then
  codesign --force --sign "$codesign_identity" "$contents/Frameworks/libHexaWidgetBridge.dylib"
fi
if [[ -d "$contents/PlugIns/HexaAgentWidgets.appex" ]]; then
  codesign --force --sign "$codesign_identity" \
    --entitlements "$packaging/widgets/HexaAgentWidgets.entitlements" \
    "$contents/PlugIns/HexaAgentWidgets.appex"
fi
if [[ -d "$contents/PlugIns/HexaLocalSendShare.appex" ]]; then
  codesign --force --sign "$codesign_identity" \
    --entitlements "$packaging/share/HexaLocalSendShare.entitlements" \
    "$contents/PlugIns/HexaLocalSendShare.appex"
fi
codesign --force --sign "$codesign_identity" "$app"
codesign --verify --deep --strict "$app"
