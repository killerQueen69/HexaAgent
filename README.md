<div align="center">
  <img src="assets/hexa-icons.svg" alt="HexaAgent" width="212" height="212" />

  # HexaAgent

  **Connect your computer to Home Assistant.** Run entity shortcuts, control desktop audio and playback, expose hardware and presence sensors, receive interactive alerts, and set up remote wake, lock, and shutdown. HexaAgent also gives you local microphone controls, camera-use awareness, and optional door-triggered privacy.
</div>

HexaAgent 0.1.0 is the initial open-source release for Windows, macOS, and Linux. You can use it on your computer without an account, Home Assistant, or a network connection. It reads microphone status and changes system mute controls without recording or sending audio.

[Install](#install) · [Use HexaAgent](#use-hexaagent) · [Connect Home Assistant](#connect-home-assistant) · [Permissions & HA setup](docs/permissions-and-home-assistant.md) · [Troubleshooting](#troubleshooting) · [Architecture](#architecture) · [Performance](#performance)

## Install

On this project's GitHub page, open **Releases**, choose the latest published release, then open **Assets**. Download the file that matches your computer.

| Your computer | Filename for version 0.1.0 |
| --- | --- |
| Windows x64 | `hexa-agent-0.1.0-windows-x64.exe` |
| Mac with Apple Silicon | `hexa-agent-0.1.0-macos-apple-silicon.dmg` |
| Mac with Intel | `hexa-agent-0.1.0-macos-intel.dmg` |
| Linux x64 | `hexa-agent-0.1.0-linux-x64.deb`, `hexa-agent-0.1.0-linux-x64.rpm`, or `hexa-agent-0.1.0-linux-x64.flatpak` |
| Linux ARM64 | `hexa-agent-0.1.0-linux-arm64.deb`, `hexa-agent-0.1.0-linux-arm64.rpm`, or `hexa-agent-0.1.0-linux-arm64.flatpak` |

Choose **DEB** for Ubuntu 24.04 or compatible distributions, **RPM** for recent Fedora-compatible distributions (both require glibc 2.39 or newer), or **Flatpak** for any distribution with Flatpak (uses `org.gnome.Platform` 48 from Flathub). Each release lists SHA-256 checksums for the downloads.

### Windows

1. Open the downloaded `.exe` and follow the installer. Select **Start HexaAgent when I sign in** if you want it to open automatically.
2. Open **HexaAgent** from Start. After setup, find the microphone icon near the clock. If it is hidden, open the upward arrow and drag the microphone into view. [Windows taskbar settings](https://support.microsoft.com/en-us/windows/experience/personalization/customize-the-taskbar-in-windows)
3. To allow alerts, go to **Settings → System → Notifications**. If your calling or recording app cannot use the mic, check Windows microphone access for that app. [Windows microphone access](https://support.microsoft.com/en-us/windows/privacy/turn-on-app-permissions-for-your-microphone-in-windows)

Windows may show a SmartScreen prompt because HexaAgent uses a self-signed certificate. Check that your installer came from **Releases**. On a managed computer, ask your administrator if Windows blocks it. [Windows signing guidance](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/code-signing-options)

### macOS

1. Open **Apple menu → About This Mac**. Choose the **Apple Silicon** installer if you see **Chip**, or the **Intel** installer if **Processor** lists Intel.
2. Open the downloaded `.dmg`, drag **HexaAgent** to **Applications**, then eject the disk image. Open **HexaAgent** from **Applications**. Its microphone icon appears in the menu bar at the top of your screen.
3. During first-run setup or in **Settings → Permissions**, use **Enable** beside **Desktop notifications** or **Start at login** if you want either feature. macOS may ask you to allow notifications or approve background startup. If you connect to a local Home Assistant server or MQTT broker, allow local network access when prompted. HexaAgent can control audio properties without microphone recording or Accessibility access. [Mac login items and background settings](https://support.apple.com/en-au/guide/mac-help/-mh15189/mac)

HexaAgent uses ad hoc signing on macOS. If macOS blocks the first launch and you have verified the download, follow Apple's **Open Anyway** steps in **System Settings → Privacy & Security**. [Apple first-launch instructions](https://support.apple.com/en-us/102445)

### Linux

1. Open the downloaded `.deb`, `.rpm`, or `.flatpak` with your software installer and choose **Install**. If your desktop does not offer an installer, see the [Linux installation help](docs/usage.md#install-with-the-terminal).
2. Open **HexaAgent** from your application menu. Run it from your regular desktop session so it can reach your PulseAudio or PipeWire-Pulse sound server.
3. If the tray icon is missing, check whether your desktop panel supports AppIndicator. Some GNOME desktops require an extension. Global shortcuts require X11. On Wayland, use the tray menu or the Home Assistant switch.

## Use HexaAgent

On first launch, set up Home Assistant and MQTT in **Connections**, choose a preset or customize entities in **HA Entities**, review **Door privacy**, and review **Permissions**. Both connections are optional. Open **Settings** from the microphone icon in the menu bar or system tray any time. The Settings header shows live microphone state, a quick **Mute / Unmute** control, and **Open log** to inspect `agent.log`.

- **Connections** holds the Home Assistant server and MQTT broker connections.
- **HA Entities** offers **Quick presets** (**Minimal**, **Recommended**, **Everything**), grouped pickers (**Microphone & camera**, **Sound & media**, **Activity & presence**, **System health** with a hardware reporting interval in seconds), and **Power controls** (**Power settings**).
- **Commands** manages explicit, opt-in local commands (URL, direct executable, or key combo) exposed as Home Assistant buttons, with local **Test** and **Expose** toggles.
- **Door privacy** has door sensor selection, temporary unmute while open, and an optional desktop focus switch (with return-on-close).
- **Shortcuts** has the pinned local microphone hotkey and Home Assistant entity bindings, each with a per-shortcut **Notify** toggle.
- **Menu bar** (macOS) / **System tray** (Windows and Linux) shows or hides **Microphone mute toggle**, **Mic use**, **Camera use**, **Door privacy**, **MQTT status**, and **Home Assistant status** (the two connection rows show only on error by default). Settings and Quit stay accessible.
- **Permissions** manages **Start at login**, **Desktop notifications** (with **Configure** for per-category toggles and optional alert sound), and OS permission settings.

### Local microphone controls

1. Open the microphone icon's menu.
2. Choose **Mute microphones** from the menu. The icon should show a red slash. Choose **Unmute microphones** to enable your inputs again.
3. Try the default shortcut, **Ctrl+Shift+M**. In **Settings → Shortcuts**, choose **Change shortcut**, press a new combination, then **Save**. You can paste a combination such as `Ctrl+F6`, disable the shortcut, or cancel to keep your existing choice. On some Macs, hold **Fn** or **Globe** to send a function key.
4. To receive desktop notifications, enable them in **Settings → Permissions** and open **Configure** to choose categories and optional alert sounds, or select **Send test**. Notifications stay silent by default and support interactive actions (such as unmuting directly from a muted-mic alert). System notification settings determine whether a banner appears.

| Icon | What it means |
| --- | --- |
| Red dot | An app is actively using the camera. |
| Orange dot | An app is actively using an enabled input, even if the room is quiet. |
| Red slashed microphone | All detected inputs report muted. |
| Warning mark | Some inputs are muted and others are enabled, or an input could not be checked or controlled. |
| Gray microphone | The mic is idle or usage is unknown. Check the menu for details. |

The menu's **Mic use** and **Camera use** rows show active app names on macOS, Windows, and Linux when the operating system provides them. To share those names with Home Assistant, enable **Microphone use** or **Camera use** in **Settings → HA Entities → Microphone & camera**. A muted input can still have an open recording session. Microphone detection requires macOS 14.2 or later on Mac, audio sessions on Windows, or a PulseAudio-compatible sound server on Linux; camera detection uses CoreMediaIO on macOS, `ConsentStore\webcam` on Windows, and PipeWire / V4L2 on Linux without opening a camera stream.

HexaAgent controls the recording inputs it can enumerate, including supported non-default inputs. With mixed inputs, the toggle mutes them all. On normal quit, the operating system keeps the current mute state.

> [!IMPORTANT]
> Software mute depends on your operating system and audio device. Test your own microphone with a brief recording before relying on it, especially with USB, Bluetooth, or exclusive-mode inputs.

## Connect Home Assistant

HexaAgent connects directly to Home Assistant's REST and WebSocket APIs. In **Settings → Connections → Home Assistant server**, enter your server address and a long-lived access token. For a typical local server, use port `8123`, as in `homeassistant.local:8123`. HexaAgent defaults to HTTP for local addresses and HTTPS for public addresses or port `443`. You can also enter a full URL. Choose **Test connection**, then **Save connection** after the test succeeds. Secrets (Home Assistant access token, MQTT password, and generated MPD password) are stored in your operating system's secret manager (macOS Keychain, Windows Credential Manager, or Linux Secret Service via `secret-tool`), falling back to local config files only if the secret manager is unavailable.

After connecting, open **Settings → Shortcuts** and add a Home Assistant shortcut using the entity picker. Choose an entity and action, record a keyboard combination, and optionally toggle **Notify**. Turn lights and switches on or off, toggle them, press buttons, activate scenes, run scripts, or run automations with their conditions. Sensors and binary sensors display their current value or status.

### Mute automatically when a door opens

In first-run setup or **Settings → Door privacy**, choose a binary door sensor and click **Use this door** to save it and enable protection. Opening the door mutes the mic. **Choose target** can also switch focus to a running app, open window, or connected display when the door opens, and **Return to previous app when the door closes** restores your previous app once Home Assistant confirms closure. Enable **Allow unmute while the door is open** to use the microphone shortcut or MQTT microphone switch temporarily. The next opening mutes the mic again. If Home Assistant disconnects, the lock releases and the current mute state stays in place. [Door setup and desktop switching](docs/usage.md#home-assistant-api-setup)

If you used the older MQTT door automation, select the door sensor in HexaAgent after upgrading. Disable or delete the old automation after switching to avoid conflicting microphone commands.

HexaAgent sets up a native Home Assistant Wake on LAN button through the Home Assistant API. Home Assistant sends wake packets while the desktop is offline. Optional MQTT adds the microphone switch, speaker mute, volume slider, playback buttons, native Home Assistant `media_player` (built-in MPD server with TTS/audio playback), microphone and camera app-usage sensors, hardware/session/active-window/network sensors, inbound interactive Home Assistant notifications, opt-in custom commands, and opt-in power controls. For a plain-language explanation of the permissions HexaAgent requests and the automation, script, and MPD integration it creates in Home Assistant, see [Permissions and Home Assistant setup explained](docs/permissions-and-home-assistant.md). [Media control](docs/usage.md#speaker-and-media-controls-in-home-assistant) · [Hardware, presence, notifications & commands](docs/usage.md#hardware-sensors-and-session-events) · [Computer power setup](docs/usage.md#computer-power-in-home-assistant)

## Troubleshooting

| Problem | What to check |
| --- | --- |
| No microphone icon | Check the Mac menu bar, the arrow beside the Windows clock, or Linux AppIndicator support. |
| No microphone found | Open your computer's sound settings and verify that the input appears there. Reconnect USB or Bluetooth devices, then retry from **Settings → Door privacy**. |
| Shortcut does nothing | Try another combination in **Settings → Shortcuts**. Linux Wayland sessions can use the tray or Home Assistant. |
| Alerts are missing | Select **Send test** in **Settings → Permissions** and check notification categories, OS notification permission, banner settings, and Do Not Disturb or Focus mode. |
| Home Assistant connection or shortcut fails | Check the server address and long-lived access token in **Settings → Connections → Home Assistant server**, then test the connection again. |
| Microphones stay muted | Check that the selected door sensor is online and reports a closed state for three seconds. Enable **Allow unmute while the door is open** in **Settings → Door privacy** to unmute manually while the door is open. |

For a bug report, include your OS and version, microphone model, HexaAgent version, steps to reproduce, and the relevant errors from `agent.log` (click **Open log** in the Settings header, if that file exists). HexaAgent uses the log for errors and suppresses repeated messages during the same retry failure. Leave out passwords and private addresses. [Find the settings and error log](docs/usage.md#settings-and-error-log)

### Upgrade or uninstall

Close the door and confirm restoration if you use door protection. HexaAgent enforces a single instance per config directory (re-launching focuses Settings) and supports graceful in-place upgrade handoff (`--upgrade-stop`). Uninstallers also automatically clean up retained MQTT topics and owned Home Assistant entities, automations, and scripts (`--uninstall-cleanup`). [Upgrade and uninstall steps](docs/usage.md#upgrade-and-uninstall)

## Architecture

```mermaid
flowchart LR
    UI["Tray, settings, shortcut, notifications"] <-->|"commands and status"| Agent["HexaAgent"]
    Agent <-->|"mute, gain, and capture status"| Audio["OS audio & camera controls"]
    Agent <-->|"snapshots and settings"| Files["Local files"]
    UI <-->|"setup and shortcuts (REST)"| HA["Home Assistant"]
    Agent <-->|"door sensor (WebSocket) & MPD"| HA
    Agent <-->|"optional audio, sensors, alerts, commands, power"| MQTT["MQTT broker"]
```

- The native desktop event loop owns the tray, `softbuffer`-rendered Settings dialogs, shortcut recording, single-instance focus IPC, and interactive system notifications. It refreshes the indicator when observed status changes. [Desktop source](src/desktop.rs) · [Event loop](src/desktop/event_loop.rs) · [Instance IPC](src/instance.rs)
- The agent worker handles audio/camera changes, local mic shortcuts, power events, door state, hardware/session/context telemetry, built-in MPD media server, inbound HA notifications, allowlisted custom commands, and optional MQTT traffic. Home Assistant action calls run separately. It verifies microphone state before updating the tray and Home Assistant. Privacy snapshots are saved per input so a protection session can restore the previous state across restarts. [Agent](src/agent.rs) · [Privacy](src/privacy.rs) · [MQTT worker](src/agent/network.rs) · [MPD server](src/agent/mpd.rs)
- OS adapters subscribe to audio and camera changes and read back recording endpoints and active capture apps. Audio uses Core Audio endpoint mute on Windows, native mute (with zero input gain fallback) on macOS, and PulseAudio/PipeWire-Pulse source mute (skipping playback monitors) on Linux. Camera detection uses CoreMediaIO on macOS, `ConsentStore\webcam` on Windows, and PipeWire / V4L2 on Linux. [Audio adapters](src/audio/) · [Camera adapters](src/camera/)
- Home Assistant connection settings and additional shortcut bindings are stored locally in `home-assistant.json` and `ha-shortcuts.json`. Sensitive secrets (Home Assistant access token, MQTT password, and MPD password) are stored in the OS secret manager (macOS Keychain, Windows Credential Manager, or Linux `secret-tool`) when available, falling back to `home-assistant.json` and `config.toml` only when unavailable. MQTT publishes switch state and availability changes, with a last will to mark the computer offline, and uninstall cleanup purges owned HA/MQTT entries. [Home Assistant client](src/home_assistant.rs) · [Keychain storage](src/keychain.rs) · [Uninstall cleanup](src/uninstall.rs)

## Performance

HexaAgent is event-driven: it reads microphone state when the operating system reports an audio change, a user sends a command, or Home Assistant changes the door state, and blocks while idle with no scheduled audio polling when event subscriptions are healthy.

As a fallback when audio change notifications are not ready, protected mode lacks OS sleep/wake monitoring, or while locked on Windows, HexaAgent checks every **750 ms** normally and **250 ms** while locked. Camera usage is event-driven with a **30 s** refresh/backstop on macOS and Windows (**5 s** on Linux), and optional MQTT hardware readings default to **30 s** (configurable from **5–3600 s**).

### Cross-platform benchmark summary (`0.1.0` release builds)

Measured on native release binaries (`opt-level = "s"`, LTO, stripped) across **macOS 27.2** (Apple M3 Pro, 11-core, 18 GiB RAM, ARM64), **Windows 11 10.0.26300** (AMD Ryzen 7 3700X, 16 threads, 16 GiB RAM, x64, interactive desktop Session 1), and **Linux** (Ubuntu 24.04 on WSL2 `6.6.87.2`, AMD Ryzen 7 3700X, 16 vCPU, 7.7 GiB RAM, x64, WSLg X11/Wayland + PulseAudio). Primary RAM uses each OS's standard memory metric: **Physical Footprint** on macOS (Activity Monitor), **Private Working Set** on Windows (Task Manager), and **PSS** on Linux.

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

### Latency and user-simulation responsiveness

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

See [Performance benchmarks](docs/usage.md#performance-benchmarks) for full thread, handle/FD, context-switch, memory breakdown, and methodology details.

| What to measure | How to check |
| --- | --- |
| Idle CPU and memory | Wait for setup to finish. Watch HexaAgent for one minute in Task Manager, Activity Monitor, or your Linux system monitor. Record average CPU and peak memory and whether Home Assistant or MQTT was connected. |
| Mute and restore timing | Use your system's sound settings or a short recording to check the input after a shortcut press or a door change. Repeat with each microphone you use. The door must stay closed for three seconds before automatic restoration. |
| Installer size | Check the file size beside your download in **Releases → Assets**. |

Driver response and operating system scheduling affect the time between an event and confirmed mute. Home Assistant state updates use the live WebSocket subscription. MQTT uses its regular keepalive traffic when enabled.

## Roadmap and contributions

New features can extend the desktop controls, the Home Assistant integration, or the platform adapters. Follow **Releases** for features as they become available. Use the project's **Issues** tab to propose a feature or report a compatibility issue.

HexaAgent is available under the [MIT license](LICENSE). See [CHANGELOG.md](CHANGELOG.md) for release notes and [SECURITY.md](SECURITY.md) for reporting vulnerabilities.
