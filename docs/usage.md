# HexaAgent installation and configuration help

> Looking for a plain-language overview of the OS permissions HexaAgent uses and the automation, script, and MPD media player it creates in Home Assistant? See [Permissions and Home Assistant setup explained](permissions-and-home-assistant.md).

## Install with the terminal

Download the package from **Releases** and open a terminal in your downloads folder. Run the command for your Linux distribution. Replace the example filename with the file you downloaded.

```sh
# Ubuntu or a compatible distribution
sudo apt install ./hexa-agent-0.1.0-linux-x64.deb

# Fedora or a compatible distribution
sudo dnf install ./hexa-agent-0.1.0-linux-x64.rpm

# Any distribution with Flatpak (installs org.gnome.Platform//48 from Flathub if needed)
flatpak install ./hexa-agent-0.1.0-linux-x64.flatpak
```

If RPM signature verification requires a key, copy the **Public key** block from the matching GitHub release notes to `hexa-agent-release.asc`. Run `gpg --show-keys --fingerprint hexa-agent-release.asc` and compare the fingerprint against that release. Then run `sudo rpmkeys --import hexa-agent-release.asc` and retry the install. Each release includes a new OpenPGP key.

## Settings and error log

Look in the folder for your operating system (or click **Open log** when shown in the header to open `agent.log` directly). It contains host settings (`config.toml`), tray preferences (`tray.toml`), notification preferences (`notifications.toml`), theme preferences (`theme.toml`), Home Assistant connection settings (`home-assistant.json`), Home Assistant shortcut bindings (`ha-shortcuts.json`), plugin enablement (`plugins.toml`), installed sidecar plugins and their per-plugin data (`plugins/<id>/`), native widget bridge/state files (`widgets/`), and `agent.log` when HexaAgent has recorded errors.

Sensitive secrets — the Home Assistant access token, MQTT broker password, and auto-generated MPD password — are stored in your OS secret manager under the `HexaAgent` service (macOS Keychain, Windows Credential Manager, or Linux Secret Service via `secret-tool`), leaving the secret fields blank on disk. If the OS secret manager is unavailable, HexaAgent falls back to storing them in `home-assistant.json` and `config.toml`.

| System | Folder |
| --- | --- |
| Windows | `%LOCALAPPDATA%\HexaAgent` |
| macOS | `~/Library/Application Support/HexaAgent/` |
| Linux | `~/.config/HexaAgent/` or `$XDG_CONFIG_HOME/HexaAgent/` if you use a custom configuration directory (Flatpak: `~/.var/app/homes.hexatech.HexaAgent/config/HexaAgent/`) |

On Windows, paste the folder into File Explorer's address bar. On a Mac, use **Finder → Go → Go to Folder**. On Linux, open the folder in your file manager. Keep these files private because they contain connection details, plugin pairing secrets/rules, shortcut choices, and fallback credentials if the OS secret manager is unavailable.

## Home Assistant API setup

Ensure **HA features** is enabled in **Settings** (`host_features = true` in `config.toml`), then open **Connections → Home Assistant server**. Enter your server address and a long-lived access token. For a typical local server, use port `8123`, as in `homeassistant.local:8123`. HexaAgent defaults to HTTP for local addresses and HTTPS for public addresses or port `443`. Enter a full URL to use a specific scheme. Choose **Test connection** to check `/api/states`, then **Save connection** after the test succeeds.

Open **Shortcuts** in the sidebar to add or manage global keyboard shortcuts bound to Home Assistant entities. Adding one opens a searchable entity picker. Each Home Assistant shortcut has its own entity action, recorded keyboard combination, and per-shortcut **Notify** toggle.

The API connection supports actions for lights and switches (on, off, toggle), buttons (press), scenes (activate), scripts (run), and automations (run with their conditions). Sensors and binary sensors show their current value or status.

