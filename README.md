<div align="center">
  <img src="assets/hexa-icons.svg" alt="HexaAgent" width="212" height="212" />

  # HexaAgent

  **Connect your computer to Home Assistant — and extend it with lightweight desktop plugins.** Run entity shortcuts, pin native desktop widgets, control desktop audio and playback, expose hardware and presence sensors, receive interactive alerts, and set up remote wake, lock, and shutdown. Install official sidecar plugins in one click for microphone & door privacy, LAN file transfer, automated file rules, and software KVM.
</div>

HexaAgent 0.1.0 is the initial open-source release for Windows, macOS, and Linux. You can use it completely offline in **Home Assistant & Desktop** mode or **Plugins only** mode without an account or cloud service. It never records audio or opens your camera.

[Install](#install) · [Use HexaAgent](#use-hexaagent) · [Plugins](#plugins) · [Native widgets](#native-widgets) · [Connect Home Assistant](#connect-home-assistant) · [Permissions & HA setup](docs/permissions-and-home-assistant.md) · [Troubleshooting](#troubleshooting) · [Architecture](#architecture) · [Performance](#performance) · [Credits](#credits-and-open-source-references)

## Install

On this project's GitHub page, open **Releases**, choose the latest published release, then open **Assets**. Download the installer for your computer. Official plugins (`hexa-mic-privacy`, `hexa-localsend`, `hexa-flow`, `hexa-kvm`) are attached to the same release with `plugins-catalog.json` and install in one click from **Plugins** inside HexaAgent (HTTPS + SHA-256 verified).

| Your computer | Filename for version 0.1.0 |
| --- | --- |
| Windows x64 | `hexa-agent-0.1.0-windows-x64.exe` |
| Mac with Apple Silicon | `hexa-agent-0.1.0-macos-apple-silicon.dmg` |
| Mac with Intel | `hexa-agent-0.1.0-macos-intel.dmg` |
| Linux x64 | `hexa-agent-0.1.0-linux-x64.deb`, `hexa-agent-0.1.0-linux-x64.rpm`, or `hexa-agent-0.1.0-linux-x64.flatpak` |
| Linux ARM64 | `hexa-agent-0.1.0-linux-arm64.deb`, `hexa-agent-0.1.0-linux-arm64.rpm`, or `hexa-agent-0.1.0-linux-arm64.flatpak` |

Choose **DEB** for Ubuntu 24.04 or compatible distributions, **RPM** for recent Fedora-compatible distributions (both require glibc 2.39 or newer), or **Flatpak** for any distribution with Flatpak (uses `org.gnome.Platform` 48 from Flathub). Each release lists SHA-256 checksums (`SHA256SUMS.txt`) for all installers, plugin binaries, and `plugins-catalog.json`.

### Windows

1. Open the downloaded `.exe` and follow the installer. Optional tasks let you **Start HexaAgent when I sign in**, install the **PawnIO** temperature sensor driver/service (requires administrator), and register the **Windows 11 Widgets Board** integration (`HexaAgentWidgets.msix`).
2. Open **HexaAgent** from Start. After setup, find the HexaAgent icon near the clock. If it is hidden, open the upward arrow and drag it into view. [Windows taskbar settings](https://support.microsoft.com/en-us/windows/experience/personalization/customize-the-taskbar-in-windows)
3. To allow alerts, go to **Settings → System → Notifications**. If your calling or recording app cannot use the mic, check Windows microphone access for that app. [Windows microphone access](https://support.microsoft.com/en-us/windows/privacy/turn-on-app-permissions-for-your-microphone-in-windows)

Windows may show a SmartScreen prompt because HexaAgent uses a self-signed certificate. Check that your installer came from **Releases**. On a managed computer, ask your administrator if Windows blocks it. [Windows signing guidance](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/code-signing-options)

### macOS

1. Open **Apple menu → About This Mac**. Choose the **Apple Silicon** installer if you see **Chip**, or the **Intel** installer if **Processor** lists Intel.
2. Open the downloaded `.dmg`, drag **HexaAgent** to **Applications**, then eject the disk image. Open **HexaAgent** from **Applications**. Its icon appears in the menu bar at the top of your screen. The app bundle includes the macOS **WidgetKit / Control Center** extension (`HexaAgentWidgets.appex`) and the Finder **Share Extension** (`HexaLocalSendShare.appex`).
3. During first-run setup or under **Settings**, enable **Desktop notifications** or **Start at login** if you want either feature. macOS may ask you to allow notifications, approve background startup, or allow **Local Network** access for Home Assistant, MQTT, LocalSend, or Hexa-KVM. HexaAgent checks audio and camera status without microphone recording or camera capture access. [Mac login items and background settings](https://support.apple.com/en-au/guide/mac-help/-mh15189/mac)

HexaAgent uses ad hoc signing on macOS. If macOS blocks the first launch and you have verified the download, follow Apple's **Open Anyway** steps in **System Settings → Privacy & Security**. [Apple first-launch instructions](https://support.apple.com/en-us/102445)

### Linux

1. Open the downloaded `.deb`, `.rpm`, or `.flatpak` with your software installer and choose **Install**. If your desktop does not offer an installer, see the [Linux installation help](docs/usage.md#install-with-the-terminal). Packages bundle the KDE Plasma 6 Plasmoid, GNOME Shell Quick Settings extension, and the `hexa-agent widget` CLI.
2. Open **HexaAgent** from your application menu. Run it from your regular desktop session so it can reach your PulseAudio or PipeWire-Pulse sound server.
3. If the tray icon is missing, check whether your desktop panel supports AppIndicator. Some GNOME desktops require an extension. Global shortcuts and Hexa-KVM input capture require X11; on Wayland, use the tray menu, native widgets, or Home Assistant.

## Use HexaAgent

On first launch, choose between **Home Assistant & Desktop** (full 5-step setup: Welcome → Connections → HA Entities → Plugins → Finish) or **Plugins only** (3-step setup: Welcome → Plugins → Finish — pauses Home Assistant, MQTT, host monitoring, and HA-dependent plugins until enabled in **Settings**). Open HexaAgent's window from the menu bar or system tray any time.

- **HOME ASSISTANT** (shown when **HA features** is on):
  - **Connections** manages the Home Assistant server and MQTT broker connections.
  - **HA Entities** offers **Quick presets** (**Minimal**, **Recommended**, **Everything**), grouped pickers (**Microphone & camera**, **Sound & media**, **Activity & presence**, **System health** with a configurable hardware reporting interval in seconds), and **Power controls** (**Power settings**).
  - **Commands** manages explicit, opt-in local commands (URL, direct executable, or key combo) exposed as Home Assistant buttons, with local **Test** and **Expose** toggles.
  - **Shortcuts** manages global keyboard shortcuts bound to Home Assistant entities, each with a per-shortcut **Notify** toggle.
- **PLUGINS**:
  - Enabled plugins with a UI appear directly in the sidebar, followed by **Plugins** / **Manage plugins** to install, update, restart, enable/disable, or uninstall sidecar plugins from the release catalog or local plugins folder.
- **APP → Settings**:
  - Toggle **HA features**, enable/register **Native widgets**, toggle **Start at login**, configure **Desktop notifications** (per-category toggles and optional alert sound), configure **Menu bar** (macOS) / **System tray** (Windows and Linux) visibility (**Mic use**, **Camera use**, **MQTT status**, **Home Assistant status**), and open **Permissions**.

### Tray indicators & camera/microphone awareness

| Icon | What it means |
| --- | --- |
| Red dot | An app is actively using the camera. |
| Orange dot | An app is actively using an enabled microphone, even if the room is quiet. |
| Red slashed microphone | All detected inputs report muted (when **Hexa-MicPrivacy** is active). |
| Warning mark | Mixed mute state, input check error, or host error. Check the menu or `agent.log`. |
| Gray icon | Idle or usage unknown. Check the menu for details. |

The menu's **Mic use** and **Camera use** rows show active app names on macOS, Windows, and Linux when the OS provides them. To share those names with Home Assistant, enable **Microphone use** or **Camera use** under **HA Entities → Microphone & camera**. Microphone detection uses CoreAudio (macOS 14.2+), Core Audio sessions (Windows), and PulseAudio/PipeWire-Pulse (Linux); camera detection uses CoreMediaIO (macOS), `ConsentStore\webcam` (Windows), and PipeWire / V4L2 (Linux) without opening a camera stream.

> [!IMPORTANT]
> Software mute (via **Hexa-MicPrivacy**) depends on your operating system and audio device. Test your own microphone with a brief recording before relying on it, especially with USB, Bluetooth, or exclusive-mode inputs.

## Plugins

HexaAgent runs plugins as isolated sidecar processes speaking newline-delimited JSON (`protocol = 1`). Open **Plugins** in the sidebar to install any official plugin in one click (verified by SHA-256 against `plugins-catalog.json`) or open the local plugins folder.

- **Hexa-MicPrivacy (`hexa-mic-privacy`)**: Automatic door-sensor microphone privacy lock (Home Assistant binary sensor, configurable 0–60 s close release delay, optional temporary manual unmute while open), optional desktop focus switching with return-on-close, global microphone mute hotkey (`Ctrl+Shift+M`), tray mute controls & icon state, and optional HA MQTT entities.
- **LocalSend (`hexa-localsend`)**: LAN file & text transfer compatible with LocalSend mobile (HTTPS TLS + UDP multicast `224.0.0.167:53317` + manual IP/port, PIN, Quick Save, Favorites, Web Share, clipboard send/auto-copy, received-file notifications & UI actions, macOS & Windows tray drop box, OS right-click Share integration in Finder/Explorer/SendTo/Dolphin/Nautilus/Nemo, and HA MQTT switches).
- **HexaFlow (`hexa-flow`)**: Cross-platform IF-THEN file automation rules across watched folders (live filesystem watcher with stability guard, Dry Run, Run Now, history/undo; extension, name/regex/glob, media parser, screenshot, PDF page count, size, age, and OS conditions; move, copy, rename, trash, delete, extract archive, macOS DMG install, and direct script actions; built-in stdio MCP server `hexa-flow --mcp` and one-shot CLI `hexa-flow cli` for AI rule authoring; HA MQTT switch).
- **Hexa-KVM (`hexa-kvm`)**: Cross-platform LAN software KVM for sharing mouse, keyboard, and clipboard across macOS, Windows, and Linux (Host & Client roles, screen-edge crossing, self-signed TLS 1.3 control + HMAC pairing + ChaCha20-Poly1305 encrypted UDP motion on port `4242`, custom pause/resume & emergency release hotkey `Ctrl+Alt+Escape`, Cmd/Ctrl swap, clipboard sync, and HA MQTT switch).

See [Plugins guide](docs/usage.md#plugins) for setup, CLI/MCP usage, and configuration details.

## Native widgets

Enable **Native widgets** under **Settings** (when **HA features** is on) to control Home Assistant `switch`, `light`, `input_boolean`, `button`, `scene`, `script`, `automation`, `sensor`, and `binary_sensor` entities directly from your desktop or shell:

- **macOS**: Add Home Assistant controls to **Control Center** or **Desktop Widgets** via the embedded `HexaAgentWidgets.appex` extension.
- **Windows 11**: Click **Register** in **Settings** (or select the Widgets task in the installer) to register `HexaAgentWidgets.msix` and pin customizable Adaptive Card widgets on the **Windows 11 Widgets Board**.
- **Linux**: Click **Install** in **Settings** (or use the bundled files in `/usr/share/hexa-agent/widgets`) for the **KDE Plasma 6 Plasmoid** or **GNOME Shell Quick Settings** extension, or drive Waybar/Polybar/scripts via `hexa-agent widget` (`list`, `state`, `trigger`, `toggle`, `set`, `refresh`, `watch`, `waybar`).

See [Native widgets guide](docs/usage.md#native-widgets) for setup and CLI examples.

## Connect Home Assistant

HexaAgent connects directly to Home Assistant's REST and WebSocket APIs. Under **Connections → Home Assistant server**, enter your server address and a long-lived access token. For a typical local server, use port `8123`, as in `homeassistant.local:8123`. HexaAgent defaults to HTTP for local addresses and HTTPS for public addresses or port `443`. Choose **Test connection**, then **Save connection** after the test succeeds. Secrets (Home Assistant access token, MQTT password, and generated MPD password) are stored in your OS secret manager (macOS Keychain, Windows Credential Manager, or Linux Secret Service via `secret-tool`), falling back to local config files only if the secret manager is unavailable.

After connecting, open **Shortcuts** to bind global keyboard shortcuts to Home Assistant entities, enable **Native widgets** in **Settings**, or install **Hexa-MicPrivacy** for door-triggered microphone privacy and desktop focus switching.

HexaAgent also sets up a native Home Assistant Wake on LAN button through the Home Assistant API. Optional MQTT adds speaker mute, volume slider, playback buttons, native Home Assistant `media_player` (built-in MPD server with TTS/audio playback), microphone and camera app-usage sensors, hardware/session/active-window/network sensors, inbound interactive Home Assistant notifications (with auto-provisioned HA script), opt-in custom commands, opt-in power controls (including combined Power switch), and plugin MQTT entities. For a plain-language explanation of permissions and what HexaAgent creates in Home Assistant, see [Permissions and Home Assistant setup explained](docs/permissions-and-home-assistant.md). [Home Assistant API & door privacy](docs/usage.md#home-assistant-api-setup) · [Media control](docs/usage.md#speaker-and-media-controls-in-home-assistant) · [Hardware, presence, notifications & commands](docs/usage.md#hardware-sensors-and-session-events) · [Computer power setup](docs/usage.md#computer-power-in-home-assistant)

## Troubleshooting

| Problem | What to check |
| --- | --- |
| No tray icon | Check the Mac menu bar, the arrow beside the Windows clock, or Linux AppIndicator support. |
| No microphone found / won't mute | Install and enable **Hexa-MicPrivacy** under **Plugins**. Check your computer's sound settings and reconnect USB or Bluetooth devices. |
| Shortcut does nothing | Check **Shortcuts** (HA entity shortcuts), **Hexa-MicPrivacy** (mic mute hotkey), or **Hexa-KVM** (pause/release hotkey). Linux Wayland sessions can use the tray, widgets, or Home Assistant. |
| Alerts are missing | Open **Settings → Desktop notifications → Configure** (or **Send test**) and check category toggles, OS notification permission, banner settings, and Do Not Disturb or Focus mode. |
| Home Assistant connection or shortcut fails | Confirm **HA features** is enabled in **Settings**, then check the server address and long-lived access token under **Connections → Home Assistant server**. |
| Microphones stay muted | Open **Hexa-MicPrivacy** and check that the selected door sensor is online and closed past the configured release delay (default 3 s), or enable **Allow unmute while the door is open**. |
| Plugin won't start or install | Open **Plugins**, check the status badge or click **Restart**, and inspect `agent.log`. HA-dependent plugins pause automatically when **HA features** is off. |

For a bug report, include your OS and version, HexaAgent version, enabled plugins, steps to reproduce, and relevant errors from `agent.log` (click **Open log** when shown, or inspect the config folder). Leave out passwords and private addresses. [Find the settings and error log](docs/usage.md#settings-and-error-log)

### Upgrade or uninstall

Close the door and confirm restoration if you use **Hexa-MicPrivacy** door protection. HexaAgent enforces a single instance per config directory (re-launching focuses the window) and supports graceful in-place upgrade handoff (`--upgrade-stop`). Uninstallers also automatically clean up retained MQTT topics and owned Home Assistant entities, automations, and scripts (`--uninstall-cleanup`). [Upgrade and uninstall steps](docs/usage.md#upgrade-and-uninstall)

## Architecture

```mermaid
flowchart LR
    UI["Tray, tray drop, settings, shortcuts, notifications"] <-->|"commands and status"| Agent["HexaAgent host"]
    Agent <-->|"usage, playback, telemetry, power"| OS["OS audio, camera & system adapters"]
    Agent <-->|"NDJSON v1 stdin/stdout"| Plugins["Sidecar plugins (MicPrivacy, LocalSend, HexaFlow, KVM)"]
    Agent <-->|"authenticated localhost HTTP"| Widgets["Native OS widgets & CLI"]
    Agent <-->|"REST & WebSocket, MPD"| HA["Home Assistant"]
    Agent <-->|"entities, telemetry, alerts, commands, power, plugins"| MQTT["MQTT broker"]
```

- **Desktop event loop & UI**: Owns the tray indicator, `softbuffer`-rendered Settings and onboarding dialogs, dynamic plugin UI renderer, macOS/Windows tray drop boxes, OS right-click Share integration, global hotkeys, single-instance focus IPC, and interactive system notifications. [Desktop](src/desktop.rs) · [Event loop](src/desktop/event_loop.rs) · [Setup dialog](src/desktop/setup_dialog.rs) · [Share menu](src/desktop/share_menu.rs) · [Instance IPC](src/instance.rs)
- **Agent worker & Home Assistant/MQTT**: Handles audio/camera usage monitoring, hardware/session/active-window/network telemetry, built-in MPD media server, inbound HA notifications, allowlisted custom commands, remote power/Wake-on-LAN, plugin MQTT routing, and Home Assistant REST/WebSocket APIs. [Agent](src/agent.rs) · [MQTT worker](src/agent/network.rs) · [Plugin MQTT](src/agent/plugin_mqtt.rs) · [MPD server](src/agent/mpd.rs) · [Home Assistant client](src/home_assistant.rs)
- **Sidecar plugin supervisor & catalog**: Manages `protocol = 1` NDJSON plugin processes, capability gating (`ui`, `tray`, `dropzone`, `notifications`, `clipboard`, `hotkey`, `ha`, `ha_api`), and HTTPS + SHA-256-verified catalog installs from `plugins-catalog.json`. [Plugins](src/plugins/mod.rs) · [Protocol](src/plugins/protocol.rs) · [Catalog](src/plugins/catalog.rs) · [Official plugins](plugins/)
- **Native widgets & CLI**: Runs the authenticated localhost HTTP/1.1 widget bridge (`widgets/bridge.json`) shared by macOS WidgetKit/Control Center (`HexaAgentWidgets.appex`), Windows 11 Widgets Board (`IWidgetProvider` + Sparse MSIX), Linux KDE Plasma 6 / GNOME Shell widgets, and `hexa-agent widget`. [Widgets](src/widgets/mod.rs) · [Bridge](src/widgets/bridge.rs) · [CLI](src/widgets/cli.rs)
- **OS adapters, secrets & cleanup**: Audio uses Core Audio (Windows), CoreAudio (macOS), and PulseAudio/PipeWire-Pulse (Linux); camera detection uses CoreMediaIO (macOS), `ConsentStore\webcam` (Windows), and PipeWire/V4L2 (Linux). Secrets are stored in the OS secret manager when available, and uninstall cleanup purges owned HA/MQTT entries. [Audio adapters](src/audio/) · [Camera adapters](src/camera/) · [Keychain storage](src/keychain.rs) · [Uninstall cleanup](src/uninstall.rs)

## Performance

HexaAgent is event-driven: it reacts to OS audio/camera/session notifications, user commands, plugin messages, and Home Assistant WebSocket events, blocking while idle with zero scheduled audio polling when event subscriptions are healthy.

As a fallback when audio change notifications are not ready, HexaAgent checks every **750 ms** normally (and **250 ms** while locked in **Hexa-MicPrivacy**). Camera usage is event-driven with a **30 s** refresh/backstop on macOS and Windows (**5 s** on Linux), and optional MQTT hardware readings default to **30 s** (configurable from **5–3600 s**).

### Cross-platform benchmark summary (`0.1.0` release builds)

Measured on native release binaries (`opt-level = "s"`, LTO, stripped) across **macOS 27.2** (Apple M3 Pro, 11-core, 18 GiB RAM, ARM64), **Windows 11 10.0.26300** (AMD Ryzen 7 3700X, 16 threads, 16 GiB RAM, x64, interactive desktop Session 1), and **Linux** (Ubuntu 24.04 on WSL2 `6.6.87.2`, AMD Ryzen 7 3700X, 16 vCPU, 7.7 GiB RAM, x64, WSLg X11/Wayland + PulseAudio). Primary RAM uses each OS's standard memory metric: **Physical Footprint** on macOS (Activity Monitor), **Private Working Set** on Windows (Task Manager), and **PSS** on Linux.

![HexaAgent 0.1.0 cross-platform resource summary graph](assets/benchmarks/cross-platform-overview.svg)

<details><summary>Detailed numbers (cross-platform RAM, CPU & binary size)</summary>

| Metric / Workload | macOS (ARM64) | Windows 11 (x64) | Linux WSL2 (x64) |
| --- | --- | --- | --- |
| **Release binary size** | **4.41 MiB** | **3.74 MiB** | **4.16 MiB** |
| **Local idle CPU** (`--background`, 30 s avg / 1 s peak) | **0.007%** / 0.11% | **0.00%** / 0.00% | **0.00%** / 0.00% |
| **Local idle RAM** (primary median / RSS) | **17.99 MiB** / 82.42 MiB | **2.96 MiB** / 28.49 MiB | **18.33 MiB** / 25.54 MiB |
| **Connected idle CPU** (HA WS + MQTT + all 26 entities @ 30 s + MPD) | **0.211%** / 3.63% | **0.052%** / 1.54% | **0.133%** / 3.00% |
| **Connected idle RAM** (primary median / RSS) | **18.58 MiB** / 84.05 MiB | **8.81 MiB** / 38.27 MiB | **21.97 MiB** / 29.84 MiB |
| **User-behavior: Settings UI open RAM** (primary median, delta over bg) | **33.06 MiB** (+14.5 MiB) | **13.30 MiB** (+4.5 MiB) | **24.27 MiB** (+2.3 MiB) |
| **User-behavior: After close / post-activity RAM** (2 open/close cycles + events) | **33.86 MiB** (flat) | **9.58 → 10.03 MiB** (+1.2 MiB) | **22.93 → 24.22 MiB** (+0.9–2.2 MiB) |
| **Active stress CPU** (5 s telemetry + 2,000 MPD reqs, 30 s) | **0.941%** / 4.56% | **0.104%** / 1.54% | **0.467%** / 4.00% |
| **Active stress RAM** (primary median / peak) | **18.64 MiB** / 18.74 MiB | **9.02 MiB** / 9.03 MiB | **25.79 MiB** / 25.80 MiB |

</details>

### Latency and user-simulation responsiveness

![HexaAgent 0.1.0 latency and responsiveness graph](assets/benchmarks/latency-responsiveness.svg)

<details><summary>Detailed numbers (operation latencies across platforms)</summary>

| Operation | macOS (ARM64) | Windows 11 (x64) | Linux WSL2 (x64) |
| --- | --- | --- | --- |
| **CLI `--version`** (median of 5) | 5.74 ms | 15.45 ms | 11.91 ms |
| **MQTT online + HA WS subscribe** (83–86 discovery/init msgs) | 251.4 ms | 118.6 ms | 296.5 ms |
| **Built-in MPD RTT** (200 reqs: p50 / p95 / max) | **0.13 ms** / 0.30 ms / 0.40 ms | **0.15 ms** / 0.29 ms / 0.39 ms | **0.22 ms** / 0.31 ms / 0.35 ms |
| **MQTT custom command RTT** (10 runs: p50 / max) | **0.88 ms** / 56.1 ms | **0.27 ms** / 110.3 ms | **0.35 ms** / 52.1 ms |
| **HA door open → mic mute** | **21.5 ms** | **16.1 ms** | **162.8 ms** (WSLg) |
| **HA door close → mic restore** (3 s debounce + restore) | **3,024 ms** (+24 ms) | **3,155 ms** (+155 ms) | **3,043 ms** (+43 ms) |
| **MQTT mic toggle RTT** | 25.2 ms | 13.3–33.0 ms | 35.4–68.6 ms |
| **Single-instance Focus IPC** (open Settings) | 95.4 ms | 22.1 ms | 45.5 ms |
| **Graceful shutdown (`--upgrade-stop`)** | **73.6–76.9 ms** | **28.1–30.3 ms** | **62.4–62.9 ms** |

</details>

### Installed UI & 3-plugin user-session profile (macOS ARM64)

Measured on native LTO release builds with three sidecar plugins (`hexa-flow`, `hexa-localsend`, `hexa-mic-privacy`), native tray menu, and LocalSend tray drop box driven via the UI probe:

- **Host footprint & startup:** **`13.0 MiB`** cold idle (`168 KiB` live Rust heap, `0 B` `CG Image`, `0.0%` CPU, `0` idle wakeups/s, all 3 plugins ready in **`0.33 s`**) → **`21.0–22.0 MiB`** after native tray menu → **`29.0 MiB`** settled post-close (`171 KiB` live Rust heap), **`0 leaks / 0 B`** across all 5 processes (host + drop helper + 3 plugins).
- **LocalSend tray drop box (`--tray-drop-panel`):** Software `Canvas` → reusable 2-slot `IOSurface` (`660 KiB` @2x) keeps the ephemeral helper at **`10.0 MiB`** unhovered / **`11.0 MiB`** hovered across 20× hover repaints and 5× open/close cycles (`0 B` Metal/GPU heap, `5–6` threads, `3` FDs — down **`-90.4%`** from `115 MiB` under AppKit `drawRect:`), reclaiming `100%` on exit.
- **Software UI redraws & dialog RAM:** Direct-locked 2-slot `IOSurface` presentation in `softbuffer` + `Arc<UiDocument>` + capped 512-entry glyph cache cut peak dialog Rust live heap by **63%** (`918 → 339 KiB`) and rapid-page footprint peak by **6–13 MiB** (`54 → 41–48 MiB`), keeping Retina redraws at **`1.71–3.39 ms/frame`** across host pages and **`3.90–5.50 ms/frame`** across plugin pages.
- **Plugins at idle / load:** `hexa-flow` **`3.00 MiB`** / `6` threads (`3.55 MiB` post-sort, idle regex cache eviction), `hexa-localsend` **`1.66 MiB`** / `2` threads (`3.19 MiB` post-50 MiB TLS, `256 KiB` stream buffer), `hexa-mic-privacy` **`3.41 MiB`** / **`3`** idle threads (lazy desktop-focus worker).

### Resource comparison: HexaAgent vs. Home Assistant desktop equivalents

Measured side-by-side on the same machines using each OS's primary memory metric (**Physical Footprint** on macOS, **Private Working Set** on Windows 11, **PSS** on Linux):

![HexaAgent vs. Home Assistant desktop equivalents benchmark graph](assets/benchmarks/ha-agents-comparison.svg)

<details><summary>Detailed numbers (Windows 11, macOS, Linux WSL2)</summary>

| Platform | Application | On-disk size | Idle RAM (primary / RSS or WS) | Idle CPU / Threads |
| --- | --- | --- | --- | --- |
| **Windows 11 (x64)** | **HexaAgent `0.1.0`** (host + sensor svc) | **4.55 MiB** | **7.67 MiB** (`6.60 + 1.07` / `53.78 MiB` WS) | **0.00%** / `31` |
| **Windows 11 (x64)** | [HASS.Agent `2.2.0`](https://github.com/hass-agent/HASS.Agent) (Client + Satellite Svc) | 230.92 MiB (`171.24 + 59.68`) | 52.67 MiB (`42.58 + 10.09` / `238.05 MiB` WS) | 1.56% / `61` |
| **macOS (ARM64)** | **HexaAgent `0.1.0`** (`.app` / WidgetKit ext) | **6.68 MiB** | **13.0–18.6 MiB** bg (`32.0 MiB` live) / **12.0 MiB** ext | **0.007–0.21%** / `10–24` |
| **macOS (ARM64)** | [Home Assistant Companion `2026.10.1`](https://github.com/home-assistant/iOS) (`.app` / WidgetKit ext) | 89.81 MiB | 94.00 MiB (`194.73 MiB` RSS) / 20.0 MiB ext | 4.74% / `10` |
| **Linux WSL2 (x64)** | **HexaAgent `0.1.0`** (local / full connected) | **4.16 MiB** | **18.33–21.97 MiB** (`4.06–4.50 MiB` Anon) | **0.00–0.13%** / `14–18` |
| **Linux WSL2 (x64)** | [go-hass-agent `v14.19.1`](https://github.com/joshuar/go-hass-agent) | 10.37 MiB | 27.73 MiB (`27.73 MiB` Anon) | 0.00% / `9` |

</details>

### Resource comparison: HexaAgent plugins vs. open-source reference projects

HexaAgent plugins run as headless Rust sidecars and share the host's software-rendered UI, avoiding duplicate Flutter, SwiftUI, or GTK4 runtimes:

![HexaAgent plugins vs. open-source reference projects benchmark graph](assets/benchmarks/plugins-comparison.svg)

<details><summary>Detailed numbers (LocalSend, Forel, lan-mouse, Deskflow)</summary>

| Category | Platform | HexaAgent plugin | Open-source reference |
| --- | --- | --- | --- |
| **LAN file transfer** | macOS (ARM64) | **`hexa-localsend`**: **3.17 MiB** disk, **3.00 MiB** FP (`4.84 MiB` RSS, `2` thr) | [LocalSend `1.18.2`](https://github.com/localsend/localsend): 57.88 MiB disk, 19.00 MiB FP (`80.89 MiB` RSS, `5` thr, hidden) |
| **LAN file transfer** | Windows 11 (x64) | **`hexa-localsend`**: **3.29 MiB** disk, **0.93 MiB** PrivWS (`10.09 MiB` WS, `5` thr) | [LocalSend `1.17.0`](https://github.com/localsend/localsend): 46.38 MiB disk, 63.05 MiB PrivWS (`113.73 MiB` WS, `102` thr) |
| **LAN file transfer** | Linux WSL2 (x64) | **`hexa-localsend`**: ~3 MiB Rust sidecar (no Flutter/GTK runtime) | [LocalSend `1.19.1`](https://github.com/localsend/localsend): 87.61 MiB disk, 233.43 MiB PSS (`242.01 MiB` RSS, `81` thr) |
| **File automation** | macOS (ARM64) | **`hexa-flow`**: **2.66 MiB** disk, **4.20 MiB** FP (`4.62 MiB` RSS, `6` thr; `3.00 MiB` cold) | [Forel `v1.3.0`](https://github.com/lab421/forel): 17.22 MiB disk, 90.00 MiB FP (`173.73 MiB` RSS, `5` thr; macOS only) |
| **Software KVM** | macOS (ARM64) | **`hexa-kvm`**: **1.91 MiB** disk, **4.72 MiB** FP (`10.30 MiB` RSS, `6` thr) | [lan-mouse `v0.12.0`](https://github.com/feschber/lan-mouse): 45.42 MiB disk (`3.94 MiB` bin + GTK4), 6.17 MiB FP daemon / 223.0 MiB GUI |
| **Software KVM** | Windows 11 (x64) | **`hexa-kvm`**: **2.01 MiB** disk, **1.24 MiB** PrivWS (`10.80 MiB` WS, `7` thr) | [lan-mouse `v0.12.0`](https://github.com/feschber/lan-mouse): 73.30 MiB disk, 9.38 MiB PrivWS daemon · [Deskflow `1.26.0`](https://github.com/deskflow/deskflow): 43.43 MiB disk, 2.52 MiB PrivWS (`core+daemon`) |
| **Software KVM** | Linux WSL2 (x64) | **`hexa-kvm`**: ~2 MiB Rust sidecar (X11/`XTest`, no GTK4) | [lan-mouse `v0.12.0`](https://github.com/feschber/lan-mouse): 13.26 MiB AppImage (`31.04 MiB` extracted), 14.67 MiB PSS daemon |

</details>

> [!NOTE]
> Standalone apps include features HexaAgent intentionally leaves out of its lean sidecars (for example, Home Assistant Companion embeds full Lovelace dashboard webviews, Forel includes native macOS OCR/Finder tags, LocalSend ships a full Flutter UI, and `lan-mouse` supports Wayland `libei`/portals). See [Comparison benchmarks & methodology](docs/usage.md#8-comparison-with-open-source-equivalents) for full breakdowns.

See [Performance benchmarks](docs/usage.md#performance-benchmarks) for full thread, handle/FD, context-switch, memory breakdown, and methodology details.

| What to measure | How to check |
| --- | --- |
| Idle CPU and memory | Wait for setup to finish. Watch HexaAgent for one minute in Task Manager, Activity Monitor, or your Linux system monitor. Record average CPU and peak memory and whether Home Assistant, MQTT, or plugins were active. |
| Mute and restore timing | Use your system's sound settings or a short recording to check the input after a **Hexa-MicPrivacy** shortcut press or door change. Repeat with each microphone you use. |
| Installer size | Check the file size beside your download in **Releases → Assets**. |

Driver response and operating system scheduling affect the time between an event and confirmed state change. Home Assistant state updates use the live WebSocket subscription. MQTT uses its regular keepalive traffic when enabled.

## Credits and open-source references

HexaAgent's plugins and integrations build on ideas, wire protocols, and standards pioneered by the open-source community. All HexaAgent host and plugin code is independently implemented in Rust (MIT), with gratitude to the reference projects below:

- **[LocalSend](https://github.com/localsend/localsend)** (Apache-2.0) — Protocol reference (`LocalSend v2.1`) and UX inspiration for `hexa-localsend`, keeping transfers interoperable with official LocalSend mobile and desktop apps.
- **[Forel](https://github.com/lab421/forel)** (GPL-3.0) — Inspiration for `hexa-flow`'s watched-folder Operate-mode UI, IF-THEN rule builder, Dry Run preview, and Run Now workflow.
- **[lan-mouse](https://github.com/feschber/lan-mouse)** (GPL-3.0) — Inspiration for `hexa-kvm`'s Linux `evdev` keycode normalization, screen-edge crossing model, and encrypted UDP motion datagrams; alongside **[Deskflow](https://github.com/deskflow/deskflow)** (GPL-2.0) / Synergy / Barrier for cross-platform software KVM design patterns.
- **[PawnIO](https://github.com/namazso/PawnIO.Modules)** (LGPL-2.1-or-later) — Official pre-compiled, signed read-only sensor modules (`AMDFamily17`, `IntelMSR`, `IntelPCHThermal`) bundled for optional Windows CPU/chipset temperature reporting.
- **[HASS.Agent](https://github.com/hass-agent/HASS.Agent)** (community continuation of [LAB02-Research/HASS.Agent](https://github.com/LAB02-Research/HASS.Agent)), **[Home Assistant Companion](https://github.com/home-assistant/iOS)**, and **[go-hass-agent](https://github.com/joshuar/go-hass-agent)** — Desktop Home Assistant agents across Windows, macOS, and Linux that informed desktop sensor/command integration conventions and serve as our cross-platform comparison baselines.

## Roadmap and contributions

New features can extend the desktop controls, native widgets, sidecar plugins, or platform adapters. Follow **Releases** for updates as they become available. Use the project's **Issues** tab to propose a feature or report a compatibility issue.

HexaAgent is available under the [MIT license](LICENSE). See [CHANGELOG.md](CHANGELOG.md) for release notes and [SECURITY.md](SECURITY.md) for reporting vulnerabilities.
