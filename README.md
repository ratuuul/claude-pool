# Claude Pool

> A local desktop pool for Claude.ai web sessions. Keep several Claude accounts signed in at once, rotate between them automatically when one hits its limit, and preserve one continuous conversation across the pool.

**Claude Pool** is a Tauri 2 (Rust + WebKitGTK) Linux desktop app. It stores your Claude session cookies locally (encrypted at rest via the OS keyring where available), validates them against `claude.ai`, and rotates across your pool so you never lose a conversation to a rate limit.

---

## 📦 Releases (V0.1)

Download the final V0.1 release from the [Releases page](https://github.com/ratuuul/claude-pool/releases):

| Asset | Description |
|-------|-------------|
| `claude-pool_0.1.0_amd64.deb` | Debian/Ubuntu package (installs to `/usr/bin`, `/usr/share/applications`, `/usr/share/icons`) |
| `claude-pool_0.1.0_amd64.AppImage` | Portable, no-install bundle (run anywhere) |

### Install the .deb

```bash
sudo dpkg -i claude-pool_0.1.0_amd64.deb
sudo apt-get install -f   # pull in any missing dependencies
claude-pool
```

### Install the AppImage

```bash
chmod +x claude-pool_0.1.0_amd64.AppImage
./claude-pool_0.1.0_amd64.AppImage
```

The AppImage is self-contained. On first launch it integrates its desktop file and icons into `~/.local/share/` so it appears in your app menu with the proper taskbar icon.

---

## 🔑 First run — no accounts are preloaded

Claude Pool ships with an **empty vault**. No session cookies, emails, or credentials are hardcored or bundled. You add your own accounts:

1. Launch the app.
2. Click **+ Add account** in the Accounts panel.
3. Choose how to sign in:
   - **Browser import** — the app opens a fresh Chrome/Chromium/Brave window; you sign in at claude.ai by hand, and the app captures the full session cookie (including Cloudflare state) automatically.
   - **Paste session** — copy the `sessionKey` cookie from your browser's DevTools and paste it in.
4. The app validates the session against `claude.ai`, stores it locally, and adds it to your pool.

Your data lives in:
- `~/.local/share/claude-pool/` — SQLite database + encrypted session vault
- `~/.config/claude-pool/` — settings
- `~/.local/state/claude-pool/` — logs

Nothing is ever sent anywhere except to `claude.ai` for the accounts you explicitly add.

---

## 🏗️ Building from source

### Prerequisites

```bash
# Debian / Ubuntu
sudo apt-get install -y \
  build-essential curl libssl-dev \
  libgtk-3-dev libwebkit2gtk-4.1-dev \
  libayatana-appindicator3-dev librsvg2-dev

# Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source $HOME/.cargo/env

# Tauri CLI
cargo install cargo-tauri
```

### Build & package

```bash
git clone https://github.com/ratuuul/claude-pool.git
cd claude-pool/src-tauri
cargo tauri build --bundles deb,appimage
```

Artifacts appear in `src-tauri/target/release/bundle/{deb,appimage}/`.

### Dev mode

```bash
cd src-tauri && cargo-tauri dev
```

(The frontend is plain static HTML served from `frontend/`; no Node toolchain required.)

---

## 🔒 Security & privacy

- **No hardcoded credentials.** The source contains no session keys, cookies, emails, or API keys.
- **Local-first.** Sessions are stored on your machine only. The app contacts `claude.ai` solely to validate and use the accounts you add.
- **Vault encryption.** `secrets.json` is written with `0600` permissions; the OS keyring is used when available for Chromium cookie decryption during browser import.
- **Redacted logs.** Session cookies and authorization headers are redacted before hitting the log file (`~/.local/state/claude-pool/logs/claude-pool.log`).
- **Permissions.** Tauri 2 permission allowlist is tight; devtools are disabled in release builds.

---

## 🎨 Branding

The app uses a custom flat logo: two overlapping circles (a "pool" of sessions) inside a solid slate container, with a cyan accent. The same mark serves as:

- the taskbar / dock window icon (`_NET_WM_ICON` set at runtime)
- the `.desktop` / AppImage menu icon
- the in-app titlebar and empty-state logo

Logo source: `src-tauri/icons/icon.svg` (1024×1024 master), rendered to PNG at 16–1024 px.

---

## 🗂️ Project layout

```
claude-pool/
├── README.md                      # this file
├── Makefile                       # dev / packaging shortcuts
├── .gitignore                     # excludes build artifacts, sessions, .md docs
├── frontend/                      # bundled web UI (static HTML/CSS/JS)
│   ├── index.html                 # single-page app entry
│   ├── assets/logo.png            # in-app brand logo
│   └── fonts/                     # Geist variable fonts
├── web/                           # marketing site (separate, not bundled)
│   ├── index.html
│   ├── 404.html
│   ├── privacy.html
│   ├── new/
│   └── assets/
├── docs/                          # design notes (kept out of repo)
├── src-tauri/                     # Tauri 2 Rust backend
│   ├── Cargo.toml                 # dependencies + release profile
│   ├── tauri.conf.json            # app config, deb/appimage bundle targets
│   ├── icons/                     # brand logo (SVG + PNGs)
│   ├── linux/claude-pool.desktop.hbs
│   └── src/
│       ├── main.rs                # app entry, window icon, command handlers
│       ├── transport.rs           # claude.ai HTTP/SSE transport
│       ├── vault.rs               # encrypted on-disk session store
│       ├── session_guard.rs       # background session health checker
│       ├── browser_cookies.rs     # Chromium cookie jar recovery
│       ├── browser_login.rs       # real-browser sign-in flow
│       ├── chat.rs                # conversation streaming + leases
│       ├── db.rs                  # SQLite schema
│       ├── settings.rs            # user settings
│       ├── models.rs              # model catalog
│       ├── pool.rs                # account pool rotation
│       ├── logging.rs             # redacted file logging
│       └── handoff.rs
```

---

## 🚦 Roadmap

- [x] V0.1 — initial public release (.deb + AppImage)
- [ ] Windows & macOS bundles
- [ ] Auto-updater
- [ ] Import/export of session backups
- [ ] Per-account proxy / transport mode

---

## 📄 License

MIT. See `LICENSE` (to be added).

---

### Disclaimer

Claude Pool is an independent, unofficial client. It is not affiliated with Anthropic or Claude.ai. Use of session cookies is subject to Claude's Terms of Service; the app stores them locally and never shares them with third parties.
