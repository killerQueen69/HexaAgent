# Changelog

All notable changes to HexaAgent are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-30

Initial open-source release of HexaAgent for Windows, macOS, and Linux.

### Added

- **Home Assistant & Desktop bridge**
  - Two-mode first-run setup (**Home Assistant & Desktop** or **Plugins only**) and a master **HA features** toggle in **Settings** (`host_features` in `config.toml`).
  - Direct Home Assistant REST and WebSocket API connection with configurable Home Assistant entity shortcuts (lights, switches, buttons, scenes, scripts, automations, sensors) and per-shortcut notification toggles.
  - Active microphone and camera usage detection with app attribution on macOS (CoreAudio / CoreMediaIO), Windows (Core Audio / `ConsentStore\webcam`), and Linux (PulseAudio / PipeWire-Pulse / V4L2) without recording audio or opening camera streams.
  - Configurable MQTT discovery presets (**Minimal**, **Recommended**, **Everything**) and granular entity controls for speaker mute/volume, playback buttons, built-in MPD media server (Home Assistant TTS & audio playback including FLAC), microphone/camera usage sensors, hardware telemetry (CPU, GPU, RAM, storage, battery, AC/charging, laptop lid, network/Wi-Fi, temperatures with optional PawnIO sensor service on Windows), session/idle/active-window sensors, inbound interactive notifications (with auto-provisioned HA script), opt-in custom local commands, and opt-in remote power controls (lock, sleep, display off, restart, shutdown with cancellable 5 s countdown, native Wake on LAN button, and combined Power switch).
- **Sidecar plugin platform & official plugins**
  - Lightweight NDJSON `protocol = 1` sidecar plugin runtime with 1-click HTTPS + SHA-256-verified catalog install, update, restart, enable/disable, and uninstall via `plugins-catalog.json` in **Plugins**.
  - **Hexa-MicPrivacy (`hexa-mic-privacy`)**: Automatic door-sensor microphone privacy lock (configurable 0–60 s close release delay, optional temporary manual unmute while open), optional desktop focus switching with return-on-close, global microphone mute hotkey (`Ctrl+Shift+M` by default), tray mute toggle & status icon state, and optional Home Assistant MQTT entities.
  - **LocalSend (`hexa-localsend`)**: LAN file & text transfer compatible with LocalSend mobile (HTTPS TLS + UDP multicast discovery on `224.0.0.167:53317` + manual IP/port, PIN protection, Quick Save, Favorites, Web Share, clipboard send/auto-copy, received-file notifications & UI actions, macOS and Windows tray drop box, OS right-click Share integration for macOS Finder Share Extension & Services, Windows Explorer & SendTo, and Linux Dolphin/Nautilus/Nemo, plus HA MQTT switches).
  - **HexaFlow (`hexa-flow`)**: Cross-platform IF-THEN file automation across watched folders with live filesystem watching, stability guard, Dry Run, Run Now, and rule history/undo; conditions for extensions, name/regex/glob, media filename parsing, screenshots, PDF page count, file size, file age, and OS platform; actions for move, copy, rename, move to trash, delete, extract archive, macOS DMG install, and direct executable scripts; built-in stdio MCP server (`hexa-flow --mcp`) and one-shot CLI (`hexa-flow cli`) for AI-assisted rule authoring; plus HA MQTT switch.
  - **Hexa-KVM (`hexa-kvm`)**: Cross-platform LAN software KVM for sharing mouse, keyboard, and clipboard across macOS (CoreGraphics), Windows (Win32 hooks / `SendInput`), and Linux (X11 / `XTest`); Host and Client roles, configurable screen-edge crossing, self-signed TLS 1.3 control channel with HMAC pairing authentication and ChaCha20-Poly1305 encrypted UDP motion datagrams (port `4242`), custom pause/resume & emergency release hotkey (`Ctrl+Alt+Escape`), Cmd/Ctrl swap, clipboard sync modes, and HA MQTT switch.
- **Cross-platform native Home Assistant widgets & CLI**
  - Authenticated localhost widget bridge (`Settings → Native widgets`) supporting `switch`, `light`, `input_boolean`, `button`, `scene`, `script`, `automation`, `sensor`, and `binary_sensor` entities.
  - **macOS**: Embedded `HexaAgentWidgets.appex` WidgetKit Desktop Widgets and Control Center controls.
  - **Windows 11**: Sparse MSIX (`HexaAgentWidgets.msix`) and `IWidgetProvider` COM server for Windows 11 Widgets Board with customizable Adaptive Cards.
  - **Linux**: Bundled KDE Plasma 6 Plasmoid (`homes.hexatech.hexaagent`), GNOME Shell Quick Settings extension (`hexa-agent@hexatech.homes`), and `hexa-agent widget` CLI (`list`, `state`, `trigger`, `toggle`, `set`, `refresh`, `watch`, `waybar`) for scripts, Waybar, and Polybar.
- **Native desktop UI, security, performance & packaging**
  - Software-rendered `softbuffer` Settings and onboarding UI (direct `IOSurface` pool on macOS, `mmap` canvas/fonts + `GDK_GL=disable` + `malloc_trim` on Linux, DIB tray drop panel on Windows), single-instance focus IPC, graceful `--upgrade-stop` handoff, and `--uninstall-cleanup`.
  - Cross-platform native interactive notifications with per-category toggles and optional alert sound.
  - OS secret manager storage for Home Assistant tokens, MQTT passwords, and MPD passwords (macOS Keychain, Windows Credential Manager, Linux Secret Service).
  - Native release installers for Windows x64 (`.exe` with optional PawnIO and Windows 11 Widgets tasks), macOS Apple Silicon and Intel (`.dmg` with embedded WidgetKit and Finder Share extensions), and Linux x64 and ARM64 (`.deb`, `.rpm` OpenPGP-signed, and `.flatpak` on `org.gnome.Platform` 48), plus per-platform plugin binaries and `plugins-catalog.json`.

[Unreleased]: https://github.com/killerQueen69/HexaAgent/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/killerQueen69/HexaAgent/releases/tag/v0.1.0
