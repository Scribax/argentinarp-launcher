# Argentina Roleplay — PC Launcher

Official open-source desktop launcher for **Argentina Roleplay** (GTA San Andreas / open.mp multiplayer roleplay community).

- **Website:** https://vps3.freepersonalbyscribax.com/rp/
- **Server IP:** `186.64.123.111:7777`
- **License:** [MIT](LICENSE)

---

## What It Does

`ArgentinaRP-Launcher` is a lightweight native Windows desktop application written in Rust (`tao` + `wry` / Microsoft Edge WebView2) that lets players connect to the Argentina Roleplay multiplayer server safely and reliably:

- **SHA-256 verified incremental updates:** downloads and verifies official server UI assets and community vehicle/skin packs over HTTPS before launching.
- **Transparent client-side anti-cheat verification:** checks the selected GTA San Andreas folder for unauthorized cheat scripts/mods (such as CLEO/Sobeit/MoonLoader) and performs an authenticated local handshake with the game server.
- **Isolated clean game copy management:** allows players to maintain an isolated clean installation directory under `%LOCALAPPDATA%\ArgentinaRP\game` without modifying their personal GTA folder.
- **Authenticated loopback IPC & overlays:** hosts a local-only authenticated TCP bridge (`127.0.0.1`) for in-game UI modals (`WebView2`) and live server status queries (SA-MP UDP query).
- **Safe self-updater:** verifies SHA-256 of official launcher releases before swapping binaries, with automatic rollback if startup fails.

> **Español:** Este es el código fuente oficial y abierto del Launcher de PC de **Argentina Roleplay**. Cualquier jugador puede auditar el código completo y verificar la firma digital de los binarios oficiales publicados en [Releases](../../releases).

---

## Building From Source

### Requirements
- Windows 10 / 11 (x64)
- [Rust toolchain](https://rustup.rs/) (`stable`, `x86_64-pc-windows-msvc` or `x86_64-pc-windows-gnu`)
- Microsoft Edge WebView2 Runtime (pre-installed on Windows 10/11)

### Build & Test
```powershell
cargo test
cargo build --release
```

The release executable is generated at `target\release\ArgentinaRP-Launcher.exe`. When distributing, place `WebView2Loader.dll` (Microsoft-signed, built into `target\release\build\webview2-com-sys-*\out\x64\`) in the same folder as the `.exe`.

*(Note: Official release builds inject the server anti-cheat handshake salt via the `ARP_AC_SHARED_SALT` build-time environment variable in GitHub Actions; local community builds automatically fall back to a local development salt.)*

---

## Code Signing Policy

Free code signing is provided by [SignPath.io](https://signpath.io/), using a certificate issued by the [SignPath Foundation](https://signpath.org/).

### Scope of Signed Artifacts
- Only official release binaries of **`ArgentinaRP-Launcher.exe`** are submitted for signing.
- Every signed binary is built **exclusively on GitHub-hosted CI runners** (`windows-latest`) via [`.github/workflows/release.yml`](.github/workflows/release.yml) directly from a tagged commit on this repository. Local developer builds are never signed.
- Companion `WebView2Loader.dll` ships with Microsoft's own digital signature and is never re-signed.

### Team Roles & Security
- **Committers / Reviewers / Approvers:** Project maintainer (`@Scribax` / Franco De Martos).
- Multi-Factor Authentication (MFA / 2FA) is mandatory on both GitHub and SignPath accounts for all maintainers and release approvers.
- Every release requires passing automated tests (`cargo test`) prior to signing.

### Privacy Statement
This program does not transfer any personal data, files, or telemetry to third parties. It connects exclusively to the official Argentina Roleplay server (`vps3.freepersonalbyscribax.com` / `186.64.123.111:7777`) and official GitHub Releases (`github.com/Scribax/argentinarp-launcher`) to fetch server status, news, verified game assets and launcher updates, and to transmit a one-way SHA-256 hardware identifier hash strictly for multiplayer anti-cheat enforcement.

### Verifying Official Signatures
After downloading `ArgentinaRP-Launcher.zip` from GitHub Releases or our official website and extracting it, you can verify the digital signature in PowerShell:

```powershell
Get-AuthenticodeSignature .\ArgentinaRP-Launcher.exe | Format-List
```

A valid official release shows `Status : Valid` and a certificate issued to **SignPath Foundation**.
