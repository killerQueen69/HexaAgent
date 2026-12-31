Name:           hexa-agent
Version:        %{version}
Release:        1%{?dist}
Summary:        Desktop controls, widgets, and plugins for Home Assistant
License:        MIT
Packager:       Hexa Tech <support@hexatech.homes>
Source0:        hexa-agent
Source1:        hexa-agent.desktop
Source2:        hexa-agent.svg
Source3:        LICENSE
Source4:        THIRD-PARTY-NOTICES.txt
Source5:        hexa-agent-widgets.tar.gz
Requires:       libayatana-appindicator-gtk3
Requires:       libnotify
Requires:       pulseaudio-utils
Requires:       playerctl
Requires:       coreutils
Requires:       glib2
Requires:       libsecret
Requires:       xdg-utils
Recommends:     xdotool
Recommends:     pipewire-utils
Recommends:     gstreamer1-plugins-base-tools
Suggests:       mpv

%description
Connect your computer to Home Assistant with entity shortcuts, native desktop
widgets, audio and media controls, hardware and presence sensors, remote power,
and sidecar plugins (Hexa-MicPrivacy, LocalSend, HexaFlow, Hexa-KVM).

%prep

%build

%install
install -Dpm0755 %{SOURCE0} %{buildroot}%{_bindir}/hexa-agent
install -Dpm0644 %{SOURCE1} %{buildroot}%{_datadir}/applications/hexa-agent.desktop
install -Dpm0644 %{SOURCE2} %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/hexa-agent.svg
install -Dpm0644 %{SOURCE3} %{buildroot}%{_licensedir}/hexa-agent/LICENSE
install -Dpm0644 %{SOURCE4} %{buildroot}%{_licensedir}/hexa-agent/THIRD-PARTY-NOTICES.txt
install -dm0755 %{buildroot}%{_datadir}/hexa-agent/widgets
install -dm0755 %{buildroot}%{_datadir}/plasma/plasmoids
tar -xzf %{SOURCE5} -C %{buildroot}%{_datadir}/hexa-agent/widgets
cp -R %{buildroot}%{_datadir}/hexa-agent/widgets/plasmoid/homes.hexatech.hexaagent \
  %{buildroot}%{_datadir}/plasma/plasmoids/

%preun
if [ "${1:-0}" -eq 0 ] && [ -x "%{_bindir}/hexa-agent" ]; then
  run_as_user() {
    user="$1"; uid="$2"; home="$3"; shift 3
    runtime_dir="/run/user/$uid"
    bus_addr=""
    [ -S "$runtime_dir/bus" ] && bus_addr="unix:path=$runtime_dir/bus"
    if [ "$(id -u)" -eq "$uid" ]; then
      if [ -n "$bus_addr" ]; then
        HOME="$home" XDG_RUNTIME_DIR="$runtime_dir" DBUS_SESSION_BUS_ADDRESS="$bus_addr" \
          timeout 20s "$@" >/dev/null 2>&1 || true
      else
        HOME="$home" XDG_RUNTIME_DIR="$runtime_dir" \
          timeout 20s "$@" >/dev/null 2>&1 || true
      fi
    elif command -v runuser >/dev/null 2>&1; then
      if [ -n "$bus_addr" ]; then
        runuser -u "$user" -- env HOME="$home" XDG_RUNTIME_DIR="$runtime_dir" \
          "DBUS_SESSION_BUS_ADDRESS=$bus_addr" timeout 20s "$@" >/dev/null 2>&1 || true
      else
        runuser -u "$user" -- env HOME="$home" XDG_RUNTIME_DIR="$runtime_dir" \
          timeout 20s "$@" >/dev/null 2>&1 || true
      fi
    else
      su -s /bin/sh "$user" -c \
        'export HOME="$1" XDG_RUNTIME_DIR="$2"; if [ -n "$3" ]; then export DBUS_SESSION_BUS_ADDRESS="$3"; fi; shift 3; exec timeout 20s "$@"' \
        sh "$home" "$runtime_dir" "$bus_addr" "$@" >/dev/null 2>&1 || true
    fi
  }
  cleanup_user_cfg() {
    dir=$(dirname "$4")
    if [ ! -f "$4" ] && [ ! -f "$dir/home-assistant.json" ]; then
      return 0
    fi
    run_as_user "$1" "$2" "$3" "%{_bindir}/hexa-agent" --upgrade-stop "$4"
    run_as_user "$1" "$2" "$3" "%{_bindir}/hexa-agent" --uninstall-cleanup "$4"
  }
  (getent passwd 2>/dev/null || cat /etc/passwd) | while IFS=: read -r user _ uid _ _ home _; do
    [ -n "$user" ] && [ -n "$uid" ] && [ -n "$home" ] && [ -d "$home" ] || continue
    cleanup_user_cfg "$user" "$uid" "$home" "$home/.config/HexaAgent/config.toml"
    if [ -n "${SUDO_USER:-}" ] && [ "$user" = "$SUDO_USER" ] \
      && [ -n "${XDG_CONFIG_HOME:-}" ] && [ "$XDG_CONFIG_HOME" != "$home/.config" ]; then
      cleanup_user_cfg "$user" "$uid" "$home" "$XDG_CONFIG_HOME/HexaAgent/config.toml"
    fi
  done
fi

%files
%license %{_licensedir}/hexa-agent/LICENSE
%license %{_licensedir}/hexa-agent/THIRD-PARTY-NOTICES.txt
%{_bindir}/hexa-agent
%{_datadir}/applications/hexa-agent.desktop
%{_datadir}/icons/hicolor/scalable/apps/hexa-agent.svg
%{_datadir}/hexa-agent/widgets
%{_datadir}/plasma/plasmoids/homes.hexatech.hexaagent
