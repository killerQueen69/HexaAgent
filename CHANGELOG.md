# Changelog

All notable changes to HexaAgent are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-13

Initial open-source release of HexaAgent for Windows, macOS, and Linux.

### Added

- **Local microphone & camera awareness**
  - Event-driven system microphone mute/unmute across Core Audio (Windows), CoreAudio (macOS), and PulseAudio/PipeWire-Pulse (Linux).
  - Active microphone and camera usage detection with app attribution on macOS (CoreMediaIO), Windows (`ConsentStore\webcam`), and Linux (PipeWire / V4L2) without opening camera streams.
  - Global microphone hotkey (`Ctrl+Shift+M` by default) and live status icon in the menu bar / system tray.
- **Home Assistant integration**
  - Direct REST and WebSocket API connection with configurable Home Assistant entity shortcuts (lights, switches, buttons, scenes, scripts, automations, sensors) and per-shortcut notification toggles.
  - Automatic door-triggered microphone privacy using Home Assistant binary door sensors, optional temporary manual unmute while open, 3-second close debounce, and optional desktop focus switching with return-on-close.
  - Native Home Assistant Wake on LAN button provisioning and auto-provisioned interactive notification script.
- **MQTT entities, audio & built-in media player**
  - Configurable MQTT discovery presets (**Minimal**, **Recommended**, **Everything**) and granular entity controls.
  - Microphone switch, speaker mute/volume, media playback controls, and built-in MPD media server for Home Assistant TTS and audio playback (including FLAC support).
  - Hardware telemetry sensors (CPU, memory, battery, storage, network/Wi-Fi, temperatures with optional PawnIO sensor service on Windows), session/activity/active-window sensors, inbound interactive notifications, opt-in custom local commands, and opt-in power controls with cancellable shutdown countdown.
- **Native desktop UI, security & packaging**
  - Lightweight native tray app and `softbuffer`-rendered Settings and first-run setup UI with single-instance IPC, graceful `--upgrade-stop` handoff, and `--uninstall-cleanup`.
  - Cross-platform native notifications with interactive actions and stacking/replacement tags.
  - OS secret manager storage for Home Assistant tokens, MQTT passwords, and MPD passwords (macOS Keychain, Windows Credential Manager, Linux Secret Service).
  - Native release installers for Windows x64 (`.exe`), macOS Apple Silicon and Intel (`.dmg`), and Linux x64 and ARM64 (`.deb` and `.rpm`, OpenPGP-signed).

[Unreleased]: https://github.com/killerQueen69/HexaAgent/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/killerQueen69/HexaAgent/releases/tag/v0.1.0