Door-sensor microphone privacy and local microphone mute controls are provided by the official **Hexa-MicPrivacy** sidecar plugin — see [Hexa-MicPrivacy](#hexa-micprivacy) below.

## Plugins

HexaAgent runs plugins as isolated sidecar processes using newline-delimited JSON (`protocol = 1`). Open **Plugins** (or **Manage plugins**) in the sidebar to browse the official catalog (`plugins-catalog.json` from GitHub Releases), install or update plugins in one click (HTTPS-only with SHA-256 verification), restart, enable/disable, uninstall, rescan local plugins, or open the `plugins/` folder. To point at a custom catalog URL, set `HEXA_PLUGINS_CATALOG_URL` (must use `https://`).

To run only plugins without Home Assistant, MQTT, or host mic/camera monitoring, choose **Plugins only** during onboarding or turn **HA features** off under **Settings**. Plugins that require Home Assistant (`ha_api`) pause automatically while **HA features** is off.

### Hexa-MicPrivacy

Install **Hexa-MicPrivacy** (`hexa-mic-privacy`) from **Plugins** for local microphone mute controls and automatic door-triggered privacy:

- **Global mute & tray controls**: Toggle system microphone mute from the tray menu or with the default global shortcut (**Ctrl+Shift+M**, configurable in the plugin UI). On macOS, hold **Fn** or **Globe** if needed for function keys. When muted, mute stays in effect across input device reconnects and restarts until released.
- **Door privacy**: Select a Home Assistant binary door sensor to mute microphones whenever the door opens and restore the previous mute state after the door stays closed for the configured release delay (0–60 seconds, default 3 seconds). An unavailable sensor on a reachable Home Assistant keeps microphones muted.
- **Switch desktop focus on open**: Optionally choose a running app, open window, or connected display to focus when the door opens, and enable **Return to previous app when the door closes** to restore your prior app once closure is confirmed. macOS desktop switching requires [permission to send keys](#macos-permission-to-send-keys); Windows and X11 window managers can deny background focus requests; Wayland does not support the window picker.
- **Temporary unmute & offline handling**: Enable **Allow unmute while the door is open** to permit manual unmute (via shortcut, tray, or MQTT) until the next door opening. If Home Assistant's WebSocket drops, **Hexa-MicPrivacy** falls back to REST polling; if Home Assistant is unreachable altogether, it releases the lock while keeping the current mute state.
- **Home Assistant MQTT entities**: Optionally exposes microphone mute switch, door privacy switch, status sensor, and plugin lifecycle switch under `hexa-agent/<node>/plugin/mic-privacy/...`.

### LocalSend

Install **LocalSend** (`hexa-localsend`) from **Plugins** for LAN file, folder, and text transfers compatible with LocalSend mobile and desktop apps:

- **Discovery & security**: Discovers peers over UDP multicast (`224.0.0.167:53317`, per-interface) and transfers over HTTPS TLS (default port `53317`), with manual IP/port entry, Favorites, optional PIN protection, **Quick Save** auto-accept, SHA-256 checksum verification, **Web Share**, clipboard send/auto-copy, and received-file notifications with quick actions.
- **Tray drop box**: Drag and drop files onto the HexaAgent tray icon on **macOS** or **Windows** to open a lightweight drop panel and pick a LocalSend peer directly.
- **OS right-click Share menu**: While LocalSend is enabled, HexaAgent registers native share actions automatically:
  - **macOS**: Finder right-click **Share** menu (`HexaLocalSendShare.appex` Share Extension) and **Services → Send with Hexa LocalSend**.
  - **Windows**: Explorer right-click **Send with Hexa LocalSend** (files and folders, per-user `HKCU` — no admin required) plus **Send to → Hexa LocalSend**.
  - **Linux**: Per-user right-click actions for KDE Dolphin (`kio/servicemenus`), GNOME Files (`nautilus/scripts`), and Cinnamon Nemo (`nemo/actions`).
- **Home Assistant MQTT entities**: Optionally exposes Receive, Quick Save, and plugin switches.

### HexaFlow

Install **HexaFlow** (`hexa-flow`) from **Plugins** for cross-platform IF-THEN file automation across watched folders:

- **Live watcher & safety**: Watches configured folders with a write-stability guard, supports **Dry Run** previews, **Run Now** sweeps, rule import/export, and action history/undo.
- **Conditions (`All` / `Any`)**: File extension (`extension_in`), filename match (`name_matches` — contains, starts/ends with, glob, regex), TV/movie media filename parsing (`media_parse`), screenshot detection (`is_screenshot`), PDF page count (`pdf_pages`), file size (`file_size`), file age (`file_age`), and OS platform (`platform_is`).
- **Actions**: `move`, `copy`, `rename` (with template tokens and collision policies), `move_to_trash`, `delete`, `extract_archive` (ZIP/tar.gz), `install_mac_dmg` (macOS), and `run_script` (direct executable + `args`, no shell interpolation, bounded timeout).
- **MCP server & one-shot CLI (AI rule authoring)**: The `hexa-flow` binary also ships a built-in zero-dependency stdio MCP server and CLI for inspecting schemas, dry-running candidate rules, and authoring rules safely (rules containing `delete` or `run_script` are saved disabled unless explicitly confirmed):

```sh
# Run stdio JSON-RPC 2.0 MCP server (enable MCP in HexaFlow settings first)
hexa-flow --mcp [--data-dir PATH]

# One-shot CLI invocation of any HexaFlow MCP tool
hexa-flow cli [--data-dir PATH] <tool> [json_args]
```

### Hexa-KVM

Install **Hexa-KVM** (`hexa-kvm`) from **Plugins** to share one physical mouse, keyboard, and clipboard across macOS, Windows, and Linux computers on your LAN:

- **Roles & edge crossing**: Set the computer with the physical mouse/keyboard to **Host** and remote computers to **Client**. Assign peers to **Left**, **Right**, **Top**, or **Bottom** screen edges (with `Auto` or explicit return edges on the client).
- **Encrypted wire protocol**: Control connections use self-signed TLS 1.3 with HMAC authentication derived from a shared pairing secret (default TCP/UDP port `4242`), and high-rate mouse motion datagrams are encrypted with ChaCha20-Poly1305.
- **Controls & hotkeys**: Supports a customizable pause/resume & emergency release hotkey (`Ctrl+Alt+Escape` by default), **Clipboard sync** (`On Switch`, `Continuous`, or `Off`), optional **Cmd/Ctrl swap** between macOS and Windows/Linux, and an optional Home Assistant MQTT switch.
- **Platform notes**: macOS uses CoreGraphics (`CGEventTap` / `CGEventPost`) and requires [permission to send keys](#macos-permission-to-send-keys); Windows uses Win32 hooks and `SendInput`; Linux uses X11 and `XTest` (Wayland native input capture is not supported).

## Native widgets

Turn on **Native widgets** under **Settings** (when **HA features** is on, or set `widgets_enabled = true` in `config.toml`) to run the authenticated localhost widget bridge (`widgets/bridge.json` on `127.0.0.1` with a per-session random bearer token). Widgets support Home Assistant `switch`, `light`, `input_boolean`, `button`, `scene`, `script`, `automation`, `sensor`, and `binary_sensor` entities.

- **macOS**: Uses the embedded `HexaAgentWidgets.appex` extension. Open macOS **Control Center** or **Edit Widgets** on your desktop and add HexaAgent controls or status widgets.
- **Windows 11**: Click **Register** beside **Native widgets** in **Settings** (or enable the Widgets task in the Windows installer) to register the Sparse MSIX package (`HexaAgentWidgets.msix`). Open the Windows 11 **Widgets Board** (`Win+W`) and pin customizable HexaAgent Adaptive Card widgets. Click **Unregister** in **Settings** to remove it.
- **Linux**: Click **Install** beside **Native widgets** in **Settings** to install the bundled **KDE Plasma 6 Plasmoid** (`homes.hexatech.hexaagent`) or **GNOME Shell Quick Settings** extension (`hexa-agent@hexatech.homes`) from `/usr/share/hexa-agent/widgets` (or `/app/share/hexa-agent/widgets` in Flatpak). For tiling window managers, Waybar, Polybar, or shell scripts, use the `hexa-agent widget` CLI:

```sh
hexa-agent widget list [--all] [--kind button|switch|sensor] [--json]
hexa-agent widget state <entity_id> [--json]
hexa-agent widget trigger <entity_id>
hexa-agent widget toggle <entity_id>
hexa-agent widget set <entity_id> <on|off>
hexa-agent widget refresh [--json]
hexa-agent widget watch [--json]
hexa-agent widget waybar <entity_id>
```

## Tray and desktop notifications

Open **Settings → Menu bar** (macOS) or **Settings → System tray** (Windows and Linux) to show or hide **Mic use**, **Camera use**, **MQTT status**, and **Home Assistant status**. Changes apply immediately and persist across restarts. Enabled plugins (such as **Hexa-MicPrivacy**, **LocalSend**, **HexaFlow**, and **Hexa-KVM**) can also add their own tray rows and status icons. Settings and Quit stay accessible. **MQTT status** and **Home Assistant status** default to showing only on error and can be switched to **Always show**; **HA** appears below **MQTT** when both are visible and follows the authenticated Home Assistant API connection.

**Camera use** works on macOS (CoreMediaIO), Windows (`ConsentStore\webcam`), and Linux (PipeWire and V4L2 `/proc`) and names active apps when the OS reports them. When a camera is active, the menu bar / system tray icon switches to a **red dot** (and an **orange dot** when an enabled microphone is in use). The row shows **Unknown app** if a camera is active and attribution is missing (for example, on macOS when capture started before HexaAgent). HexaAgent reads camera status without opening a stream.

Open **Settings → Desktop notifications → Configure** to toggle individual notification categories (*Microphone in use*, *Camera in use*, *Home Assistant shortcuts*, *Connection & auth issues*, *Remote commands & power*, *Plugins*) and optional **Alert sound** (off by default). Local alerts support interactive actions across platforms, such as opening **Connections** on auth errors, cancelling a remote shutdown countdown, or acting on received LocalSend files.

## Hardware sensors and session events

Open **Settings → HA Entities** to apply a preset (**Minimal**, **Recommended**, or **Everything** under **Quick presets**) or pick individual entities by group. Under **System health**, select battery percentage, AC power & charging, laptop lid state, CPU and GPU usage and temperature, RAM usage, system disk usage, or chip/chipset temperature, and set **Send every (seconds)** from 5 to 3600 (default 30 seconds). Diagnostic hardware, active window title, and network sensors are tagged with Home Assistant's `diagnostic` entity category so they stay off auto-generated dashboards.

- **macOS (Apple Silicon)**: reads CPU and GPU temperatures from component sensors or the System Management Controller; supported PMU die sensors provide a separate chip temperature.
- **Windows**: reads CPU/chipset/GPU temperatures via WMI/ACPI high-precision thermal zones, AMD/NVIDIA GPU APIs, and embedded official signed PawnIO modules (`AMDFamily17`, `IntelMSR`, `IntelPCHThermal`) via the optional read-only Windows sensor service when PawnIO is installed.
- **Linux**: reads thermal zones and hardware monitoring sensors from `/sys` and `/proc`.

Selected readings without a value appear as unknown or unavailable. Battery, AC power/charging (`binary_sensor.<node>_ac_power`, `binary_sensor.<node>_battery_charging`), and laptop lid (`binary_sensor.<node>_lid`, `on` = open, `off` = closed) discovery requires a supported reading on the host.

The **Activity & presence** picker under **Settings → HA Entities** controls desktop session events, the `binary_sensor.<node>_session_locked` lock-state sensor, **User idle & last active** sensors (`sensor.<node>_idle_time` in minutes and `sensor.<node>_last_active`), **Active application** (`sensor.<node>_active_app`), **Active window title** (`sensor.<node>_active_window`, an explicit opt-in privacy toggle; cleared while locked or suspended), **Network & Wi-Fi sensors** (`sensor.<node>_network_type`, `sensor.<node>_wifi_ssid`, `sensor.<node>_local_ip`), and **Desktop notifications from HA**. On macOS 14 and later, Apple redacts the Wi-Fi SSID unless Location Services is granted; HexaAgent omits redacted values rather than publishing `<redacted>`. The event entity reports `login`, `lock`, `unlock`, and `logout` (Windows) or `session_end` (macOS/Linux). Enable **Start at login** to report new sessions automatically.

- **Inbound desktop notifications** (**Settings → HA Entities → Activity & presence**): exposes `notify.<node>_notifications` and `event.<node>_notification_action`. Plain text payloads on `hexa-agent/<node>/notify/send` (including Home Assistant's `notify.send_message`) show a standard alert. When the Home Assistant API is connected, HexaAgent also auto-provisions `script.hexa_agent_<node>_notify` (**Notify HexaAgent `<Display>`**) with typed GUI fields (`message`, `title`, `subtitle`, `image`, `sound`, `tag`, `actions`) for the Automation editor, and removes it automatically when disabled. JSON payloads support `id`/`tag`, `title`, `subtitle`, `message`, `image` (`http://`/`https://` URL or relative Home Assistant `/api/...` path authenticated with your configured HA token only for the configured HA origin), `sound`, and up to 4 `actions` (`{id, title, reply?, placeholder?}`). Clicking a button, sending a reply, or dismissing emits an event (`action`, `reply`, or `dismissed`) on `hexa-agent/<node>/notify/event`.
- **Custom commands** (**Settings → Commands**, or under `[[custom_commands]]` in `config.toml`): explicit, opt-in allowlisted actions to open an `http`/`https` URL, run a direct executable with `args` and bounded `timeout_secs` without shell interpolation, or send a key combo. Each entry can be edited, tested locally (**Test**), removed, or toggled (**Expose**) in the **Commands** tab; each enabled entry is discovered as `button.<node>_cmd_<id>` and uses timestamped, non-retained replay-protected requests on `hexa-agent/<node>/commands/set` with results on `hexa-agent/<node>/commands/result`. Arbitrary remote command execution is never exposed.

For a Home Assistant automation that reacts to login, use the non-retained event topic and replace `mac` with the computer's MQTT node. Change the payload to `logout` or `session_end` for the relevant platform. [Home Assistant MQTT event](https://www.home-assistant.io/integrations/event.mqtt/)

```yaml
triggers:
  - trigger: mqtt
    topic: hexa-agent/mac/system/event
    value_template: "{{ value_json.event_type }}"
    payload: login
```

## Upgrade and uninstall

Before upgrading or uninstalling, close the door and check that the microphones restore if you use **Hexa-MicPrivacy** door protection. Turn off **Start at login** in **Settings** if uninstalling and choose **Quit HexaAgent**.

| System | Upgrade | Uninstall |
| --- | --- | --- |
| Windows | Run the new installer and choose whether HexaAgent should start when you sign in. | Use **Settings → Apps → Installed apps**. Uninstall automatically removes HexaAgent's MQTT entities, automations, scripts, owned Home Assistant entries, Windows 11 Widgets Sparse MSIX package, SendTo shortcut, and optional sensor service. |
| macOS | Drag the new copy into **Applications** and choose **Replace** if asked. Review **Start at login** after opening it. | Run `/Applications/HexaAgent.app/Contents/Resources/uninstall.sh` (or [uninstall.sh](../packaging/macos/uninstall.sh)) to remove the app, support folder, login item, and all Home Assistant / MQTT entities, automations, and scripts. |
| Linux | Install the new package from **Releases**. If the package manager already has a higher version, remove the installed package first. | Remove HexaAgent with your software installer, or run `sudo apt remove hexa-agent`, `sudo dnf remove hexa-agent`, or `flatpak uninstall homes.hexatech.HexaAgent`. DEB and RPM package removal automatically cleans up HexaAgent's MQTT entities, automations, scripts, and owned Home Assistant entries. |

Keep the settings folder to preserve your MQTT configuration, API credentials, Home Assistant shortcuts, installed plugins, and plugin settings.

## Computer power in Home Assistant

### Remote power commands

In HexaAgent, open **Settings → HA Entities → Power controls** and select **Power settings**. Configure the broker in **Settings → Connections**. Opt in to **Remote lock**, **Remote sleep**, **Remote display off**, **Remote restart**, or **Remote shutdown**, then save. HexaAgent checks permissions for newly enabled actions. On macOS, you can save Remote lock while approval is pending; sleep and display-off use `/usr/bin/pmset`, and shutdown/restart use System Events Automation. With MQTT discovery enabled, all MQTT power buttons appear under one **HexaAgent** device in Home Assistant.

| OS | Desktop requirements |
| --- | --- |
| Windows | HexaAgent runs in the signed-in interactive session. The user needs the Windows **Shut down the system** right. Windows can display its normal unsaved-work screen. |
| macOS | Grant [permission to send keys](#macos-permission-to-send-keys) for Lock and Automation access to **System Events** for shutdown. macOS may prompt about unsaved work during shutdown. |
| Linux | Use a systemd/logind desktop session that handles its lock signal. Shutdown requires logind/polkit authorization for the signed-in user. Active systemd shutdown inhibitors can block it. |

Keep the computer and Home Assistant clocks synchronized. Commands expire after 10 seconds. If a button is unavailable after a restart, sign in and ensure HexaAgent starts at login. Check `agent.log` for permission or OS errors. An accepted request means the OS action was submitted. Unsaved work, shutdown inhibitors, or local cancellation can still affect the outcome.

### Wake-on-LAN

Connect the **Home Assistant server** in HexaAgent using an administrator's long-lived token. In **Settings → HA Entities → Power controls**, select **Power settings** and turn on **Wake on LAN**. HexaAgent fills **Wake MAC** from a detected adapter when possible. Change it if another adapter receives your wake packets. You can leave **Broker address** blank when using Wake by itself.

Saving creates or reuses Home Assistant's built-in Wake on LAN button. Home Assistant sends the magic packet even when HexaAgent is offline. HexaAgent advertises the same adapter MAC on its MQTT device. Home Assistant Core 2026.8 and later represent the native Wake integration and the MQTT controls as separate device entries for the same physical computer. Wake and Shutdown are separate buttons. Shutdown availability updates through MQTT as HexaAgent connects and disconnects. [Home Assistant Wake on LAN](https://www.home-assistant.io/integrations/wake_on_lan/) · [Home Assistant device registry changes](https://contributors.home-assistant.io/blog/2026/07/21/device-registry-single-config-entry/)

Turn **Wake on LAN** off and save to remove an entry HexaAgent created. Existing Home Assistant entries are reused and kept. If you change Home Assistant servers, disable Wake and the combined power switch on the original server first. An upgrade clears legacy MQTT Wake discovery and any retained wake packet when it connects to the broker. If you previously installed the HexaAgent wake YAML package, you can remove its include after the native button appears.

Enable Wake-on-LAN for the intended adapter in firmware and OS settings where supported. Test wake on your network and from the power states you intend to use. For macOS, check **Wake for network access**. For Windows, wake from a full shutdown depends on firmware and NIC support. [Apple Wake for network access](https://support.apple.com/guide/mac-help/mh27905/mac) · [Windows power states](https://learn.microsoft.com/en-us/windows/win32/power/system-power-states)

### Combined MQTT Power switch

In **Settings → HA Entities → Power controls**, select **Power settings** and enable **Wake on LAN** and **Remote shutdown**, then enable **Combined power switch**. HexaAgent uses your existing administrator token to create one Home Assistant automation when you save. It listens for the switch's MQTT Wake command and presses the native Wake button, using the button's configured adapter and broadcast options. MQTT discovery puts **Power** beside Microphone, Lock, and Shutdown on the HexaAgent device. The separate buttons remain available.

**On** wakes the computer even if the agent is offline. **Off** requests graceful shutdown. The switch follows HexaAgent's MQTT availability, so it can stay off after waking until the agent connects. Turning **Combined power switch** off, or disabling Wake or Shutdown, removes the switch and the automation HexaAgent created. Home Assistant must be connected to the same MQTT broker and support MQTT switch command templates. [Home Assistant MQTT switch](https://www.home-assistant.io/integrations/switch.mqtt/)

## Speaker and media controls in Home Assistant

Connect the broker under **Connections**, then choose entities under **HA Entities → Microphone & camera** and **Sound & media**. **Speaker mute** and **Speaker volume** (0–100%) control the default output. These controls report OS state and become unavailable when the current output lacks support for them. (The Home Assistant microphone mute switch is provided by the **Hexa-MicPrivacy** plugin.)

Enable **Microphone use** and **Camera use** (macOS, Windows, and Linux) under **Settings → HA Entities → Microphone & camera** to add read-only binary sensors to the same HexaAgent device. Trigger automations when a sensor turns `on` or `off`. For app-specific automations, trigger on changes to its `apps` attribute. That attribute is a list of active app names, or bundle IDs if macOS supplies only an ID. An active sensor can have an empty list when no app is identified. `attribution_complete` reports whether all detected capture clients were identified. The sensors are off by default. Enabling a sensor shares its app names with your broker and Home Assistant.

For example, with the default Mac node `mac`, check whether Photo Booth is using the camera with `{{ 'Photo Booth' in (state_attr('binary_sensor.mac_camera_use', 'apps') or []) }}`. Use your actual entity ID if Home Assistant assigned a different one. [MQTT binary sensor](https://www.home-assistant.io/integrations/binary_sensor.mqtt/)

Enable **Playback buttons** to use **Play/Pause**, **Previous track**, or **Next track** with a compatible player, or enable **Media player** to expose a native Home Assistant `media_player.<node>_media_player` entity with zero custom components, zero YAML, and zero automations. When **Media player** is enabled, HexaAgent starts a password-protected built-in Music Player Daemon (MPD) server on `mpd_port` (default `6600`, auto-generating a 128-bit password stored in your OS keychain), automatically registers Home Assistant's built-in **MPD** integration when the Home Assistant API is connected, renames the MPD device/entity to match your computer, syncs its Home Assistant area, and links the MPD device directly from the MQTT **HexaAgent** device page (`Visit` link) alongside `sensor.<node>_media_player`. You can also play audio, TTS announcements, and alerts directly through your computer's speakers using Home Assistant's `media_player.play_media` or `tts.speak` actions targeting `media_player.<node>_media_player` (MP3, WAV, M4A, AAC, FLAC, and supported formats via `/usr/bin/afplay` on macOS, Windows Media Foundation on Windows, and PipeWire/PulseAudio/GStreamer/FFmpeg/mpv on Linux; while idle, controls fall back to desktop playback). Windows uses the current system media session (GSMTC). On macOS, grant [permission to send keys](#macos-permission-to-send-keys) for HID media keys; Now Playing metadata is read from running players (Spotify, Music, TV, VLC, supported browsers) with CoreAudio active-output fallback. Linux uses `playerctl` with a running MPRIS player. Check `agent.log` if a command or MPD registration fails.

### macOS permission to send keys

Open **System Settings → Privacy & Security** and enable HexaAgent under **Device Control and Data Access** on macOS 27.0–27.2, **System & App Protection Override** on macOS 27.3 and later, or **Accessibility** on earlier macOS versions.

## MQTT reference

First-run setup and **Settings → HA Entities** let you apply a preset (**Minimal**, **Recommended**, **Everything**) or choose individual entities by group. New profiles start with exposure off. Existing profiles keep their saved choices. Hiding an entity removes its retained discovery after reconnecting and disables its remote commands. In `config.toml`, a value under `[entities]` overrides the legacy group setting for that entity.

Quit HexaAgent before editing its [configuration file](../config.example.toml) by hand. When using TLS, enable `tls` and enter the broker's TLS port. The optional `tls_ca_file` accepts an absolute path to a PEM certificate or a path relative to `config.toml`. The default uses the operating system trust store. On macOS and Linux, restrict the config file to your account with `chmod 600 config.toml`.

On macOS, HexaAgent supports TLS 1.2 and 1.3. macOS verifies the broker certificate and hostname, including when you supply a custom CA.

Use a unique `node` for each computer. The defaults are `pc`, `mac`, and `linux`. For additional computers on the same OS, set a distinct node in `config.toml` before connecting to MQTT. Use lowercase letters, digits, and underscores. HexaAgent uses these topics with Home Assistant's default MQTT discovery prefix. Home Assistant shortcuts and door privacy use the REST and WebSocket APIs.

| HexaAgent access | Topic |
| --- | --- |
| Read (core) | `homeassistant/status` |
| Write (core) | `hexa-agent/<node>/availability` |
| Read for speaker and media controls | `hexa-agent/<node>/playback/set` |
| Write for speaker and media controls | `hexa-agent/<node>/playback/state`, `hexa-agent/<node>/playback/result`, `hexa-agent/<node>/media_player/state`, and discovery for `number/*_speaker_volume`, `switch/*_speaker_mute`, `button/*_media_*`, and `sensor/*_media_player` under `homeassistant/` |
| Write for usage sensors | `hexa-agent/<node>/microphone_use/state`, `hexa-agent/<node>/camera_use/state`, and `homeassistant/binary_sensor/hexa_agent_<node>_{microphone_use,camera_use}/config` |
| Read with remote actions enabled | `hexa-agent/<node>/power/set` |
| Write with remote actions configured | `hexa-agent/<node>/power/result`, `homeassistant/button/hexa_agent_<node>_{lock,sleep,display_off,restart,shutdown}/config` |
| Write with Wake configured | `homeassistant/switch/hexa_agent_<node>_power/config` and legacy cleanup on `hexa-agent/<node>/wake/config` and `homeassistant/button/hexa_agent_<node>_wake/config` |
| Write for system sensors, session state, and idle time | `hexa-agent/<node>/system/state`, `hexa-agent/<node>/system/event`, `hexa-agent/<node>/session/state`, `homeassistant/sensor/hexa_agent_<node>_<metric>/config` for each hardware metric plus `idle_time` and `last_active`, `homeassistant/binary_sensor/hexa_agent_<node>_{ac_power,battery_charging,lid,session_locked}/config`, and `homeassistant/event/hexa_agent_<node>_session/config` |
| Write for active window and network sensors | `hexa-agent/<node>/active_window/state`, `hexa-agent/<node>/network/state`, and `homeassistant/sensor/hexa_agent_<node>_{active_app,active_window,network_type,wifi_ssid,local_ip}/config` |
| Read/Write for inbound notifications | Read `hexa-agent/<node>/notify/send`; write `hexa-agent/<node>/notify/event`, `homeassistant/notify/hexa_agent_<node>/config`, and `homeassistant/event/hexa_agent_<node>_notification_action/config` |
| Read/Write for opt-in custom commands | Read `hexa-agent/<node>/commands/set`; write `hexa-agent/<node>/commands/result` and `homeassistant/button/hexa_agent_<node>_cmd_<id>/config` |
| Read/Write for HA-capable plugins | Read `hexa-agent/<node>/plugin/<plugin_id>/<entity_id>/set`; write `hexa-agent/<node>/plugin/<plugin_id>/<entity_id>/state` and `homeassistant/<component>/hexa_agent_<node>_plugin_<plugin_id>_<entity_id>/config` |

If your broker uses access control lists, grant Home Assistant write access to the power command topic for each computer it should control. The Power automation also needs read access to that topic. Reserve publish access to the power command topic for trusted Home Assistant credentials. Allow reciprocal access to the remaining topics as needed (including `hexa-agent/<node>/plugin/+/+/set` if you use plugin MQTT entities). Send commands without retention. Control state, availability, and discovery are retained. System samples and session events are published without retention.

MQTT power controls use Home Assistant's `command_template` support. HexaAgent drops expired, duplicate, and retained deliveries. Remote shutdown waits 5 seconds and shows a desktop notification with a **Cancel** button before powering off. Power results are best effort on `hexa-agent/<node>/power/result` and carry the action, timestamp ID, and an `accepted`, `cancelled`, `failed`, or `busy` status. When editing `config.toml` by hand, set a previously enabled remote action to `false` to clear its retained configuration.

The shared `availability` topic reports the agent's MQTT connection.

On `playback/set`, publish `VOLUME 42` for 42%, or use `MUTE ON` and `MUTE OFF`. Use QoS 0 for `PLAY`, `PAUSE`, `STOP`, `PLAY_PAUSE`, `PREVIOUS`, and `NEXT`. The retained `playback/state` payload contains `volume` (0–100) and `muted` (boolean). A field is `null` when its control is unavailable. Transport results are sent without retention to `playback/result` and contain the `action` and an `accepted`, `failed`, or `busy` status.

## Performance benchmarks

Cross-platform benchmarks were measured on stripped LTO release binaries (`hexa-agent` `0.1.0` builds, `[profile.release]` `opt-level = "s"`) using an isolated config directory per scenario and local loopback mock Home Assistant (HTTP REST + WebSocket `subscribe_entities`) and MQTT 3.1.1 servers so results reflect real application overhead without external network jitter.

### Test environments

| Platform | OS & Kernel | CPU & RAM | Display / Audio stack | Binary size |
| --- | --- | --- | --- | --- |
| **macOS (ARM64)** | macOS 27.2 (`Darwin 27.2.0`) | Apple M3 Pro (11 cores), 18 GiB RAM | Native AppKit / IOSurface / CoreAudio / CoreMediaIO | **4.41 MiB** (`4,620,240` B) |
| **Windows 11 (x64)** | Windows 11 `10.0.26300` | AMD Ryzen 7 3700X (16 threads), 16 GiB RAM | Interactive Console Session 1 (Win32 / DWM / Core Audio) | **3.74 MiB** (`3,924,992` B) |
| **Linux (x64, WSL2)** | Ubuntu 24.04 (`6.6.87.2-microsoft-standard-WSL2`) | AMD Ryzen 7 3700X (16 vCPU), 7.7 GiB RAM | WSLg X11/Wayland (`GTK3` + `dbus-run-session`) + PulseAudio (`RDPSource`/`RDPSink`) | **4.16 MiB** (`4,365,424` B) |

### Memory metrics note

Each OS exposes different primary process memory accounting:
- **macOS**: Physical Footprint (`proc_pid_rusage` `ri_phys_footprint`, matching Activity Monitor) alongside `RSS` (which includes shared dyld/AppKit frameworks).
- **Windows**: Private Working Set (`PROCESS_MEMORY_COUNTERS_EX2.PrivateWorkingSetSize`, matching Task Manager "Memory") alongside Private Commit (`PrivateUsage`) and total Working Set (`WorkingSetSize`).
- **Linux**: Proportional Set Size (`PSS` from `/proc/<pid>/smaps_rollup`) alongside `VmRSS` and anonymous private memory (`RssAnon`).

CPU percentage is computed from exact cumulative OS process CPU time deltas divided by elapsed wall time (`cpu_seconds / duration_s × 100`), sampled at 1 s intervals after a 5 s startup warm-up.

### 1. Local-only idle (`--background`, 30 s steady-state)

![HexaAgent 0.1.0 cross-platform resource summary graph](../assets/benchmarks/cross-platform-overview.svg)

<details><summary>Detailed numbers (local-only idle)</summary>

| Metric | macOS (ARM64) | Windows 11 (x64) | Linux WSL2 (x64) |
| --- | --- | --- | --- |
| **Avg CPU %** (total CPU s / 30 s) | **0.007%** (0.0022 s) | **0.00%** (0.000 s) | **0.00%** (0.000 s) |
| **Peak / p95 1 s CPU %** | 0.11% / 0.05% | 0.00% / 0.00% | 0.00% / 0.00% |
| **Primary RAM** (median / peak) | **17.99 MiB** / 18.14 MiB | **2.96 MiB** / 2.96 MiB | **18.33 MiB** / 18.33 MiB |
| **RSS / Working Set** (median / peak) | 82.42 MiB / 82.58 MiB | 28.49 MiB / 28.49 MiB | 25.54 MiB / 25.54 MiB |
| **Extra RAM breakdown** | 0.0 idle wakeups/s | 4.63 MiB Private Commit | 4.06 MiB `RssAnon` |
| **Threads** (median / peak) | 10 / 14 | 18 / 18 | 14 / 14 |
| **Open FDs / Handles** (median / peak) | 45 / 45 FDs | 394 / 396 handles | 19 / 21 FDs |
| **Graceful shutdown (`--upgrade-stop`)** | 76.7 ms | 28.1 ms | 62.9 ms |

</details>

### 2. Connected idle (HA WebSocket + MQTT + all 26 entities @ 30 s + MPD, 30 s)

<details><summary>Detailed numbers (connected idle)</summary>

| Metric | macOS (ARM64) | Windows 11 (x64) | Linux WSL2 (x64) |
| --- | --- | --- | --- |
| **Avg CPU %** (total CPU s / 30 s) | **0.211%** (0.0634 s) | **0.052%** (0.0156 s) | **0.133%** (0.040 s) |
| **Peak / p95 1 s CPU %** | 3.63% / 0.69% | 1.54% / 0.00% | 3.00% / 1.00% |
| **Primary RAM** (median / peak) | **18.58 MiB** / 18.70 MiB | **8.81 MiB** / 8.92 MiB | **21.97 MiB** / 21.98 MiB |
| **RSS / Working Set** (median / peak) | 84.05 MiB / 84.17 MiB | 38.27 MiB / 38.39 MiB | 29.84 MiB / 29.84 MiB |
| **Extra RAM breakdown** | 2.0 idle wakeups/s | 11.59 MiB Private Commit | 4.50 MiB `RssAnon` |
| **Threads** (median / peak) | 17 / 20 | 27 / 27 | 18 / 18 |
| **Open FDs / Handles** (median / peak) | 45 / 45 FDs | 581 / 581 handles | 25 / 25 FDs |
| **MQTT online + HA WS subscribe** | 251.4 ms (86 init msgs) | 118.6 ms (85 init msgs) | 296.5 ms (83 init msgs) |
| **Graceful shutdown (`--upgrade-stop`)** | 76.9 ms | 30.3 ms | 62.6 ms |

</details>

### 3. User-behavior lifecycle (connected tray → open/close Settings twice → door/mic/MPD/commands → settle)

This scenario mimics real daily use in one continuous connected session: start in `--background` tray mode, open Settings via single-instance Focus IPC, close Settings, re-open and close Settings a second time (checking memory reclamation and leak stability), trigger a Home Assistant WebSocket door open/close privacy cycle, toggle the microphone via MQTT, serve 200 MPD client requests (`ping`/`status`/`currentsong`/`outputs`), execute 10 allowlisted MQTT custom commands (`commands/set` → `commands/result`), and settle back to idle.

![User-behavior lifecycle memory trajectory graph](../assets/benchmarks/lifecycle-memory.svg)

![HexaAgent 0.1.0 latency and responsiveness graph](../assets/benchmarks/latency-responsiveness.svg)

<details><summary>Detailed numbers (lifecycle RAM & operation latencies)</summary>

| Metric | macOS (ARM64) | Windows 11 (x64) | Linux WSL2 (x64) |
| --- | --- | --- | --- |
| **Baseline connected `--background` RAM** | 18.61 MiB | 8.83 MiB | 21.98 MiB |
| **Single-instance Focus IPC latency** | 95.4 ms | 22.1 ms | 45.5 ms |
| **Settings UI open #1 RAM** (delta over bg) | **33.06 MiB** (+14.45 MiB) | **13.30 MiB** (+4.47 MiB) | **24.27 MiB** (+2.28 MiB) |
| **After close #1 RAM** (delta over bg) | 33.19 MiB (+14.58 MiB) | **9.58 MiB** (+0.75 MiB) | **22.93 MiB** (+0.94 MiB) |
| **Settings UI open #2 → close #2 RAM** | 33.16 → 33.53 MiB | 9.90 → 10.01 MiB | 24.22 → 24.22 MiB |
| **Post-activity settled RAM / CPU %** | **33.86 MiB** / 0.76% | **10.03 MiB** / **0.00%** | **22.93–24.22 MiB** / **0.00%** |
| **HA door open → mic mute** | **21.52 ms** | **16.07 ms** | **162.81 ms** (WSLg) |
| **HA door close → mic restore** | **3,024.3 ms** (+24 ms) | **3,154.7 ms** (+155 ms) | **3,043.4 ms** (+43 ms) |
| **MQTT mic toggle RTT** | 25.16–25.22 ms | 13.26–33.01 ms | 35.39–68.55 ms |
| **MPD RTT** (200 reqs: p50 / p95 / max) | **0.13 ms** / 0.30 ms / 0.40 ms | **0.15 ms** / 0.29 ms / 0.39 ms | **0.22 ms** / 0.31 ms / 0.35 ms |
| **MQTT custom command RTT** (p50 / max) | **0.88 ms** / 56.07 ms | **0.27 ms** / 110.29 ms | **0.35 ms** / 52.11 ms |
| **CLI `--version` cold latency** (median of 5) | 5.74 ms | 15.45 ms | 11.91 ms |

</details>

### 4. Active stress (30 s, 5 s telemetry + 2,000 MPD requests)

Sustained background workload at maximum hardware telemetry frequency (`metric_interval_secs = 5`) with 2,000 continuous MPD client requests (`ping`/`status`/`currentsong`/`outputs`) over 30 s.

<details><summary>Detailed numbers (active stress)</summary>

| Metric | macOS (ARM64) | Windows 11 (x64) | Linux WSL2 (x64) |
| --- | --- | --- | --- |
| **Avg CPU %** (total CPU s / 30 s) | **0.941%** (0.2825 s) | **0.104%** (0.0312 s) | **0.467%** (0.140 s) |
| **Peak / p95 1 s CPU %** | 4.56% / 4.49% | 1.54% / 1.54% | 4.00% / 1.00% |
| **Primary RAM** (median / peak) | **18.64 MiB** / 18.74 MiB | **9.02 MiB** / 9.03 MiB | **25.79 MiB** / 25.80 MiB |
| **RSS / Working Set** (median / peak) | 84.09 MiB / 84.19 MiB | 38.52 MiB / 38.53 MiB | 34.68 MiB / 34.69 MiB |
| **Threads** (median / peak) | 18 / 21 | 28 / 28 | 21 / 22 |
| **Open FDs / Handles** (median / peak) | 45 / 45 FDs | 587 / 587 handles | 28 / 30 FDs |
| **Total MPD requests served** | 2,000 | 2,000 | 2,000 |
| **Graceful shutdown (`--upgrade-stop`)** | 73.6 ms | 30.2 ms | 62.4 ms |

</details>

### 5. Plugin UI stress, memory profiling, and edge-case verification (macOS ARM64)

Measured on macOS ARM64 (Apple M3 Pro, LTO release builds with debug symbols for `leaks`) using a local programmatic UI harness driving the real `hexa-agent` desktop event loop, `SetupDialog`, and both sidecar plugins (`hexa-flow` and `hexa-localsend`) with **3.0 s settle dwell windows** after each phase so OS virtual-memory accounting (`footprint`), `RSS`, open FDs (`lsof`), thread counts, and live Rust heap allocations reflect steady-state memory.

#### Workloads exercised
- **Host UI & plugin switching**: 15 sustained cycles across `Plugins`, `HexaFlow`, `LocalSend`, `Network`, and `Tray`, dark/light mode toggles, scroll, multi-frame redraws, and dialog open/close cycles.
- **HexaFlow (25 active rules running simultaneously across 2 watched folders)**: live filesystem watcher batch of 204 mixed files (invoices/receipts regex rules, CSV/glob rules, screenshots, 10 small PDFs, 2 × 10 MiB large PDFs, 10 ZIP archives extracted, 30 media-parsed files with custom junk words, 2 × 6 MiB binaries), followed by a 500-file `Dry Run` + `Run Now` batch and 20 UI rule-editor/discard/tab/pause-resume cycles.
- **LocalSend (real TLS transfers against an independent local `hexa-localsend` peer)**: outbound and inbound **50 MiB** big files, **2 × (3 × 8 MiB)** medium-file batches, **200 small files** outbound folder transfer + **100 small files** inbound session, SHA-256 mismatch error handling, port switches, and 20 rapid peer-refresh bursts, plus a separate **5-round sustained plateau test** (5 × 30 MiB + 5 × 100 small files = 150 MiB / 500 files).

#### Before vs. after summary

![Plugin stress and edge-case profiling before vs. after graph](../assets/benchmarks/plugin-stress-before-after.svg)

<details><summary>Detailed numbers (plugin stress before vs. after)</summary>

| Metric / Edge Case | Before fixes | After fixes | Delta / Status |
| --- | --- | --- | --- |
| **Host `PluginPageState` stale drafts / edits** (20 UI edit cycles) | `21` drafts / `65` edits (`138` at 30 cycles) | **`0` drafts / `0` edits** | Fixed unbounded map leak & stale-draft carryover |
| **Host settled idle after closing dialog** (`t+4 s`) | `31.00 MiB` fp / `170 KiB` live heap | **`30.00 MiB` fp / `170 KiB` live heap** | Cleanly returns within `+4 KiB` of startup (`166 KiB`) |
| **HexaFlow live watcher on symlinked paths** (204 files, 25 rules) | `0` processed (`204` left in watch) | **`274` output files** (194 matched + ZIP unpack) | Fixed canonical path mismatch (`/var` ↔ `/private/var`) |
| **HexaFlow peak / post-task footprint** (25 rules + 2 × 10 MiB PDFs + sweeps) | `14.00 MiB` (`20.1 MiB` RSS) | **`4.09 MiB` peak → `3.95 MiB` settled** (`9.78 MiB` RSS) | **-71.8% (-10.05 MiB)** via 64 KiB streaming PDF scan + macOS `mmap`/`munmap` |
| **HexaFlow 500-file `Dry Run` NDJSON size** (limit `256 KiB`) | `244,855 B` (93.4% of limit) | **`52,228 B`** (capped at 100 rows + total) | **-78.7%**, prevents >256 KiB NDJSON UI drops |
| **LocalSend checksum mismatch (`400`) → next `prepare-upload`** | **`409 Conflict`** (server wedged) | **`200 OK`** (slot released immediately) | Fixed permanent active-session wedge on upload error |
| **LocalSend 50 MiB outbound TLS / 200 small files outbound** | `0.32 s` / timed out poller | **`0.27 s`** (~185 MB/s) / **`0.12 s`** (200/200) | Clamped per-file I/O buffers (`4–256 KiB`) & shared client |
| **LocalSend peak / post-task footprint** (50 MiB out + 50 MiB in + 200 small) | `5.78 MiB` flat (`8.48 MiB` RSS) | **`4.30 MiB` peak → `3.25 MiB` settled** (`6.02 MiB` RSS) | **-43.8% (-2.53 MiB)**; drops `-1.05 MiB` right after transfer via `mmap`/`munmap` |
| **macOS `leaks` check** (`hexa-agent`, `hexa-flow`, `hexa-localsend`) | `0 leaks / 0 B` | **`0 leaks / 0 B`** across all 3 processes | Verified zero native/Rust heap leaks |

</details>

#### Issues found and fixed
- **Host plugin UI (`src/desktop/setup_dialog/plugin_page.rs`, `setup_dialog.rs`)**: Stopped inserting unfocused `TextInput` widgets into `PluginPageState.edits` during paint, and pruned `drafts`, `edits`, `focused_input`, and `open_select` whenever a plugin's `UiDocument` removes those control IDs.
- **HexaFlow (`plugins/hexa-flow/src/pdf.rs`, `watcher.rs`, `engine.rs`, `media.rs`, `ui.rs`, `main.rs`)**: Replaced 4–8 MiB whole/half-file PDF buffers with a single reusable 64 KiB overlapping stream scanner (256 KiB head/tail fast path); matched canonical symlink roots in `folder_id_for_path` so macOS/Linux FSEvents on symlinked folders trigger live rules; capped `DryRunResult` to 100 displayed items with total count so large folders cannot exceed the 256 KiB NDJSON line limit; cached custom media `junk_words` regexes in a 64-entry bounded `RegexCache`; capped/shrunk watcher `pending`/`suppress` maps; drained `run_script_safe` stderr concurrently to prevent >64 KiB pipe deadlocks; added macOS `MmapThresholdAllocator` (`>= 16 KiB` via `mmap`/`munmap`) since macOS `xzone_malloc` ignores `malloc_zone_pressure_relief` (`4.09 MiB` peak → **`3.95 MiB`** settled).
- **LocalSend (`plugins/hexa-localsend/src/server.rs`, `discovery.rs`, `client.rs`, `main.rs`)**: Cleared `ServerShared.active` immediately on upload stream, checksum, text-limit, and finalize failures and added a 60 s idle session timeout (`expire_stale_session`); added `ServerEvent::OfferExpired` so timed-out manual offers clear the UI; added a 10 s TLS handshake timeout and 32-connection semaphore to the HTTPS server; reused one shared unpinned `reqwest::Client` across multicast replies, peer refreshes, and liveness ticks with an 8-probe concurrency cap; cancelled announce bursts on network restart; clamped per-file stream/write buffers to `4–256 KiB`; bounded peer map (128) and deduplicated/bounded send queue (2,000) with `shrink_to_fit()` on clear; deduplicated redundant `Status` emissions; added macOS `MmapThresholdAllocator` (`>= 16 KiB` via `mmap`/`munmap`) so transfer/TLS burst buffers return immediately to the kernel (`4.30 MiB` peak → **`3.25 MiB`** settled).

### 6. Realistic user-session UI rendering & 3-plugin profiling (macOS ARM64)

Measured on the installed, ad-hoc signed `/Applications/HexaAgent.app` bundle (`0.1.0` LTO release) and all three installed sidecar plugins (`hexa-flow`, `hexa-localsend`, `hexa-mic-privacy`) via `HEXA_UI_PROBE_SOCK` in an isolated config workspace: 10 s cold background idle, opening the dialog and benchmarking 25-frame software redraws across all 12 host and plugin pages, dark/light toggling and scrolling, live 86-file HexaFlow sorting across 20 rules (invoices/receipts/CSV/screenshots, 2 × 10 MiB PDFs, 6 ZIP extractions, media parsing) + 80-file Dry Run / Run Now + rule editor cycles, LocalSend TLS transfers (8 MiB, 50 MiB, 50 small files out + 50 MiB in), MicPrivacy tab/settings/toggle/input navigation, plugin disable/re-enable/restart, `leaks` on all 4 processes, and 8 s post-close idle settle.

#### Before vs. after summary (installed build)

![UI rendering and 3-plugin user-session profiling before vs. after graph](../assets/benchmarks/ui-rendering-before-after.svg)

<details><summary>Detailed numbers (UI rendering & 3-plugin session)</summary>

| Metric / Page | Before | After (installed `.app`) | Delta / Status |
| --- | --- | --- | --- |
| **Total host CPU across full user session** | `8.27 s` | **`3.91 s`** | **-52.7%** |
| **Cold background idle footprint** (host, all 3 plugins ready in `0.33 s`) | `18.00 MiB` (`86.1 MiB` RSS) | **`16.00 MiB`** (`79.9 MiB` RSS) | **-2.00 MiB** (`182 KiB` Rust heap, `0.0%` CPU, `0` idle wakeups/s) |
| **Post-close settled idle footprint** (`t+8 s`, host) | `26.00 MiB` (`99.4 MiB` RSS) | **`25.00 MiB`** (`97.9 MiB` RSS) | **-1.00 MiB**; Rust heap returns to exact **`182 KiB`** |
| **Redraw: `plugin:hexaflow`** (20 rules, 25-frame avg) | `9.26 ms` / `253.3 allocs` | **`5.36 ms`** / **`183.2 allocs`** | **-42.1%** frame time, **-27.7%** allocs |
| **Redraw: `plugin:mic-privacy`** (25-frame avg) | `8.58 ms` / `80.1 allocs` | **`4.95 ms`** / **`46.3 allocs`** | **-42.3%** frame time, **-42.2%** allocs |
| **Redraw: `plugin:localsend`** (25-frame avg) | `5.70 ms` / `68.7 allocs` | **`3.03 ms`** / **`45.3 allocs`** | **-46.8%** frame time, **-34.1%** allocs |
| **Redraw: host pages** (9 pages, 25-frame avg) | `4.26–5.72 ms` / `49–93 allocs` | **`2.64–3.48 ms`** / **`37–65 allocs`** | **-34–45%** frame time, **-22–30%** allocs |
| **HexaFlow idle threads / live 86-file sort** | `8` threads / `3.03 MiB` fp | **`6` threads** / **`3.00 MiB`** fp (`0.64 s` for 86/86 files) | **-25%** threads (`-2` forwarding threads removed) |
| **LocalSend idle / transfers** (`8 MiB` / `50 MiB` / `50 small` out) | `1.63 MiB` fp, `2` thr / `0.17` / `0.21` / `0.22 s` | **`1.67 MiB`** fp, `2` thr / **`0.08`** / **`0.09`** / **`0.12 s`** | Fast TLS transfers, clean disable/re-enable FD teardown |
| **MicPrivacy idle / post-use** | `3.33 MiB` fp, `4` thr | **`3.36 MiB`** fp (`3.34 MiB` post-close), `4` thr | `0.0%` idle CPU, `0` wakeups/s |
| **Startup without configured broker / MPD** | Blocked main thread on macOS Keychain | **Immediate (`0.33 s` to all plugins ready)** | Skips unneeded Keychain reads on fresh / plugins-only configs |
| **macOS `leaks` check** (all 4 installed processes) | `0 leaks / 0 B` | **`0 leaks / 0 B`** across all 4 processes | Verified zero native/Rust heap leaks |

</details>

#### Optimizations applied
- **Direct `softbuffer` painting (`src/desktop/dialog_canvas.rs`, all 5 dialogs)**: Added `Canvas::render_into(&mut buffer, ...)` so dialogs paint straight into `softbuffer`'s `&mut [u32]` slice, eliminating per-frame ~9 MiB anonymous `mmap` + zero-fill page faults + full-frame `memcpy` + `munmap`, and skipping `mmap`/`munmap` on empty `Pixels`.
- **Cached OS accent & faster software raster (`src/desktop/dialog_canvas.rs`)**: Cached `SwitchColors` on `Canvas` (refreshed on init/theme change instead of querying `NSUserDefaults` / Windows Registry per switch per frame); hoisted clip bounds, buffer slices, and RGB channels with exact integer alpha blending (`blend_u8`); filled flat middle spans of rounded-corner rows via `.fill()`; skipped interior double-writes in `card()`.
- **Lower per-frame heap & layout churn (`src/desktop/dialog_canvas.rs`, `src/desktop/setup_dialog/plugin_page.rs`)**: Changed `fit_text_px()` to return `Cow<'_, str>` (`Cow::Borrowed` when text fits); reused `PluginPageState.node_heights` with a `had_scrollbar` hint to cut node-height passes from 3 to 1; added viewport culling for off-screen items in `UiNode::List`, `Checklist`, and `ToggleGroup`; removed per-word `format!()` in `wrap_lines()` and `Vec<String>` allocation in `list_empty_height()`.
- **Startup, tray icon, and plugin threads (`src/mqtt_config.rs`, `src/desktop/app_icon.rs`, `src/desktop/indicator.rs`, `plugins/hexa-flow/src/{main,watcher}.rs`)**: Skipped Keychain lookups when MQTT/MPD features are disabled or unconfigured (while guarding `Config::save` so stored secrets are never wiped); downscaled the `256×256` normal tray icon to `36×36` (macOS Retina) / `32×32` (Win/Linux); removed `hexaflow-watch-fwd` and `hexaflow-cmd-fwd` forwarding threads (`8 → 6` idle threads).

### 7. Native tray menu, LocalSend tray drop box & RAM optimization profile (macOS ARM64)

Measured on native LTO release builds (`hexa-agent`, ephemeral `--tray-drop-panel` helper, `hexa-flow`, `hexa-localsend`, `hexa-mic-privacy`) via the extended UI probe (`tray_info`, `tray_menu_open`, `tray_menu_action`, `tray_drop_box_open`, `tray_drop_box_hover`, `tray_drop_box_drop`, `tray_drop_box_close`): cold background idle, 5× native `NSMenu` open/close + keep-open `tray_refresh`, LocalSend drop box unhovered + 20× hover repaints + 5× open/close cycles + end-to-end drop-to-send TLS transfer and cancel, 17-page host + plugin UI redraw sweep (20 frames/page), live HexaFlow/LocalSend/MicPrivacy workloads, `leaks` across all 5 processes, and 5 s post-close settle.

#### Before vs. after summary (macOS ARM64 LTO release)

![Tray drop box and host RAM optimization before vs. after graph](../assets/benchmarks/tray-drop-ram-before-after.svg)

<details><summary>Detailed numbers (tray drop box & RAM optimization)</summary>

| Metric | Before | After | Delta / Status |
| --- | --- | --- | --- |
| **Tray drop box peak (hover / 5× cycles)** | `114–115 MiB` (`93 MB` `AGXMetal` GPU, `13` thr, `6` FDs) | **`11.0 MiB`** (`0 B` GPU, `5–6` thr, `3` FDs; flat `11.0 MiB` across all 5 cycles) | **-104 MiB (-90.4%)**, 100% reclaimed on exit |
| **Tray drop box open (unhovered)** | `12.0 MiB` (`6.1 MiB` `Malloc Small`, `13` thr) | **`10.0 MiB`** (`4.9 MiB` `Malloc Small`, `6` thr) | **-2.0 MiB (-16.7%)** |
| **Host cold idle footprint** | `17.0 MiB` (`3.2 MiB` `CG Image`, `192 KiB` Rust live, `25` thr) | **`13.0 MiB`** (`0 B` `CG Image`, `168 KiB` Rust live, `23` thr) | **-4.0 MiB (-23.5%)** |
| **Host after native tray menu (5×)** | `25.0 MiB` | **`21.0–22.0 MiB`** | **-3.0 to -4.0 MiB** (flat on repeat) |
| **Host dialog Rust live heap (17-page sweep)** | `917.8 KiB` (`5,004` live allocs) | **`338.8 KiB`** (`1,862` live allocs) | **-63% live heap**, **-62.8% allocs** |
| **Host dialog peak footprint (17-page sweep)** | `54.0 MiB` (`plugin:hexaflow` / `mic-privacy`) | **`41.0–48.0 MiB`** (`41.0 MiB` on `hexaflow` / `mic-privacy`) | **-6 to -13 MiB** peak |
| **Host post-close settled footprint** (`t+5 s`) | `30.0 MiB` (`197 KiB` Rust live / `1,496` allocs) | **`29.0 MiB`** (`171 KiB` Rust live / `1,068` allocs) | **-1.0 MiB**; `IOSurface` `0 B` |
| **MicPrivacy idle threads** | `4–5` threads | **`3` threads** (`3.41 MiB` fp) | **-1–2 threads** (lazy focus worker) |
| **LocalSend post-50 MiB TLS settled** | `3.27 MiB` (`1 MiB` read buffer) | **`3.19 MiB`** (`256 KiB` read buffer, `10 s` idle pool) | **-75%** burst upload buffer |
| **macOS `leaks` check** (all 5 processes) | `0 leaks / 0 B` | **`0 leaks / 0 B`** across host + drop helper + all 3 plugins | Verified zero native/Rust heap leaks |

</details>

#### Optimizations applied
- **Software `IOSurface` tray drop box (`src/desktop/tray_drop.rs`, `src/desktop/dialog_canvas.rs`)**: Replaced `HexaTrayDropPanelView`'s `NSView::drawRect:` + `NSBezierPath` + `NSFont` + `NSAttributedString` (which triggered `AGXMetalG15X_M1.bundle` + `93 MB` GPU graphics memory on hover repaint) with pure software `Canvas::render_into` straight into a reusable 2-slot `IOSurface` pool (`528×320` @2x = `660 KiB` each) attached to `CALayer.setContents` (`cornerRadius = 12`, `masksToBounds = true`, `opaque = true`).
- **Direct-locked `IOSurface` pool in `softbuffer` (`third_party/softbuffer/src/backends/cg.rs`)**: Added a reusable 2-slot `IOSurface` pool (`IOSurfaceIsInUse`) so `buffer_mut()` paints directly into locked `IOSurface` memory when row stride equals `width × 4`, eliminating per-frame ~8 MiB anonymous `mmap` staging buffers and full-frame `memcpy`s, and releasing surfaces on resize and drop.
- **Deferred Dock icon & leaner host heap/threads (`src/desktop/event_loop.rs`, `src/desktop/dialog_canvas.rs`, `src/plugins/{mod,supervisor}.rs`)**: Deferred `apply_macos_app_icon()` until `dock_visible` transitions `true` (removing `3.2 MiB` cold-idle `CG Image` in unbundled runs); capped `GLYPH_CACHE_MAX` at `512` (down from `2048`); changed `PluginRecord.ui` / `PluginSnapshot.ui` to `Option<Arc<UiDocument>>` to eliminate per-event deep clones; set `128 KiB` stack size on plugin pipe-reader threads.
- **Plugin memory & thread trims (`plugins/hexa-{flow,localsend,mic-privacy}/src/*`)**: Lazy-spawned `hexa-mic-privacy`'s `desktop-focus` thread on first `DoorFocus::Open` (`128 KiB` stack); capped `hexa-localsend` outbound `READ_BUFFER_BYTES` from `1 MiB` to `256 KiB` and `pool_idle_timeout` from `30 s` to `10 s`; capped `hexa-flow` `RegexCache` at `32` entries with 15 s idle eviction; set `128 KiB` stacks on plugin stdin reader threads.

### 8. Comparison with open-source equivalents

Measured side-by-side on the same test machines (macOS ARM64 Apple M3 Pro, Windows 11 x64 AMD Ryzen 7 3700X, and Linux Ubuntu 24.04 x64 on WSL2) using each OS's primary memory metric (**Physical Footprint** on macOS via `footprint`, **Private Working Set** on Windows via `Win32_PerfFormattedData_PerfProc_Process.WorkingSetPrivate`, and **PSS** on Linux via `/proc/<pid>/smaps_rollup`) and exact process CPU-time deltas over 6–8 s settled windows.

#### Home Assistant desktop agents across platforms

![HexaAgent vs. Home Assistant desktop equivalents benchmark graph](../assets/benchmarks/ha-agents-comparison.svg)

<details><summary>Detailed numbers (Home Assistant desktop agents)</summary>

| Platform | Application | On-disk size | Primary RAM | Secondary RAM (RSS / WS / Anon) | CPU % | Threads |
| --- | --- | --- | --- | --- | --- | --- |
| **Windows 11 (x64)** | **HexaAgent `0.1.0`** (live host, Session 1) | **4.55 MiB** (`hexa-agent.exe`) | **6.60 MiB** PrivWS | `11.95 MiB` Commit / `41.35 MiB` WS | **0.000%** | 28 |
| **Windows 11 (x64)** | **HexaAgent `0.1.0`** (sensor svc, Session 0) | *(same binary)* | **1.07 MiB** PrivWS | `2.07 MiB` Commit / `12.43 MiB` WS | **0.000%** | 3 |
| **Windows 11 (x64)** | [HASS.Agent `2.2.0`](https://github.com/hass-agent/HASS.Agent) (Client, Session 1) | 171.24 MiB | 42.58 MiB PrivWS | `71.04 MiB` Commit / `177.04 MiB` WS | 1.560% | 41 |
| **Windows 11 (x64)** | [HASS.Agent `2.2.0`](https://github.com/hass-agent/HASS.Agent) (Satellite Service, Session 0) | 59.68 MiB | 10.09 MiB PrivWS | `15.66 MiB` Commit / `61.01 MiB` WS | 0.000% | 20 |
| **macOS (ARM64)** | **HexaAgent `0.1.0`** (cold / connected bg; live host) | **6.68 MiB** (`.app`, `5.40 MiB` bin) | **13.0–18.6 MiB** (`32.00 MiB` live) | `40.34 MiB` RSS (live) | **0.007–0.211%** | 10–24 |
| **macOS (ARM64)** | **HexaAgent `0.1.0`** (`HexaAgentWidgets.appex`) | *(embedded in `.app`)* | **12.00 MiB** FP | `16.92 MiB` RSS | **0.000%** | 5 |
| **macOS (ARM64)** | [Home Assistant Companion `2026.10.1`](https://github.com/home-assistant/iOS) | 89.81 MiB (`.app`) | 94.00 MiB FP | `194.73 MiB` RSS | 4.744% | 10 |
| **macOS (ARM64)** | Home Assistant Companion (`Widgets.appex`) | *(embedded in `.app`)* | 20.00 MiB FP | `19.67 MiB` RSS | 0.000% | 9 |
| **Linux WSL2 (x64)** | **HexaAgent `0.1.0`** (local / full connected) | **4.16 MiB** (binary) | **18.33 / 21.97 MiB** PSS | `25.54 / 29.84 MiB` RSS (`4.06 / 4.50 MiB` Anon) | **0.000 / 0.133%** | 14 / 18 |
| **Linux WSL2 (x64)** | [go-hass-agent `v14.19.1`](https://github.com/joshuar/go-hass-agent) | 10.37 MiB (binary) | 27.73 MiB PSS | `27.74 MiB` RSS (`27.73 MiB` Anon) | 0.000% | 9 |

</details>

#### Plugins vs. open-source reference projects

![HexaAgent plugins vs. open-source reference projects benchmark graph](../assets/benchmarks/plugins-comparison.svg)

<details><summary>Detailed numbers (plugins vs. open-source references)</summary>

| Platform | Component | On-disk size | Primary RAM | Secondary RAM (RSS / WS / Anon) | CPU % | Threads |
| --- | --- | --- | --- | --- | --- | --- |
| **macOS (ARM64)** | **`hexa-localsend`** (live plugin) | **3.17 MiB** | **3.00 MiB** FP | `4.84 MiB` RSS | **0.000%** | 2 |
| **macOS (ARM64)** | [LocalSend `1.18.2`](https://github.com/localsend/localsend) (launched hidden `-gj`) | 57.88 MiB | 19.00 MiB FP | `80.89 MiB` RSS | 0.625% | 5 |
| **macOS (ARM64)** | **`hexa-flow`** (live plugin; cold idle `3.00 MiB`) | **2.66 MiB** | **4.20 MiB** FP | `4.62 MiB` RSS | **0.000%** | 6 |
| **macOS (ARM64)** | [Forel `v1.3.0`](https://github.com/lab421/forel) (macOS-only) | 17.22 MiB | 90.00 MiB FP | `173.73 MiB` RSS | 0.125% | 5 |
| **macOS (ARM64)** | **`hexa-kvm`** (live active KVM host) | **1.91 MiB** | **4.72 MiB** FP | `10.30 MiB` RSS | 1.597%* | 6 |
| **macOS (ARM64)** | [lan-mouse `v0.12.0`](https://github.com/feschber/lan-mouse) (`daemon` / GUI) | 45.42 MiB (`3.94 MiB` bin + GTK4) | 6.17 MiB / 223.00 MiB FP | `18.48 / 116.98 MiB` RSS | 0.830% / 1.163% | 4 / 16 |
| **macOS (ARM64)** | **`hexa-mic-privacy`** (live plugin; cold `3.41 MiB`) | **2.35 MiB** | **5.58 MiB** FP | `15.78 MiB` RSS | **0.000%** | 5 |
| **Windows 11 (x64)** | **`hexa-localsend.exe`** (live plugin) | **3.29 MiB** | **0.93 MiB** PrivWS | `1.54 MiB` Commit / `10.09 MiB` WS | **0.000%** | 5 |
| **Windows 11 (x64)** | [LocalSend `1.17.0`](https://github.com/localsend/localsend) (idle) | 46.38 MiB | 63.05 MiB PrivWS | `139.00 MiB` Commit / `113.73 MiB` WS | 0.585% | 102 |
| **Windows 11 (x64)** | **`hexa-kvm.exe`** (live active KVM client) | **2.01 MiB** | **1.24 MiB** PrivWS | `2.15 MiB` Commit / `10.80 MiB` WS | 0.260%* | 7 |
| **Windows 11 (x64)** | [lan-mouse `v0.12.0`](https://github.com/feschber/lan-mouse) (`daemon`) | 73.30 MiB (`4.54 MiB` exe + GTK4) | 9.38 MiB PrivWS | `10.82 MiB` Commit / `38.99 MiB` WS | 0.260% | 14 |
| **Windows 11 (x64)** | [Deskflow `1.26.0`](https://github.com/deskflow/deskflow) (`core + daemon`) | 43.43 MiB | 2.52 MiB PrivWS | `5.13 MiB` Commit / `29.12 MiB` WS | 0.000% | 11 |
| **Windows 11 (x64)** | **`hexa-mic-privacy.exe`** (live plugin) | **1.48 MiB** | **1.29 MiB** PrivWS | `2.32 MiB` Commit / `13.69 MiB` WS | **0.000%** | 6 |
| **Windows 11 (x64)** | **`hexa-flow.exe`** (binary on disk) | **2.77 MiB** | — | — | — | — |
| **Linux WSL2 (x64)** | [LocalSend `1.19.1`](https://github.com/localsend/localsend) (idle) | 87.61 MiB | 233.43 MiB PSS | `242.01 MiB` RSS (`101.89 MiB` Anon) | 0.000% | 81 |
| **Linux WSL2 (x64)** | [lan-mouse `v0.12.0`](https://github.com/feschber/lan-mouse) (`daemon` via AppImage) | 13.26 MiB (`31.04 MiB` extracted) | 14.67 MiB PSS | `16.61 MiB` RSS (`1.70 MiB` Anon) | 0.000% | 2 |

</details>

*\*`hexa-kvm` on macOS and Windows 11 was measured while actively paired and handling live desktop input, whereas `lan-mouse` was measured with an empty peer config.*

#### Fairness notes
- **Shared host UI vs. standalone frameworks**: HexaAgent sidecars have no UI toolkit of their own — they emit declarative JSON to HexaAgent's shared software renderer. Standalone apps bundle full UI runtimes (Flutter for LocalSend, GTK4/libadwaita for `lan-mouse`, Qt for Deskflow, SwiftUI/WebKit for Home Assistant Companion and Forel, .NET for HASS.Agent), which increases disk and RAM footprints even when idle.
- **Feature scope differences**: Home Assistant Companion renders full Lovelace web dashboards; Forel adds macOS-native OCR and Finder color tags; `lan-mouse` supports Wayland `libei`/xdg-desktop-portal capture and emulation; Deskflow supports full GUI configuration and TLS; HASS.Agent includes Windows WMI/PerfCounter query builders and MediaPlayer integrations.

### Key findings

- **Near-zero idle overhead**: Event-driven audio, camera, and WebSocket handling keeps background idle CPU at `0.00–0.007%` across all three operating systems (and `0.052–0.211%` even with all 26 HA entities, HA WebSocket, and MPD enabled at 30 s telemetry).
- **Low UI overhead, fast software rendering & clean reclamation across all platforms**: Painting directly into locked `IOSurface`s (`Canvas::render_into` + 2-slot `softbuffer` pool), caching OS switch accents, integer-blended raster loops, `Cow` text fitting, `Arc<UiDocument>`, a 512-entry glyph cache, and viewport item culling keep Retina redraws at **`1.71–5.50 ms/frame`** and cut full-session host CPU by **52.7%** (`8.27 s → 3.91 s`). On macOS, cold idle sits at **`13.0 MiB`** (`29.0 MiB` post-close, `171 KiB` live Rust heap), the ephemeral LocalSend tray drop box stays flat at **`10–11 MiB`** (`0 B` Metal/GPU, `-90.4%` vs `drawRect:`) and reclaims `100%` on exit, with `0` leaks across host + drop helper + all 3 plugins. On Linux, disabling GTK3 GL probing (`GDK_GL=disable` when unset), backing dialog canvases and fonts with `mmap`, capping glibc arenas (`M_ARENA_MAX=2`), and trimming heap (`malloc_trim(0)`) after startup and dialog close cut Settings UI overhead by **89%** (`+20.49 MiB` → `+2.28 MiB`, `46.03 MiB` → `24.27 MiB` total) and reclaimed back to `22.93 MiB` (`+0.94 MiB` over background) on close. On Windows, closing Settings immediately reclaims **83%** of UI memory (`13.30 MiB` → `9.58 MiB`, `+0.75 MiB` over background). Repeated open/close cycles stay flat with zero leak growth on all three platforms.
- **Flat, predictable stress memory**: Enabling all 26 HA entities + HA WebSocket + MQTT + MPD adds only `0.6–7.7 MiB` over local-only mode, and sustained 5 s stress telemetry + 2,000 MPD requests produces `<0.25 MiB` memory delta.
- **Fast privacy response & sub-millisecond MPD**: Door-open events reach confirmed microphone mute in `16.1 ms` (Windows) and `21.5 ms` (macOS; `162.8 ms` over WSLg PulseAudio), built-in MPD replies in `0.13–0.22 ms` p50, and `--upgrade-stop` shuts down cleanly in `28–77 ms`.
