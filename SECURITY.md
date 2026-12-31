# Security Policy

## Reporting a Vulnerability

Please do not open public GitHub issues for security vulnerabilities.

Report security issues privately via [GitHub Security Advisories](https://github.com/killerQueen69/HexaAgent/security/advisories/new) or contact `support@hexatech.homes`. Include the affected version, operating system, reproduction steps, and impact.

## Scope & Security Model

- HexaAgent runs locally and never records or transmits microphone audio or camera video.
- Secrets (Home Assistant access token, MQTT password, MPD password) are stored in the OS secret manager (macOS Keychain, Windows Credential Manager, or Linux Secret Service) when available.
- Custom commands and remote power controls are opt-in and explicitly allowlisted in local configuration.
- Official sidecar plugin downloads from the catalog require HTTPS and verify SHA-256 digests before installation; each plugin runs in a separate process with explicit capability gating.
- **LocalSend** transfers use HTTPS TLS with optional PIN protection and manual confirmation (unless Quick Save is enabled).
- **Hexa-KVM** uses self-signed TLS 1.3 with HMAC pairing-secret authentication for control traffic and ChaCha20-Poly1305 encryption for UDP motion datagrams.
- **HexaFlow** rules containing `delete` or `run_script` actions created via its MCP server or CLI default to disabled unless explicitly confirmed.
- The native widget bridge binds to `127.0.0.1` only and authenticates every request with a per-session random bearer token stored with user-only permissions.
