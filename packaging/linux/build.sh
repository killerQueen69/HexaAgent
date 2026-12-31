#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 5 ]]; then
  echo "Usage: $0 BINARY VERSION TARGET NOTICES OUTPUT_DIRECTORY" >&2
  exit 2
fi

binary=$1
version=$2
target=$3
notices=$4
output=$5
repo=$(cd "$(dirname "$0")/../.." && pwd)

[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "VERSION must be X.Y.Z" >&2; exit 2; }
case "$target" in
  x86_64-unknown-linux-gnu) deb_arch=amd64; flatpak_arch=x86_64; multiarch=x86_64-linux-gnu; platform=linux-x64 ;;
  aarch64-unknown-linux-gnu) deb_arch=arm64; flatpak_arch=aarch64; multiarch=aarch64-linux-gnu; platform=linux-arm64 ;;
  *) echo "Unsupported Linux target: $target" >&2; exit 2 ;;
esac
[[ $(dpkg --print-architecture) == "$deb_arch" ]] || {
  echo "Build $target on a matching Ubuntu runner" >&2
  exit 2
}
[[ -f $binary && -x $binary ]] || { echo "BINARY must be an executable file: $binary" >&2; exit 2; }
[[ -f $notices ]] || { echo "Notices file not found: $notices" >&2; exit 2; }
command -v dpkg-shlibdeps >/dev/null
command -v dpkg-deb >/dev/null
command -v rpmbuild >/dev/null
command -v desktop-file-validate >/dev/null
command -v flatpak >/dev/null

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$output"

desktop="$repo/packaging/linux/hexa-agent.desktop"
desktop-file-validate "$desktop"

debroot="$work/debian/hexa-agent"
icon_dir=usr/share/icons/hicolor/scalable/apps
mkdir -p "$debroot/DEBIAN" "$debroot/usr/bin" "$debroot/usr/share/applications" \
  "$debroot/$icon_dir" "$debroot/usr/share/doc/hexa-agent" \
  "$debroot/usr/share/hexa-agent/widgets/plasmoid" \
  "$debroot/usr/share/hexa-agent/widgets/gnome-extension" \
  "$debroot/usr/share/plasma/plasmoids"
install -m 0755 "$binary" "$debroot/usr/bin/hexa-agent"
install -m 0644 "$desktop" "$debroot/usr/share/applications/hexa-agent.desktop"
install -m 0644 "$repo/assets/hexa-icons.svg" "$debroot/$icon_dir/hexa-agent.svg"
install -m 0644 "$repo/LICENSE" "$debroot/usr/share/doc/hexa-agent/copyright"
install -m 0644 "$notices" "$debroot/usr/share/doc/hexa-agent/THIRD-PARTY-NOTICES.txt"
cp -R "$repo/packaging/linux/plasmoid/homes.hexatech.hexaagent" \
  "$debroot/usr/share/hexa-agent/widgets/plasmoid/"
cp -R "$repo/packaging/linux/plasmoid/homes.hexatech.hexaagent" \
  "$debroot/usr/share/plasma/plasmoids/"
cp -R "$repo/packaging/linux/gnome-extension/hexa-agent@hexatech.homes" \
  "$debroot/usr/share/hexa-agent/widgets/gnome-extension/"

printf 'Source: hexa-agent\n\nPackage: hexa-agent\nArchitecture: any\n' > "$work/debian/control"
shlib_depends=$(cd "$work" && dpkg-shlibdeps -O debian/hexa-agent/usr/bin/hexa-agent)
shlib_depends=${shlib_depends#shlibs:Depends=}
cat >"$debroot/DEBIAN/control" <<EOF
Package: hexa-agent
Version: $version
Section: utils
Priority: optional
Architecture: $deb_arch
Depends: $shlib_depends, libayatana-appindicator3-1, pulseaudio-utils, coreutils, libnotify-bin, libglib2.0-bin, playerctl, libsecret-tools, xdg-utils
Recommends: xdotool, pipewire-bin, ffmpeg | mpv | gstreamer1.0-plugins-base-apps
Maintainer: Hexa Tech <support@hexatech.homes>
Description: Desktop controls, widgets, and plugins for Home Assistant
 Connect your computer to Home Assistant with entity shortcuts, native widgets,
 audio/media controls, hardware/presence sensors, remote power, and sidecar
 plugins (Hexa-MicPrivacy, LocalSend, HexaFlow, Hexa-KVM).
EOF
install -m 0755 "$repo/packaging/linux/prerm.sh" "$debroot/DEBIAN/prerm"
# Use compression supported by debsigs on the release runner.
dpkg-deb --build --root-owner-group -Zxz "$debroot" "$work/hexa-agent.deb" >/dev/null
mv "$work/hexa-agent.deb" "$output/hexa-agent-$version-$platform.deb"

rpmbuild_top="$work/rpmbuild"
mkdir -p "$rpmbuild_top"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}
install -m 0755 "$binary" "$rpmbuild_top/SOURCES/hexa-agent"
install -m 0644 "$desktop" "$rpmbuild_top/SOURCES/hexa-agent.desktop"
install -m 0644 "$repo/assets/hexa-icons.svg" "$rpmbuild_top/SOURCES/hexa-agent.svg"
install -m 0644 "$repo/LICENSE" "$rpmbuild_top/SOURCES/LICENSE"
install -m 0644 "$notices" "$rpmbuild_top/SOURCES/THIRD-PARTY-NOTICES.txt"
tar -C "$repo/packaging/linux" -czf "$rpmbuild_top/SOURCES/hexa-agent-widgets.tar.gz" \
  plasmoid gnome-extension
