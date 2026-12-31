#!/bin/bash
set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "Usage: $0 /path/to/HexaAgent.app ARCH VERSION" >&2
  exit 2
fi

app=$1
arch=$2
version=$3
contents="$app/Contents"
share_src=$(cd "$(dirname "$0")/share" && pwd)

command -v swiftc >/dev/null || { echo "swiftc is required to build macOS Share Extension" >&2; exit 1; }
command -v xcrun >/dev/null || { echo "xcrun is required to build macOS Share Extension" >&2; exit 1; }

sdk_path=$(xcrun --show-sdk-path)
case "$arch" in
  arm64|aarch64) swift_arch=arm64 ;;
  x86_64) swift_arch=x86_64 ;;
  *) echo "Unsupported macOS share extension arch: $arch" >&2; exit 2 ;;
esac

target_triple="${swift_arch}-apple-macosx14.0"
appex="$contents/PlugIns/HexaLocalSendShare.appex"
mkdir -p "$appex/Contents/MacOS" "$appex/Contents/Resources"

swiftc \
  -O \
  -application-extension \
  -sdk "$sdk_path" \
  -target "$target_triple" \
  -module-name HexaLocalSendShare \
  -framework Foundation \
  -framework AppKit \
  -Xlinker -e -Xlinker _NSExtensionMain \
  "$share_src/ShareViewController.swift" \
  -o "$appex/Contents/MacOS/HexaLocalSendShare"
chmod 755 "$appex/Contents/MacOS/HexaLocalSendShare"

cp "$share_src/Info.plist" "$appex/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$appex/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$version" "$appex/Contents/Info.plist"
if [[ -f "$contents/Resources/AppIcon.icns" ]]; then
  cp "$contents/Resources/AppIcon.icns" "$appex/Contents/Resources/AppIcon.icns"
fi
