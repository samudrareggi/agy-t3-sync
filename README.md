# agy-t3-sync

Single-binary, cross-platform CLI & background daemon that keeps **T3 Code**'s built-in `oauth-personal` **Antigravity** provider synchronized with `antigravity-tools` (`agy`), automatically rotates accounts based on quota or schedule, and safely recycles idle T3 `antigravity acp` worker processes without interrupting active turns.

## Features

- **Real-time token sync (`oauth-personal`)**: Watches `~/.gemini/antigravity-cli/antigravity-oauth-token` every 5 seconds and atomically syncs it into active, managed T3 Code `oauth-personal` Antigravity profiles (skipping `gemini-api-key` / proxy, disabled, orphaned, and excluded profiles), with automatic backup rotation (keeping the latest 3 backups).
- **Multi-profile targeting & collision avoidance**: Resolves T3 profile names (`instanceId` / `displayName`) from `<T3CODE_HOME>/userdata/settings.json`, supports `--sync-profiles` / `--exclude-profiles` scoping across sync, idle restarts, and activity deferral, and automatically reserves accounts active in any unmanaged enabled profile (whether listed in `--exclude-profiles` or omitted from `--sync-profiles`) during rotation (`avoid_excluded_profile_accounts`).
- **Quota & schedule auto-rotate**: Monitors active account quota via `antigravity-server` (`http://127.0.0.1:8045`), automatically triggers `antigravity-tools switch <email> --target agy` when remaining quota falls below threshold (`<= 10%` by default), and supports `quota`, `schedule`, and `hybrid` modes.
- **Idle-safe process recycling (`auto_restart_idle`)**: Reads T3 Code's `statev2.sqlite` strictly read-only to identify stale `antigravity acp` workers from before the latest rotation. Idle workers are restarted cleanly (so the next turn resumes on the new account via `session/resume`), while running turns, pending approvals, or background tasks remain untouched until finished + grace period.
- **Per-bucket status view (`status`)**: Refreshes live quotas via `antigravity-server` by default (use `--no-refresh` for cached data) and displays remaining quota across **Gemini Models** and **Claude & GPT Models** with both **5-hour** and **Weekly** windows plus reset countdowns.
- **Zero-dependency single binary**: Native Rust binary (bundled SQLite & rustls TLS) with automatic background service setup (`systemd --user` on Linux, Startup folder shortcut on Windows, LaunchAgent on macOS).

## Quick Install

### Linux / macOS

```sh
curl -fsSL https://raw.githubusercontent.com/samudrareggi/agy-t3-sync/main/install.sh | sh
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/samudrareggi/agy-t3-sync/main/install.ps1 | iex
```

Both installers verify the release SHA-256 checksum against `SHA256SUMS`, install `agy-t3-sync` into your user bin directory, run `agy-t3-sync doctor`, and register the background service (`agy-t3-sync install`).

## Prerequisites

