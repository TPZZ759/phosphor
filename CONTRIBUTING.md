# Contributing to Phosphor

Thank you for your interest in improving **Phosphor**! Phosphor is a single-binary Rust + vanilla web OLED cinema client for Xtream Codes IPTV on Windows 10/11.

## Prerequisites

- **Rust (stable)** with `clippy` (`rustup component add clippy`)
- **FFmpeg & FFprobe** on `PATH` (`winget install Gyan.FFmpeg`)
- **Node.js** (only for `node --check public/app.js` syntax verification — there is no frontend build step)
- **mpv** (optional, recommended for HDR10/Dolby Vision and GLSL shader testing: `winget install shinchiro.mpv`)

## Architecture Principles

1. **Zero frontend build step.** Keep `public/` in clean, dependency-free HTML, CSS, and JavaScript. Pure `#000000` OLED backgrounds are a core design invariant.
2. **Single-connection provider discipline.** All upstream IPTV requests must respect the unified `SlotArbiter` (`server/src/slot.rs`) so single-connection accounts are never kicked or throttled.
3. **Crash-proof local persistence.** Critical JSON writes (`state.json`, `config.json`, `meta.json`) go through `store::atomic_write` with `.bak` recovery and rolling daily backups.
4. **No third-party IPTV content.** Phosphor is strictly a player client. Never hardcode, link to, or recommend IPTV providers, playlists, or stream URLs.

## Local Verification Checklist

Before opening a pull request, run the same checks enforced by `.github/workflows/ci.yml`:

```powershell
# 1. Rust unit & integration tests, Clippy lints, and release build
Push-Location .\server
cargo test --locked
cargo clippy --all-targets --locked
cargo build --release --locked
Pop-Location

# 2. Frontend JS syntax check
node --check .\public\app.js

# 3. PowerShell AST validation
foreach ($f in @(".\setup.ps1", ".\server\deploy-when-idle.ps1") + (Get-ChildItem ".\scripts\*.ps1").FullName) {
  $e = $null
  [System.Management.Automation.Language.Parser]::ParseFile($f, [ref]$null, [ref]$e) | Out-Null
  if ($e.Count -gt 0) { throw "Syntax errors in $f`:`n$($e | Out-String)" }
}
```

## Testing & Privacy Rules

- **Never probe live IPTV providers in tests.** Use local synthetic media (e.g., `ffmpeg` `lavfi` test streams) or unit-test fixtures instead.
- **Never commit secrets or personal data.** `config.json`, `data/`, `server/target/`, and compiled `.exe` binaries are gitignored and must never be committed.
- **Keep code hardware- and user-agnostic.** Do not commit personal filesystem paths, LAN IP addresses, specific monitor/GPU model names, or provider names.

## Pull Request Guidelines

- Keep PRs focused on a single feature or bug fix.
- Add or update unit tests in `server/src/` when modifying backend logic (especially `slot.rs`, `spool.rs`, `livebuf.rs`, `store.rs`, `catalog.rs`, `skipdb.rs`, or `mpv.rs`).
- Update `README.md`, `config.example.json`, or `AGENTS.md` if your change introduces a new shortcut, environment variable, or configuration option.
