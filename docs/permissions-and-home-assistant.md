# Permissions and Home Assistant Setup Explained

This guide explains, in plain language, **which permissions HexaAgent asks for**, **why it needs them**, and **what it automatically creates inside Home Assistant** when you turn on optional features.

You can use HexaAgent completely offline without Home Assistant, an account, or any optional permissions — including in **Plugins only** mode. Every extra permission, plugin, native widget, and Home Assistant helper is **opt-in**—only enabled when you turn on the feature that needs it.

---

## What HexaAgent Never Does

Before looking at what HexaAgent uses, here is what it **never** asks for or does:

- **Never records audio:** HexaAgent does **not** ask for microphone recording permission. It only checks whether your mic is in use (and, with **Hexa-MicPrivacy**, flips the system mute switch).
- **Never opens your camera:** HexaAgent does **not** ask for camera permission and never captures video. It only reads the operating system's status flag to see if another app is using the camera.
- **Never runs arbitrary remote commands:** Home Assistant can only trigger actions you explicitly add and enable under **Commands**.
- **Never installs unverified plugins:** Official catalog downloads in **Plugins** require HTTPS and verify SHA-256 digests before installation.
- **Never modifies your own Home Assistant automations or scripts:** Everything HexaAgent creates in Home Assistant is clearly labeled as managed by HexaAgent and is removed automatically if you turn the feature off or uninstall HexaAgent.

---

## Part 1: Permissions HexaAgent Uses (and Why)

### Everyday permissions (all platforms)

| Permission | Why HexaAgent uses it | Optional? | If you leave it off |
| --- | --- | --- | --- |
| **Desktop notifications** | Shows helpful alerts on your screen—for example, mic/camera activity warnings, shortcut confirmations, a 5-second **Cancel** countdown before remote shutdown, received **LocalSend** files, plugin notices, or rich alerts sent from Home Assistant. Alerts are silent by default, and you can toggle each category under **Settings → Desktop notifications → Configure**. | Yes | HexaAgent still works normally; you just won't see pop-up banners. |
| **Start at login** | Starts HexaAgent automatically in the background when you sign into your computer, so plugins, native widgets, keyboard shortcuts, and Home Assistant sensors are always ready. | Yes | Open HexaAgent manually whenever you want to use it. |
| **OS Password Vault** (macOS Keychain, Windows Credential Manager, Linux Secret Service) | Stores your Home Assistant token, MQTT password, and media player password encrypted in your system's built-in password manager instead of plain text files. Skipped on fresh or Plugins-only setups so startup never prompts unnecessarily. | Automatic | Falls back to saving settings in your private local HexaAgent config folder. |

### macOS-specific permissions

Apple's privacy settings split desktop controls into separate switches. HexaAgent only asks for a switch when you turn on a feature that needs it (manage shortcuts to these panels under **Settings → Permissions**):

- **Local Network** (*macOS 15 and newer — System Settings → Privacy & Security → Local Network*)
  - **Why:** macOS blocks apps from talking to devices on your home Wi-Fi or Ethernet unless you allow Local Network access. Needed for your local Home Assistant server, MQTT broker, built-in media player, **LocalSend** LAN transfers, and **Hexa-KVM**.
  - **If you leave it off:** Local features and **HexaFlow** still work; LAN features (Home Assistant, MQTT, LocalSend, Hexa-KVM) cannot reach local peers.