1. **T3 Code** signed in with an Antigravity **Google account** (`oauth-personal`).
2. **[Antigravity-Manager](https://github.com/lbjlaq/Antigravity-Manager/releases)** (`antigravity-tools` + `antigravity-server`) installed with your accounts imported.
3. **Linux only**: `libsecret-tools` (`secret-tool`) and an unlocked GNOME Keyring / Secret Service session (`gnome-keyring-daemon --unlock`) so `antigravity-tools switch` can update `agy` credentials in the background.

Run diagnostics anytime:

```sh
agy-t3-sync doctor
```

## CLI Usage

```sh
agy-t3-sync status                              # Live-refresh sync, service, and 5h/weekly quota status
agy-t3-sync status --no-refresh                 # Read cached quota instantly without calling server
agy-t3-sync doctor                              # Verify T3 profiles, binaries, keyring, and services
agy-t3-sync rotate-now                          # Switch immediately to highest-quota healthy account
agy-t3-sync rotate-next                         # Switch round-robin to next healthy account
agy-t3-sync restart-agy                         # Stop idle/other stale T3 agy ACP processes now
agy-t3-sync once                                # Run a single token sync pass
agy-t3-sync install [--no-server]               # Install & start background watcher (and server)
agy-t3-sync uninstall [--with-server]           # Stop & remove background service
```

### Auto-Rotate & Multi-Profile Configuration

```sh
agy-t3-sync config --groups gemini,claude --threshold 15
agy-t3-sync config --mode hybrid --schedule-minutes 60
agy-t3-sync config --auto-restart-idle --idle-grace 5
agy-t3-sync config --disable                    # Keep token sync running without auto-rotation

# Multi-profile T3 Code scoping (match by instanceId, displayName, or >=6-char directory hash prefix)
agy-t3-sync config --exclude-profiles antigravity_secondary
agy-t3-sync config --sync-profiles antigravity
agy-t3-sync config --clear-exclude-profiles --clear-sync-profiles
agy-t3-sync config --avoid-excluded-accounts true
```

When T3 Code has multiple Antigravity provider instances in `<T3CODE_HOME>/userdata/settings.json`, `agy-t3-sync` automatically skips disabled and orphaned profile folders. Profiles excluded via `--exclude-profiles` (or omitted from `--sync-profiles`) keep their own OAuth tokens, are never restarted by `auto_restart_idle` or `restart-agy`, and do not block auto-rotation of managed profiles. With `avoid_excluded_profile_accounts` enabled (default), rotation also reserves accounts currently active in any unmanaged enabled profile (both profiles listed in `--exclude-profiles` and profiles omitted from `--sync-profiles`) so managed and pinned profiles do not drain the same account's quota.

Automatic rotation checks local activity just before switching accounts. It defers while T3 reports Antigravity runs, pending requests or background work, or while Orca reports an Antigravity agent as working, blocked or waiting. An unreadable T3 database or an unavailable, incomplete or unrecognized inventory from an installed Orca also defers rotation. The watcher logs the reason and checks quota and candidates again on its regular interval. Manual `rotate-now` and `rotate-next` still switch immediately.

The guard reads the configured `T3CODE_HOME` (default `~/.t3`) and runs `orca agent list --environment local --json` if Orca is installed. Make `orca-ide` or `orca` available on the watcher's PATH or in `~/.local/bin`. This covers work visible to those two local manager inventories. Standalone Antigravity processes, Orca terminals that have yet to report, and other T3 data directories are outside that inventory. The managers can start new work between the activity read and the account write.

To activate after installing a build with the guard, restart the watcher using your normal service workflow. If you use the CLI to register the watcher, run the updated `agy-t3-sync install --no-server` with your existing `--interval` if customized. The quota threshold remains in the existing config.

Legacy `--status`, `--doctor`, `--install`, `--uninstall`, `--rotate-now`, `--rotate-next`, `--restart-agy`, `--rotate-config`, and `--once` flags are also supported.

## Agent Skill (`/agy-t3-sync`)

This repository ships an open-standard agent skill at [`.agents/skills/agy-t3-sync/SKILL.md`](.agents/skills/agy-t3-sync/SKILL.md) so you can check quotas, rotate accounts, run diagnostics, or update auto-rotate config with `/agy-t3-sync` in Antigravity / T3 Code, Claude Code, and Codex.

Install across your agents:

```sh
npx skills add samudrareggi/agy-t3-sync
```

Or link/copy `.agents/skills/agy-t3-sync` manually into `~/.gemini/config/skills/`, `~/.claude/skills/`, or `~/.codex/skills/`.

Examples inside chat/TUI:

```text
/agy-t3-sync
/agy-t3-sync cached
/agy-t3-sync rotate
/agy-t3-sync next
/agy-t3-sync doctor
/agy-t3-sync config --threshold 15
```

## Security & Privacy

- Reads `~/.gemini/antigravity-cli/antigravity-oauth-token` directly from `$HOME` (immune to T3's `GEMINI_HOME` override).
- Enforces private file permissions on Unix (`0700` for config/backup directories, `0600` for tokens, logs, config, and lock files).
- Never logs OAuth tokens, refresh tokens, API keys, or admin passwords; error lines are sanitized before logging.
- Binds `antigravity-server` strictly to `127.0.0.1:8045` when managed by `install`.

## Build from Source

```sh
git clone https://github.com/samudrareggi/agy-t3-sync.git
cd agy-t3-sync
cargo build --release
./target/release/agy-t3-sync install
```
