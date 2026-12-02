# Security Policy

## Supported Versions

Security fixes are applied to the `main` branch and included in the latest Windows release on [GitHub Releases](https://github.com/TPZZ759/phosphor/releases).

| Version | Supported |
| --- | --- |
| `main` / latest release | Yes |
| Older releases | Best-effort (upgrade to latest) |

## Reporting a Vulnerability

If you discover a security vulnerability in Phosphor (such as an SSRF, local file read, command injection, cross-origin bypass, or credential leak):

1. **Do not open a public GitHub issue** with exploit details or sensitive logs.
2. Report it privately using **GitHub Security Advisories** ("Report a vulnerability" under the repository's **Security** tab).
3. Include:
   - A clear description of the issue and affected file/endpoint.
   - Minimal reproduction steps using synthetic/local test data.
   - Any suggested remediation if you have one.

We aim to acknowledge reports within 72 hours and ship a fix promptly.

## Security Boundaries & Threat Model

Phosphor is designed as a **local single-user desktop media client** running on Windows 10/11:

- **Localhost API isolation (`127.0.0.1:7878`).** The main HTTP server binds to loopback and enforces `Host` / `Origin` checks (`localhost_guard`) so external websites cannot invoke local playback, shutdown, or configuration endpoints.
- **Opt-in LAN Phone Remote (`:7880`).** Disabled by default. When enabled in Settings, pairing requires scanning a one-time QR token and only exposes playback/navigation controls — never configuration secrets or filesystem access.
- **Credential hygiene.** Xtream Codes credentials and optional API keys live solely in your local `config.json` (gitignored). Never paste `config.json`, `data/state.json`, or raw stream URLs containing usernames/passwords into public bug reports or discussions.
- **External subtitle & DLNA safety.** Subtitle fetches are restricted to safe HTTP(S) subtitle hosts, FFmpeg/Whisper invocations never accept arbitrary local filesystem or SMB UNC paths from untrusted inputs, and DLNA SSDP discovery scopes control requests strictly to the responding LAN device.
- **Player-only disclaimer.** Phosphor does not host, bundle, or distribute streams or third-party playlists.
