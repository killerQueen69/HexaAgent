#!/bin/bash
set -euo pipefail

if [[ $# -ne 5 ]]; then
  echo "Usage: $0 BINARY VERSION TARGET NOTICES OUTPUT_DIRECTORY" >&2
  exit 2
fi

packaging=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
mountpoint="$work/check"
mounted=false
cleanup() {
  if "$mounted"; then hdiutil detach -quiet "$mountpoint" || return; fi
  rm -rf "$work"
}
trap cleanup EXIT

case "$3" in
  aarch64-apple-darwin) platform=macos-apple-silicon ;;
  x86_64-apple-darwin) platform=macos-intel ;;
  *) echo "Unsupported macOS target: $3" >&2; exit 2 ;;
esac

name="HexaAgent"
app="$work/$name.app"
mkdir -p "$5"
HEXA_AGENT_VERSION="$2" HEXA_AGENT_NOTICES="$4" \
  bash "$packaging/bundle.sh" "$1" "$app"

cargo +stable run --manifest-path "$packaging/../../Cargo.toml" --locked --release \
  --quiet --target host-tuple --example dmg_layout -- "$app"
sips -s format png "$work/background.bmp" --out "$work/background.png" >/dev/null
sips -s format png "$work/background@2x.bmp" --out "$work/background@2x.png" >/dev/null

python3 -m venv "$work/dmgbuild"
"$work/dmgbuild/bin/python" -m pip --disable-pip-version-check install --quiet 'dmgbuild==1.6.7'
"$work/dmgbuild/bin/python" - "$work/layout.json" "Install $name" "$work/hexa-agent.dmg" <<'PY'
import json
import sys

from dmgbuild import build_dmg

with open(sys.argv[1], encoding="utf-8") as layout:
    build_dmg(sys.argv[3], sys.argv[2], settings=json.load(layout))
PY
codesign_identity=${HEXA_AGENT_CODESIGN_IDENTITY:--}
codesign --force --sign "$codesign_identity" "$work/hexa-agent.dmg"
codesign --verify --strict "$work/hexa-agent.dmg"
hdiutil verify -quiet "$work/hexa-agent.dmg"
mkdir "$mountpoint"
hdiutil attach -quiet -nobrowse -readonly -mountpoint "$mountpoint" "$work/hexa-agent.dmg"
mounted=true
codesign --verify --strict "$mountpoint/$name.app"
hdiutil detach -quiet "$mountpoint"
mounted=false
mv -f "$work/hexa-agent.dmg" "$5/hexa-agent-$2-$platform.dmg"
