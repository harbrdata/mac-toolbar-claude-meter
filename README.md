# Claude-o-Meter

A lightweight macOS menu bar app that shows your Claude Code plan usage at a glance.

Displays a color-coded ring gauge in the menu bar showing your current 5-hour usage window, with your 7-day usage as a muted arc behind it. Click it for a full breakdown of all usage windows with progress bars and reset countdowns, plus your remaining usage credits.

**macOS only** — requires macOS 13 (Ventura) or later.

## Quick start

Requires an active Claude Code login (`claude login`).

### Option A: Download the DMG (easiest)

1. Download `Claude-o-Meter.dmg` from the [latest release](https://github.com/harbrdata/mac-toolbar-claude-meter/releases/latest)
2. Open the DMG
3. Double-click **Install**

The installer copies the app to `/Applications`, strips the macOS quarantine flag, and launches it.

To upgrade, repeat the same steps — the installer replaces the existing app.

To uninstall, just drag **Claude-o-Meter** from `/Applications` to the Trash. The app automatically detects the removal, cleans up its Launch Agent, and quits.

### Option B: Build from source

Requires [Rust](https://www.rust-lang.org/tools/install) (1.85+).

```bash
git clone git@github.com:harbrdata/mac-toolbar-claude-meter.git
cd mac-toolbar-claude-meter
cargo build --release
open target/release/claude-o-meter
```

### Running locally (development)

```bash
cargo run
```

This builds and launches the app in debug mode. The gauge icon appears in your menu bar immediately. To stop it, click the icon and select **Quit**, or press Ctrl+C in the terminal.

For a faster binary closer to release performance:

```bash
cargo run --release
```

Or build a distributable DMG:

```bash
./build_dmg.sh
```

This creates `dist/Claude-o-Meter.dmg` — a universal binary (Intel + Apple Silicon) disk image.

## Features

- Ring gauge icon with percentage in the menu bar (green/yellow/orange/red)
- 7d usage shown in the same ring as a muted arc behind the 5h fill, so a high weekly total is visible even when the current window is nearly empty
- Optional **Show Both Windows** mode — two gauges side by side, 5h and 7d
- Optional **Show Credits Dial** mode — an extra gauge for usage-credit spend against your monthly cap
- Optional **Show Fable Dial** mode — an extra gauge for your weekly Fable limit
- **Multiple accounts** — add extra Claude config folders (any `CLAUDE_CONFIG_DIR` you log in with) from the Accounts submenu; each account gets its own group of dials in the menu bar and its own section in the dropdown
- Dropdown with all usage windows: 5h, 7d, Opus, Sonnet, Fable, Cowork, OAuth, plus usage credits (percentage spent and balance remaining) under the 7d window
- Progress bars and reset time countdowns
- Configurable refresh interval (1m / 2m / 5m / 10m)
- Separate usage alert notifications for the 5h window, the 7d window, the Fable weekly limit and usage credits, each with its own threshold (75% / 80% / 85% / 90% / 95% / Off; defaults 95%, 80%, 80% and 80%)
- Toggle polling on/off from the menu
- Start at Login toggle (installs/removes a Launch Agent)
- Clean uninstall — drag to Trash and the app removes its Launch Agent automatically
- Automatic rate-limit handling with exponential backoff
- Recent Logs submenu for debugging without leaving the menu bar
- Reads credentials from your existing `claude login` session
- No dock icon — runs purely in the menu bar
- Native Rust universal binary (Intel + Apple Silicon) — instant startup, no runtime dependencies

## How authentication works

Claude-o-Meter reads the OAuth credentials that the Claude Code CLI stores in your macOS Keychain. When you run `claude login`, Claude Code saves an access token and refresh token to a Keychain entry named `Claude Code-credentials`. This app reads that entry using the `security` command-line tool.

If you run Claude Code with a custom `CLAUDE_CONFIG_DIR` (for example a second account in `~/.claude-work`), Claude Code stores that login under `Claude Code-credentials-<hash>`, where `<hash>` is the first 8 hex characters of the SHA-256 of the folder path. Add the folder via **Accounts → Add Claude Config Folder…** and Claude-o-Meter reads the matching entry. The account is labelled with the email address from that folder's `.claude.json`. If the default `~/.claude` account has no login and you've added other accounts, it is hidden.

The app uses the access token to call the Anthropic usage API (`https://api.anthropic.com/api/oauth/usage`). If the token has expired, it automatically refreshes it using the stored refresh token.

**No credentials are stored, transmitted, or logged by this app** — it only reads what Claude Code already put in your Keychain. If you revoke your Claude Code session or log out, the app will show an error icon until you run `claude login` again.

## Troubleshooting

- **Menu bar icon not visible (macOS 26+):** Go to **System Settings > Control Center > Menu Bar Only** and ensure Claude-o-Meter is set to "Show in Menu Bar".
- **Menu bar icon not visible (macOS 15 and earlier):** Your menu bar may be full. Hold Cmd and drag other icons to make space.
- **Greyed-out "||" icon:** Rate-limited (auto-resumes) or polling is turned off. Open the dropdown to check.
- **"!" error icon:** Run `claude login` to refresh your credentials.

## Contributing

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/) — `type(scope): description`, e.g. `fix(auth): refresh expired token`. Use `feat`, `fix`, `chore`, `refactor`, `test`, or `docs`.

The version in `VERSION` follows [semantic versioning](https://semver.org/): `feat` commits bump the minor version, `fix` commits the patch version, and a breaking change bumps the major version.

## License

Copyright (c) Harbr Group Limited 2026. All rights reserved.
