# Security Policy

## Reporting a Vulnerability

Please do not open public GitHub issues for security vulnerabilities.

Report security issues privately via [GitHub Security Advisories](https://github.com/killerQueen69/HexaAgent/security/advisories/new) or contact `support@hexatech.homes`. Include the affected version, operating system, reproduction steps, and impact.

## Scope & Security Model

- HexaAgent runs locally and never records or transmits microphone audio or camera video.
- Secrets (Home Assistant access token, MQTT password, MPD password) are stored in the OS secret manager (macOS Keychain, Windows Credential Manager, or Linux Secret Service) when available.
- Custom commands and remote power controls are opt-in and explicitly allowlisted in local configuration.
