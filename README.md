# agyer

> **English** | [简体中文](./README_ZH.md)

A native, high-performance macOS terminal client built in pure **Rust + GPUI (Metal)** for the **Google Antigravity CLI (`agy`)**, with first-class **OpenSSH** remote workflow support.

> **Status**: Early development / actively iterating. Feedback and contributions are welcome.

---

## Highlights

- **Pure Rust + Metal GPU Rendering**: Built on Zed's `gpui` + `alacritty_terminal` + `portable-pty` — fast startup, low memory footprint, 24-bit Truecolor, ligatures, and native macOS CJK IME support.
- **Focused 3-Column Workspace**:
  - **Column 1 — Host & Sessions**: Switch between Local and SSH hosts (`~/.ssh/config`), browse `agy` sessions, search/pin/compact/clean sessions.
  - **Column 2 — Dual File Tree**: Browse both the session artifacts directory (`~/.gemini/antigravity-cli/brain/<id>`) and the bound project workspace side-by-side.
  - **Column 3 — Terminal & Read-Only Viewers**: Unclosable primary login shell (`Tab 1`), closable manual terminal tabs (`Cmd+T`), and read-only code / Markdown / HTML / image viewers.
- **Click-to-Browse, Double-Click-to-Attach**: Single-click any historical session to inspect its artifacts and project tree without interrupting your running `agy` terminal. Double-click (with anti-kill guard) to switch Tab 1, or `Cmd+Click` to open in a new window.
- **Seamless OpenSSH ControlMaster Remote Support**: Authenticate once in the live terminal (supports `ProxyJump`, SSH Agent, passwords, and 2FA/YubiKey), then transparently browse remote sessions, remote file trees, remote images, and open remote `file://` hyperlinks without re-entering credentials.
- **Terminal Hyperlinks (`Cmd+Click`)**: Supports both OSC 8 links and regex path/line detection (`file:///...#L10-L20`, `src/main.rs:42:10`, `https://...`). Opens local or remote files directly in Column 3 and jumps to the target lines.
- **Side-by-Side Markdown & HTML Preview**: Opens `.md`, `.html`, and `.htm` files in a clean left-source / right-preview split (or source-only mode), with local & remote image loading, tables, code block highlighting, and GitHub Alerts.

---

## Security & Compliance

`agyer` strictly interacts with `agy` through public, documented interfaces:
- Session lifecycle operations use only public `agy` CLI commands (`agy`, `agy -r`, `agy conversations list/compact/clean`).
- Internal files (such as `brain/<id>` and unencrypted `conversation_summaries.db` for automatic project-directory association) are accessed **strictly read-only** using standard public formats. `agyer` never writes to, modifies, or reverse-engineers `agy` internal files or credentials.

---

## Build & Install (macOS 13+)

### Prerequisites

- macOS 13+ (Apple Silicon or Intel)
- Xcode Command Line Tools:
  ```bash
  xcode-select --install
  ```
- Rust stable toolchain (`rustup`):
  ```bash
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  ```
- `agy` CLI installed (local or on your remote SSH host)

### Build `.app` Bundle

```bash
git clone https://github.com/lephones/agyer.git
cd agyer

# Build for your current Mac architecture (outputs dist/<arch>/agyer.app)
./scripts/bundle_macos.sh

# Install to /Applications
cp -R dist/$(uname -m)/agyer.app /Applications/
```

To build for a specific architecture or build both Apple Silicon (`arm64`) and Intel (`x86_64`) bundles separately:

```bash
# Optional: install target if cross-compiling
rustup target add aarch64-apple-darwin
rustup target add x86_64-apple-darwin

./scripts/bundle_macos.sh arm64   # -> dist/arm64/agyer.app
./scripts/bundle_macos.sh x86_64  # -> dist/x86_64/agyer.app
./scripts/bundle_macos.sh all     # -> builds both separately
```

Or run directly in development mode without bundling:

```bash
cargo run --release -p agyer-app
```

---

## Shortcuts & Configuration

| Shortcut | Action |
| :--- | :--- |
| `Cmd+1` | Focus Tab 1 (primary `agy` terminal) |
| `Cmd+2` ~ `Cmd+9` | Switch to Tab 2 ~ 9 |
| `Cmd+T` / `Cmd+W` | New manual terminal tab / Close current tab (Tab 1 is protected) |
| `Cmd+N` | Open a new independent window |
| `Cmd+B` / `Cmd+Shift+E` | Toggle Column 1 (Sessions) / Column 2 (Files) |
| `Cmd+F` | Search in terminal or active file viewer |
| `Cmd+Shift+F` | Focus session search |
| `Cmd+Click` | Open terminal hyperlink (file+line or URL) / Open session in new window |

Configuration is automatically generated on first launch at `~/.config/agyer/config.toml`.

---

## License

[MIT](./LICENSE)