rpmbuild --define "_topdir $rpmbuild_top" --define "version $version" \
  -bb "$repo/packaging/linux/hexa-agent.spec" >/dev/null
rpm=$(find "$rpmbuild_top/RPMS" -type f -name 'hexa-agent-*.rpm' -print -quit)
[[ -n $rpm ]] || { echo "rpmbuild did not produce an RPM" >&2; exit 1; }
mv "$rpm" "$output/hexa-agent-$version-$platform.rpm"

app_id=homes.hexatech.HexaAgent
flatpak_root="$work/flatpak-build"
flatpak_repo="$work/flatpak-repo"
flatpak_icon_dir="files/share/icons/hicolor/scalable/apps"
mkdir -p "$flatpak_root/files/bin" "$flatpak_root/files/lib" \
  "$flatpak_root/files/share/applications" "$flatpak_root/$flatpak_icon_dir" \
  "$flatpak_root/files/share/metainfo" "$flatpak_root/files/share/doc/hexa-agent" \
  "$flatpak_root/files/share/hexa-agent/widgets/plasmoid" \
  "$flatpak_root/files/share/hexa-agent/widgets/gnome-extension" \
  "$flatpak_root/var"

cat >"$flatpak_root/metadata" <<EOF
[Application]
name=$app_id
runtime=org.gnome.Platform/$flatpak_arch/48
sdk=org.gnome.Sdk/$flatpak_arch/48
command=hexa-agent
EOF

install -m 0755 "$binary" "$flatpak_root/files/bin/hexa-agent"
for tool in notify-send secret-tool playerctl; do
  tool_path=$(command -v "$tool")
  install -m 0755 "$tool_path" "$flatpak_root/files/bin/$tool"
done
# ponytail: host shims avoid bundling PulseAudio/systemd/X11 private libs (e.g. libapparmor/libsystemd).
for host_tool in pactl pw-dump loginctl systemctl xdotool; do
  cat >"$flatpak_root/files/bin/$host_tool" <<EOF
#!/bin/sh
exec flatpak-spawn --host $host_tool "\$@"
EOF
  chmod 0755 "$flatpak_root/files/bin/$host_tool"
done

for lib in \
  libayatana-appindicator3.so.1 \
  libayatana-indicator3.so.7 \
  libayatana-ido3-0.4.so.0 \
  libdbusmenu-gtk3.so.4 \
  libdbusmenu-glib.so.4 \
  libplayerctl.so.2 \
  libnotify.so.4
do
  lib_path="/usr/lib/$multiarch/$lib"
  [[ -f $lib_path ]] || { echo "Required shared library not found: $lib_path" >&2; exit 1; }
  cp -L "$lib_path" "$flatpak_root/files/lib/$lib"
done

sed "s/^Icon=hexa-agent$/Icon=$app_id/" "$desktop" \
  > "$flatpak_root/files/share/applications/$app_id.desktop"
desktop-file-validate "$flatpak_root/files/share/applications/$app_id.desktop"
install -m 0644 "$repo/assets/hexa-icons.svg" "$flatpak_root/$flatpak_icon_dir/$app_id.svg"
sed "s/@VERSION@/$version/g" "$repo/packaging/linux/$app_id.metainfo.xml" \
  > "$flatpak_root/files/share/metainfo/$app_id.metainfo.xml"
install -m 0644 "$repo/LICENSE" "$flatpak_root/files/share/doc/hexa-agent/LICENSE"
install -m 0644 "$notices" "$flatpak_root/files/share/doc/hexa-agent/THIRD-PARTY-NOTICES.txt"
cp -R "$repo/packaging/linux/plasmoid/homes.hexatech.hexaagent" \
  "$flatpak_root/files/share/hexa-agent/widgets/plasmoid/"
cp -R "$repo/packaging/linux/gnome-extension/hexa-agent@hexatech.homes" \
  "$flatpak_root/files/share/hexa-agent/widgets/gnome-extension/"

flatpak build-finish "$flatpak_root" \
  --command=hexa-agent \
  --share=network \
  --share=ipc \
  --socket=wayland \
  --socket=x11 \
  --socket=pulseaudio \
  --filesystem=xdg-config/autostart:create \
  --talk-name=org.kde.StatusNotifierWatcher \
  --talk-name=org.freedesktop.Notifications \
  --talk-name=org.freedesktop.secrets \
  --talk-name=org.mpris.MediaPlayer2.* \
  --talk-name=org.gnome.Mutter.IdleMonitor \
  --talk-name=org.freedesktop.ScreenSaver \
  --talk-name=org.freedesktop.Flatpak \
  --system-talk-name=org.freedesktop.login1 >/dev/null

flatpak build-export --arch="$flatpak_arch" "$flatpak_repo" "$flatpak_root" stable >/dev/null
flatpak build-bundle --arch="$flatpak_arch" \
  --runtime-repo=https://flathub.org/repo/flathub.flatpakrepo \
  "$flatpak_repo" "$work/hexa-agent.flatpak" "$app_id" stable >/dev/null
mv "$work/hexa-agent.flatpak" "$output/hexa-agent-$version-$platform.flatpak"
