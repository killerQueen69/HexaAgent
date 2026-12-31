#!/bin/bash
set -euo pipefail

app_name="HexaAgent"
bundle_id="com.hexatech.hexa-agent"
support_dir="$HOME/Library/Application Support/HexaAgent"
lsregister="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"

agent_bin=""
for candidate in \
  "/Applications/$app_name.app/Contents/MacOS/hexa-agent" \
  "$HOME/Applications/$app_name.app/Contents/MacOS/hexa-agent"; do
  if [[ -x "$candidate" ]]; then
    agent_bin="$candidate"
    break
  fi
done
if [[ -z "$agent_bin" ]] && command -v hexa-agent >/dev/null 2>&1; then
  agent_bin="$(command -v hexa-agent)"
fi

if pgrep -x hexa-agent >/dev/null 2>&1; then
  echo "Stopping running hexa-agent..."
  if [[ -n "$agent_bin" ]]; then
    "$agent_bin" --upgrade-stop "$support_dir/config.toml" >/dev/null 2>&1 || true
  fi
  if pgrep -x hexa-agent >/dev/null 2>&1; then
    pkill -TERM -x hexa-agent || true
    sleep 1
  fi
  if pgrep -x hexa-agent >/dev/null 2>&1; then
    pkill -KILL -x hexa-agent || true
    sleep 1
  fi
fi

# Clean up Home Assistant and MQTT entities before resetting TCC (Local Network) or removing config/app.
if [[ -n "$agent_bin" ]]; then
  echo "Cleaning up Home Assistant and MQTT entities..."
  "$agent_bin" --uninstall-cleanup "$support_dir/config.toml" || true
fi

# Reset TCC approvals before removing the app bundle so LaunchServices can resolve the bundle ID.
if command -v tccutil >/dev/null 2>&1; then
  tccutil reset All "$bundle_id" 2>/dev/null || true
fi

if command -v osascript >/dev/null 2>&1; then
  osascript -e 'tell application "System Events" to delete login item "HexaAgent"' 2>/dev/null || true
fi

if [[ -d "/Volumes/Install $app_name" ]]; then
  echo "Ejecting /Volumes/Install $app_name..."
  hdiutil detach -quiet "/Volumes/Install $app_name" || true
fi

for app_path in "/Applications/$app_name.app" "$HOME/Applications/$app_name.app"; do
  if [[ -e "$app_path" ]]; then
    if [[ -x "$lsregister" ]]; then
      "$lsregister" -u "$app_path" 2>/dev/null || true
    fi
    echo "Removing $app_path..."
    rm -rf "$app_path"
  fi
done

if [[ -e "$support_dir" ]]; then
  echo "Removing $support_dir..."
  rm -rf "$support_dir"
fi

launch_agent="$HOME/Library/LaunchAgents/$bundle_id.plist"
if [[ -e "$launch_agent" ]]; then
  echo "Removing $launch_agent..."
  rm -f "$launch_agent"
fi
defaults delete "$bundle_id" 2>/dev/null || true
prefs_plist="$HOME/Library/Preferences/$bundle_id.plist"
if [[ -e "$prefs_plist" ]]; then
  echo "Removing $prefs_plist..."
  rm -f "$prefs_plist"
fi

echo "HexaAgent uninstalled and cleaned."
