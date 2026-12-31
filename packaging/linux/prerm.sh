#!/bin/sh
set -eu

# Run only on full package removal (deb: "remove", rpm: "0"), never on upgrade.
case "${1:-}" in
  remove|0) ;;
  *) exit 0 ;;
esac

[ -x /usr/bin/hexa-agent ] || exit 0

run_as_user() {
  user="$1"
  uid="$2"
  home="$3"
  shift 3
  runtime_dir="/run/user/$uid"
  bus_addr=""
  if [ -S "$runtime_dir/bus" ]; then
    bus_addr="unix:path=$runtime_dir/bus"
  fi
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
  user="$1"
  uid="$2"
  home="$3"
  cfg="$4"
  dir=$(dirname "$cfg")
  if [ ! -f "$cfg" ] && [ ! -f "$dir/home-assistant.json" ]; then
    return 0
  fi
  run_as_user "$user" "$uid" "$home" /usr/bin/hexa-agent --upgrade-stop "$cfg"
  run_as_user "$user" "$uid" "$home" /usr/bin/hexa-agent --uninstall-cleanup "$cfg"
}

passwd_entries() {
  if command -v getent >/dev/null 2>&1; then
    getent passwd || cat /etc/passwd
  else
    cat /etc/passwd
  fi
}

passwd_entries | while IFS=: read -r user _ uid _ _ home _; do
  [ -n "$user" ] && [ -n "$uid" ] && [ -n "$home" ] && [ -d "$home" ] || continue
  cleanup_user_cfg "$user" "$uid" "$home" "$home/.config/HexaAgent/config.toml"
  if [ -n "${SUDO_USER:-}" ] && [ "$user" = "$SUDO_USER" ] \
    && [ -n "${XDG_CONFIG_HOME:-}" ] && [ "$XDG_CONFIG_HOME" != "$home/.config" ]; then
    cleanup_user_cfg "$user" "$uid" "$home" "$XDG_CONFIG_HOME/HexaAgent/config.toml"
  fi
done

exit 0
