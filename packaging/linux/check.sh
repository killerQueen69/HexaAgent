#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "Usage: $0 PACKAGE_PATH_WITHOUT_EXTENSION TARGET" >&2
  exit 2
fi

case "$2" in
  x86_64-unknown-linux-gnu) deb_arch=amd64; rpm_arch=x86_64; flatpak_arch=x86_64 ;;
  aarch64-unknown-linux-gnu) deb_arch=arm64; rpm_arch=aarch64; flatpak_arch=aarch64 ;;
  *) echo "Unsupported Linux target: $2" >&2; exit 2 ;;
esac

repo=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
icon=usr/share/icons/hicolor/scalable/apps/hexa-agent.svg
test "$(dpkg-deb -f "$1.deb" Package)" = "hexa-agent"
test "$(dpkg-deb -f "$1.deb" Architecture)" = "$deb_arch"
test "$(rpm -qp --qf '%{NAME}' "$1.rpm")" = "hexa-agent"
test "$(rpm -qp --qf '%{ARCH}' "$1.rpm")" = "$rpm_arch"
dpkg-deb -x "$1.deb" "$work"
cmp "$repo/assets/hexa-icons.svg" "$work/$icon"
test -x "$work/usr/bin/hexa-agent"
dpkg-deb -e "$1.deb" "$work/deb-control"
test -x "$work/deb-control/prerm"
rpm -qp --scripts "$1.rpm" | grep -q -- "--uninstall-cleanup"
mkdir "$work/rpm"
rpm=$(realpath "$1.rpm")
(cd "$work/rpm" && rpm2cpio "$rpm" | cpio -id --quiet "./$icon" "./usr/bin/hexa-agent")
cmp "$repo/assets/hexa-icons.svg" "$work/rpm/$icon"
test -x "$work/rpm/usr/bin/hexa-agent"

app_id=homes.hexatech.HexaAgent
flatpak_ref="app/$app_id/$flatpak_arch/stable"
ostree init --mode=archive --repo="$work/flatpak-repo" >/dev/null
flatpak build-import-bundle "$work/flatpak-repo" "$1.flatpak" >/dev/null
ostree cat --repo="$work/flatpak-repo" "$flatpak_ref" /metadata | grep -qx "runtime=org.gnome.Platform/$flatpak_arch/48"
ostree cat --repo="$work/flatpak-repo" "$flatpak_ref" /metadata | grep -qx "command=hexa-agent"
ostree ls --repo="$work/flatpak-repo" "$flatpak_ref" /files/bin/hexa-agent >/dev/null
ostree cat --repo="$work/flatpak-repo" "$flatpak_ref" "/export/share/icons/hicolor/scalable/apps/$app_id.svg" \
  | cmp - "$repo/assets/hexa-icons.svg"