- **Permission to send keys** (*System Settings → Privacy & Security → **Device Control and Data Access** on macOS 27.0–27.2, **System & App Protection Override** on macOS 27.3+, or **Accessibility** on earlier macOS*)
  - **Why:** macOS requires this before an app can capture/simulate input or switch windows for you. Used **only** for:
    1. **Remote Lock** (triggers the Mac lock-screen shortcut),
    2. **Hexa-MicPrivacy** desktop focus switching when a door opens,
    3. **Media playback keys** (Play/Pause/Next/Previous fallback when a player doesn't respond directly),
    4. **Custom commands** configured to press a keyboard shortcut, and
    5. **Hexa-KVM** mouse/keyboard capture (`CGEventTap`) and injection (`CGEventPost`).
  - **If you leave it off:** Microphone/camera awareness, door mute, hardware sensors, Home Assistant shortcuts, native widgets, LocalSend, and HexaFlow all still work.
- **Automation → System Events** (*System Settings → Privacy & Security → Automation*)
  - **Why:** Only requested if you enable **Remote shutdown** or **Remote restart**. macOS asks once so HexaAgent can politely ask macOS to shut down or restart (which still lets you save open documents).
  - **If you leave it off:** Only remote shutdown and restart are unavailable. (Remote sleep and display-off use Apple's built-in `pmset` tool and do not need this permission.)
- **Files and Folders** (*Desktop, Documents, Downloads, Removable Volumes, Network Volumes*)
  - **Why:** Only prompted by macOS if you add one of those protected folders to **HexaFlow** rules or save **LocalSend** files there.
  - **If you leave it off:** Only automation or transfers targeting that specific folder are blocked.
- **Location Services (NOT requested by HexaAgent)**
  - On macOS 14+, Apple hides your Wi-Fi network name (`SSID`) from apps unless Location Services is granted. HexaAgent does **not** ask for your location—if macOS hides the Wi-Fi name, HexaAgent simply leaves that sensor blank.

### Windows-specific permissions

- **Standard user account (no admin needed to run):** HexaAgent, its plugins, and the Explorer **Send with Hexa LocalSend** context menu (`HKCU`) run under your normal Windows account without administrator privileges.
- **Shut down the system (`SeShutdownPrivilege`):** Standard Windows accounts already have this right. HexaAgent checks for it only when you turn on **Remote shutdown** or **Remote restart** so it can warn you early if a work/school policy blocks shutdowns.
- **Optional hardware temperature service (PawnIO):** Windows does not give normal apps access to CPU or motherboard temperature sensors. If you want CPU or chipset temperature readings in Home Assistant, you can optionally install PawnIO during setup—HexaAgent uses official signed, read-only PawnIO modules (`AMDFamily17`, `IntelMSR`, `IntelPCHThermal`) solely to read temperatures. Everything else works without it.
- **Optional Windows 11 Widgets Board registration:** Registering `HexaAgentWidgets.msix` (via the installer task or **Settings → Native widgets → Register**) registers HexaAgent's Sparse MSIX package for your user account so the Windows 11 Widgets Board can host HexaAgent's Adaptive Card widgets.

### Linux-specific permissions

- **Desktop session access (PulseAudio / PipeWire-Pulse & D-Bus):** HexaAgent runs inside your normal desktop login session so it can read mic/camera status, show desktop notifications, and run plugins.
- **Power & lock (`systemd` / `logind` / `polkit`):** Only used if you enable remote lock, sleep, restart, or shutdown. It relies on the same standard desktop permissions your power menu uses.
- **X11 (`XTest`) for shortcuts & Hexa-KVM:** Global shortcuts and **Hexa-KVM** input capture/emulation require an X11 session; on Wayland, use the tray menu, native KDE/GNOME widgets, `hexa-agent widget` CLI, or Home Assistant.

### Home Assistant token permissions

When you connect HexaAgent to Home Assistant, you paste a **Long-Lived Access Token** from your Home Assistant profile:

- **Regular user token:** Enough for Home Assistant keyboard shortcuts, native widgets, and **Hexa-MicPrivacy** door monitoring.
- **Administrator token:** Needed only if you want HexaAgent to automatically set up the **Home Assistant helpers** described below (Wake-on-LAN, Combined Power switch automation, Notification script, and native Media Player) so you don't have to write any YAML by hand.

---

## Part 2: What HexaAgent Creates in Home Assistant (and Why)

Normally, connecting advanced desktop features to Home Assistant requires editing configuration files, writing YAML templates, or installing third-party HACS add-ons. To make setup effortless for non-technical users, HexaAgent can automatically create up to **three helpers** (plus a built-in Wake-on-LAN button) inside your Home Assistant—**only when you turn on the matching feature**.

Every item HexaAgent creates is tagged with a HexaAgent description so it is easy to recognize and safe to remove.

### 1. The Automation — *"HexaAgent wake for `<computer>`"*

- **When it is created:** Only when you turn on **Wake on LAN**, **Remote shutdown**, and **Combined power switch** under **HA Entities → Power controls → Power settings**.
- **What it is:** A single, small Home Assistant automation (`HexaAgent wake for pc`, `HexaAgent wake for mac`, etc.) that pairs with Home Assistant's built-in **Wake on LAN** button.
- **Why we create it:**
  - When your computer is turned off, HexaAgent is not running—so your computer cannot hear a normal MQTT command to turn itself back on.
  - To give you one simple **Power** switch in Home Assistant (**On** = wake your computer, **Off** = shut it down safely), Home Assistant needs a tiny bridge to handle the **On** side while the computer is asleep or off.
  - When you flip the **Power** switch **On**, this automation hears the wake request, checks that the message is fresh (less than 10 seconds old) and that the computer isn't already on, and presses Home Assistant's built-in **Wake on LAN** button to send a wake-up signal over your network.
- **How it is cleaned up:** Turn off **Combined power switch** (or disable Wake or Remote shutdown) and save, or uninstall HexaAgent—the automation is deleted automatically.

### 2. The Script — *"Notify HexaAgent `<Computer>`"*

- **Entity ID:** `script.hexa_agent_<node>_notify` (for example, `script.hexa_agent_pc_notify` or `script.hexa_agent_mac_notify`)
- **When it is created:** Only when you turn on **Desktop notifications from HA** under **HA Entities → Activity & presence** while connected to the Home Assistant API.
- **What it is:** A ready-to-use Home Assistant **Script** with friendly fill-in-the-blank form fields inside Home Assistant's visual Automation editor.
- **Why we create it:**
  - Sending plain text notifications is easy, but sending rich notifications—with a **Title**, **Subtitle**, **Image** (like a front-door camera snapshot), **Sound toggle**, **Tag** (to update an existing alert), or **Action buttons** (buttons you can click or reply to right on your desktop)—would normally require hand-crafting JSON code over MQTT.
  - By creating this script for you, you can pick **Notify HexaAgent PC / Mac / Linux** from Home Assistant's visual menu, type your message, pick an image or toggle sound, and click Save—zero code required.
- **How it is cleaned up:** Turn off **Desktop notifications from HA** or uninstall HexaAgent—the script is deleted automatically.

### 3. MPD (Music Player Daemon) — Native Home Assistant Media Player

- **Entity ID:** `media_player.<node>_media_player`
- **When it is created:** Only when you turn on **Media player** under **HA Entities → Sound & media**.
- **What it is:** A tiny, built-in **Music Player Daemon (MPD)** server running inside HexaAgent on your computer (default port `6600`), automatically connected to Home Assistant's official built-in **MPD** integration.
- **Why we create it:**
  - Home Assistant does not include a built-in "MQTT Media Player" entity. Without MPD, you would have to install a custom third-party integration or maintain complex YAML templates just to get a proper Media Player card.
  - Home Assistant *does* ship with an official **MPD** integration out of the box. By running a lightweight, password-protected MPD server inside HexaAgent and registering it automatically:
    1. You get a **native Home Assistant Media Player card** showing what is playing on your computer with Play, Pause, Skip, and Volume controls.
    2. You can use Home Assistant's **Text-to-Speech (TTS)** and **Play media** actions to speak announcements (like *"Laundry is done"* or *"Someone is at the front door"*) or play sounds directly through your computer's speakers.
    3. HexaAgent automatically names the device after your computer, matches its Home Assistant Area, and adds a **Visit** link from the HexaAgent MQTT device page straight to the media player.
- **Security:** HexaAgent automatically generates a strong random 128-bit password for the MPD server and saves it in your OS password vault. Only Home Assistant (with that password) can connect to it.
- **How it is cleaned up:** Turn off **Media player** or uninstall HexaAgent—HexaAgent stops the built-in MPD server and removes the MPD integration entry from Home Assistant automatically.

---

## Quick Summary: How Everything Gets Cleaned Up

You are never stuck with leftover clutter in Home Assistant:

- **Turn off a feature in Settings:** HexaAgent immediately removes the matching Home Assistant automation, script, Wake-on-LAN entry, or MPD integration it created.
- **Uninstall HexaAgent:** The Windows uninstaller, macOS [uninstall.sh](../packaging/macos/uninstall.sh), and Linux package removal (`apt remove` / `dnf remove`) automatically run HexaAgent's cleanup step to remove retained MQTT topics and every Home Assistant automation, script, and integration entry that HexaAgent created.
- **Your own items stay safe:** HexaAgent checks its ownership tag before deleting anything and never removes automations, scripts, or integrations that you created yourself.
