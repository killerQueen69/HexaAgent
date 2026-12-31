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
widgets_src=$(cd "$(dirname "$0")/widgets" && pwd)

command -v swiftc >/dev/null || { echo "swiftc is required to build macOS widgets" >&2; exit 1; }
command -v xcrun >/dev/null || { echo "xcrun is required to build macOS widgets" >&2; exit 1; }

sdk_path=$(xcrun --show-sdk-path)
sdk_version=$(xcrun --show-sdk-version)
sdk_major=${sdk_version%%.*}

case "$arch" in
  arm64|aarch64) swift_arch=arm64 ;;
  x86_64) swift_arch=x86_64 ;;
  *) echo "Unsupported macOS widget arch: $arch" >&2; exit 2 ;;
esac

deploy_target="14.0"
target_triple="${swift_arch}-apple-macosx${deploy_target}"

control_flags=()
if [[ "$sdk_major" =~ ^[0-9]+$ ]] && (( sdk_major >= 26 )); then
  control_flags+=(-D HEXA_CONTROL_WIDGETS)
fi
# AppEntity + EntityStringQuery (native fixed-size scrollable picker with built-in search bar)
# requires a TeamIdentifier for macOS linkd; ad-hoc ("-") falls back to DynamicOptionsProvider.
if [[ "${HEXA_AGENT_CODESIGN_IDENTITY:--}" != "-" ]]; then
  control_flags+=(-D HEXA_APP_ENTITY_PICKER)
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# 1. Build host bridge dylib loaded ONLY inside short-lived `hexa-agent --reload-widgets` child
#    (keeps WidgetKit/SwiftUI out of long-running daemon RSS while matching HexaAgent.app's CFBundleExecutable).
mkdir -p "$contents/Frameworks"
swiftc \
  -O \
  -parse-as-library \
  -emit-library \
  -sdk "$sdk_path" \
  -target "$target_triple" \
  -module-name HexaWidgetBridge \
  ${control_flags[@]+"${control_flags[@]}"} \
  -framework Foundation \
  -framework WidgetKit \
  "$widgets_src/HostBridge.swift" \
  -Xlinker -install_name -Xlinker "@rpath/libHexaWidgetBridge.dylib" \
  -o "$contents/Frameworks/libHexaWidgetBridge.dylib"
chmod 755 "$contents/Frameworks/libHexaWidgetBridge.dylib"

# 2. Build WidgetKit / ControlWidget .appex extension.
appex="$contents/PlugIns/HexaAgentWidgets.appex"
mkdir -p "$appex/Contents/MacOS" "$appex/Contents/Resources"

sources=(
  "$widgets_src/WidgetBridgeClient.swift"
  "$widgets_src/WidgetIntents.swift"
  "$widgets_src/ControlWidgets.swift"
  "$widgets_src/DesktopWidgets.swift"
  "$widgets_src/WidgetBundle.swift"
)

const_vals_list="$work/constvals.txt"
source_list="$work/sources.txt"
: > "$const_vals_list"
: > "$source_list"

objs=()
for src in "${sources[@]}"; do
  base=$(basename "$src" .swift)
  echo "$src" >> "$source_list"
  cval="$work/${base}.swiftconstvalues"
  echo "$cval" >> "$const_vals_list"
  obj="$work/${base}.o"
  objs+=("$obj")
done

# Emit object files + swiftconstvalues required by appintentsmetadataprocessor.
protocols_json="$work/const_protocols.json"
cat > "$protocols_json" <<'JSON'
[
  "AppIntent",
  "AppEntity",
  "EntityQuery",
  "EntityPropertyQuery",
  "EntityStringQuery",
  "EnumerableEntityQuery",
  "ControlConfigurationIntent",
  "WidgetConfigurationIntent",
  "SetValueIntent",
  "AppEnum",
  "AppShortcutsProvider",
  "AppIntentsPackage",
  "TransientAppEntity",
  "DynamicOptionsProvider",
  "IntentValueQuery",
  "Resolver",
  "_IntentValue"
]
JSON

output_map="$work/output-file-map.json"
python3 - "$work" "${sources[@]}" > "$output_map" <<'PY'
import json, os, sys
work = sys.argv[1]
srcs = sys.argv[2:]
m = {"": {"swift-dependencies": os.path.join(work, "master.swiftdeps")}}
for s in srcs:
    b = os.path.splitext(os.path.basename(s))[0]
    m[s] = {
        "object": os.path.join(work, b + ".o"),
        "const-values": os.path.join(work, b + ".swiftconstvalues"),
    }
print(json.dumps(m))
PY

swiftc \
  -O \
  -parse-as-library \
  -application-extension \
  -sdk "$sdk_path" \
  -target "$target_triple" \
  -module-name HexaAgentWidgets \
  ${control_flags[@]+"${control_flags[@]}"} \
  -emit-const-values \
  -Xfrontend -const-gather-protocols-file -Xfrontend "$protocols_json" \
  -output-file-map "$output_map" \
  -c "${sources[@]}"

clang -Os -c \
  -isysroot "$sdk_path" \
  -target "$target_triple" \
  "$widgets_src/DisabledExit.c" \
  -o "$work/DisabledExit.o"
objs+=("$work/DisabledExit.o")

swiftc \
  -O \
  -application-extension \
  -sdk "$sdk_path" \
  -target "$target_triple" \
  -framework Foundation \
  -framework SwiftUI \
  -framework WidgetKit \
  -framework AppIntents \
  -Xlinker -e -Xlinker _NSExtensionMain \
  "${objs[@]}" \
  -o "$appex/Contents/MacOS/HexaAgentWidgets"

cp "$widgets_src/Info.plist" "$appex/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$appex/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$version" "$appex/Contents/Info.plist"

# 3. Extract AppIntents metadata bundle (required for Control Center / Widget entity pickers).
if processor=$(xcrun --find appintentsmetadataprocessor 2>/dev/null); then
  toolchain_dir=$(cd "$(dirname "$processor")/../.." && pwd)
  xcode_build=$(xcodebuild -version 2>/dev/null | sed -n 's/^Build version //p' | head -n 1 || true)
  xcode_build=${xcode_build:-16A242d}
  "$processor" \
    --output "$appex/Contents/Resources" \
    --bundle-identifier com.hexatech.hexa-agent.widgets \
    --toolchain-dir "$toolchain_dir" \
    --module-name HexaAgentWidgets \
    --sdk-root "$sdk_path" \
    --xcode-version "$xcode_build" \
    --platform-family macOS \
    --deployment-target "$deploy_target" \
    --target-triple "$target_triple" \
    --source-file-list "$source_list" \
    --swift-const-vals-list "$const_vals_list" \
    --compile-time-extraction \
    --deployment-aware-processing \
    --no-app-shortcuts-localization \
    --force
fi
