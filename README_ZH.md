# agyer

> [English](./README.md) | **简体中文**

专为 **Google Antigravity CLI（`agy`）** 打造的 macOS 原生高性能 AI Agent 终端客户端，基于纯 **Rust + GPUI（Metal）** 构建，原生支持 **OpenSSH** 远端无缝工作流。

> **当前状态**：早期快速迭代中（Early Development），欢迎试用与反馈。

---

## 核心特性

- **纯 Rust + Metal GPU 原生性能**：基于 `gpui` + `alacritty_terminal` + `portable-pty`，启动快、内存占用低，完整支持 24-bit 真彩色、编程连字与原生 macOS 中文 IME 输入法。
- **三栏式专注布局**：
  - **第 1 栏（Host 与会话）**：支持 Local 与 `~/.ssh/config` 远端主机切换，管理 `agy` 会话列表、搜索、置顶、压缩与清理。
  - **第 2 栏（双树文件浏览器）**：上下分区同时浏览当前会话产物目录（`~/.gemini/antigravity-cli/brain/<id>`）与绑定的工程目录。
  - **第 3 栏（终端与只读预览）**：永久不可关闭的主登录 Shell 终端（Tab 1）、可关闭的手动终端 Tab（`Cmd+T`）、只读代码 / Markdown / HTML / 图片查看器。
- **单击浏览、双击切入（防误杀）**：单击历史会话只切换第 2 栏目录浏览，绝不打断正在运行的主终端；双击（带运行中防误杀保护）切入 Tab 1，`Cmd+单击` 在新窗口打开并行运行。
- **OpenSSH ControlMaster 远端无缝闭环**：在主终端完成一次交互认证（兼容 `ProxyJump`、SSH Agent、密码、2FA/YubiKey）后，自动复用连接浏览远端会话、远端双树目录、远端图片，并可直接 `Cmd+点击` 远端 `file://` 超链接打开远端代码并跳行。
- **Markdown & HTML 左右分栏预览**：打开 `.md` / `.html` / `.htm` 默认进入左源码 + 右预览分栏模式（可一键切换纯源码），支持本地与 SSH 远端图片、表格、代码块高亮与 GitHub Alerts。

---

## 安全与合规原则

`agyer` 严格遵循公开契约与只读原则：
- 所有会话生命周期操控均仅通过公开 `agy` CLI 命令完成（`agy`、`agy -r`、`agy conversations list/compact/clean`）；
- 所有 `agy` 内部文件（包括 `brain/<id>` 与未加密的 `conversation_summaries.db` 用于自动关联工程目录）均以**标准公开格式严格只读访问**，绝不逆向私有格式、绝不绕过 `agy` 写入或篡改任何内部文件与凭证。

---

## 构建与安装（macOS 13+）

### 前置依赖

- macOS 13+（支持 Apple Silicon 与 Intel）
- Xcode Command Line Tools：
  ```bash
  xcode-select --install
  ```
- Rust 稳定版工具链（`rustup`）：
  ```bash
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  ```
- 本机或远端 SSH 主机已安装 `agy` CLI

### 本地打包为 `.app`

```bash
git clone https://github.com/lephones/agyer.git
cd agyer

# 按当前本机架构打包（产物位于 dist/<arch>/agyer.app）
./scripts/bundle_macos.sh

# 安装到 /Applications
cp -R dist/$(uname -m)/agyer.app /Applications/
```

如需指定架构或同时分开构建 Apple Silicon（`arm64`）与 Intel（`x86_64`）独立包：

```bash
# 交叉构建另一架构时先添加对应 Rust target
rustup target add aarch64-apple-darwin
rustup target add x86_64-apple-darwin

./scripts/bundle_macos.sh arm64   # -> dist/arm64/agyer.app
./scripts/bundle_macos.sh x86_64  # -> dist/x86_64/agyer.app
./scripts/bundle_macos.sh all     # -> 分开构建两个架构
```

也可以不打包直接编译运行：

```bash
cargo run --release -p agyer-app
```

---

## 常用快捷键与配置

| 快捷键 | 功能 |
| :--- | :--- |
| `Cmd+1` | 秒切回 Tab 1（主 `agy` 终端） |
| `Cmd+2` ~ `Cmd+9` | 切换至第 2 ~ 9 个 Tab |
| `Cmd+T` / `Cmd+W` | 新建手动终端 Tab / 关闭当前 Tab（Tab 1 永久防误关） |
| `Cmd+N` | 打开新的独立窗口 |
| `Cmd+B` / `Cmd+Shift+E` | 折叠或展开第 1 栏（会话）/ 第 2 栏（文件树） |
| `Cmd+F` | 终端内搜索或文件内搜索 |
| `Cmd+Shift+F` | 聚焦会话搜索框 |
| `Cmd+点击` | 打开终端超链接（代码跳行 / URL）或在新窗口打开会话 |

首次启动会自动生成默认配置文件：`~/.config/agyer/config.toml`。

---

## 开源协议

[MIT](./LICENSE)
