# `agyer` — `agy` CLI 专用 AI Agent 原生终端客户端设计规范

> 本文档为 `agyer`（V1）的唯一权威项目设计需求说明书，面向 Antigravity 编程智能体与开发者，可直接指导架构设计、模块拆分、编码实现、单元测试与打包验收。

---

## 1. 角色、项目定位与合规红线

### 1.1 你是谁
资深 Rust / macOS 系统与终端程序设计师，注重极致性能、低内存占用、原生交互质感与清晰的工程分层架构。

### 1.2 你要做什么
开发一款专为 Google Antigravity CLI（`agy`）打造的 macOS 原生高性能 AI Agent 终端客户端 **`agyer`**。
它以**三栏式专注布局**整合了“多会话浏览与切换 + 双树文件浏览（会话产物目录与工程目录）+ 类 iTerm2 正规终端 + 只读代码/Markdown 预览”，并原生支持通过 **OpenSSH** 无缝操控远端服务器上的 `agy` 与点击浏览远端文件超链接。

### 1.3 硬性约束
- **目标平台**：V1 仅需支持 **macOS**（同时支持 Apple Silicon `aarch64-apple-darwin` 与 Intel `x86_64-apple-darwin`，兼容 macOS 13+；**必须按架构分开构建独立 `.app`，不合并为 Universal 通用二进制**）。
- **开发语言**：纯 **Rust**，**效率第一**（Metal GPU 渲染、低内存占用、主线程零同步 I/O 阻塞）。
- **终端标准**：第 3 栏第 1 个 Tab 必须是正规的、类 iTerm2 级别的完整终端（真彩色、中文 IME、滚动历史、搜索、鼠标上报、OSC 8 超链接等），底层为真实登录 Shell。

### 1.4 绝对合规与安全红线（不可违背）
- 严禁调用任何非公开内部接口、逆向解析私有协议、读取或篡改 `agy` 认证令牌/密钥、写入或篡改内部数据库、或添加任何破解/绕过机制。
- **内部文件访问铁律**：所有 `agy` 内部文件（包括但不限于未加密会话数据库、会话产物目录等）**必须仅以公开、标准的格式进行访问**，**不可逆向获取或解析私有/未公开格式**；**严禁绕过 `agy` 向任何内部文件写入、修改、追加或删除任何数据**。
- **未加密会话数据库只读例外**：允许以**严格只读（Read-Only）**方式通过标准 SQLite 公开格式访问未加密的会话数据库文件（如 `conversation_summaries.db`），仅用于读取会话关联的 `project` 工程目录等只读元数据；**严禁对数据库执行任何写入、修改、锁表或删除操作**。
- 所有与 `agy` 的会话操控交互**必须严格且仅通过公开的 `agy` CLI 命令与参数**完成：

| 用途 | 允许调用的公开 `agy` CLI 契约 |
| :--- | :--- |
| 启动新会话 | `agy [--model <m>] [--mode <mode>] [--add-dir <dir> ...] [--sandbox] [--effort <e>] [--project <p>]` |
| 恢复指定会话 | `agy -r <conversation_id>`（或 `agy --conversation <conversation_id>`，可附带 `--add-dir`） |
| 续接当前目录最近会话 | 用户退出 `agy` 后在终端内手动运行 `agy -c`（`--continue`） |
| 拉取会话列表 | `agy conversations list --limit 0 --sort age` |
| 压缩指定会话 | `agy conversations compact <conversation_id>`（由用户右键菜单触发） |
| 清理指定会话 | `agy conversations clean <conversation_id>`（由用户右键菜单二次确认后触发） |

- **会话目录约定**：当前会话的产物目录路径为 `~/.gemini/antigravity-cli/brain/<conversation_id>`（Local 与 SSH 远端均相对于各自 `$HOME`），客户端仅对该目录执行**只读浏览与监听**，严禁写入或修改内部元数据文件。

---

## 2. 技术栈选型与系统架构

### 2.1 开发环境前置条件
- macOS Xcode Command Line Tools（`xcode-select --install`）
- Rust 工具链（通过 `rustup` 安装最新稳定版 `rustc` / `cargo`，Edition 2021 或 2024）
- 系统自带 OpenSSH 客户端（`/usr/bin/ssh`）

### 2.2 核心 Crate 与技术选型

| 层次 | 选型 | 职责与选型理由 |
| :--- | :--- | :--- |
| **GUI 框架** | **GPUI**（Zed 官方框架）+ **`gpui-component`** | 纯 Rust 原生 Metal GPU 渲染、CoreText 字体排版、原生 macOS 中文 IME 支持，具备分栏/Tab/滚动列表组件基础 |
| **终端模拟与 PTY** | **`alacritty_terminal`** + **`portable-pty`** | 业界成熟的高性能 VT100/xterm 终端状态机（24-bit Truecolor、OSC 8、鼠标上报、回滚历史）与跨平台 PTY 管理 |
| **异步运行时** | **`tokio`**（多线程运行时） | 承接全部 PTY 读写、SSH 通道、子进程命令、文件读取与轮询任务，保证 GPUI 主线程零阻塞 |
| **本地文件监听** | **`notify`** | 基于 macOS 原生 FSEvents 监听本地工程目录、会话目录及已打开文件 Tab 的变更 |
| **代码语法高亮** | **`syntect`**（或 `tree-sitter`） | 覆盖主流编程语言、脚本、配置与日志的语法高亮 |
| **Markdown 解析** | **`pulldown-cmark`** | 高速解析 CommonMark + GFM（表格、任务列表、删除线、GitHub Alerts、链接、图片），交由 GPUI 原生排版渲染 |
| **SSH 传输底层** | 系统 **OpenSSH（ControlMaster 连接复用）** | 零实现成本完整兼容 `~/.ssh/config`、`ProxyJump`、跳板机、macOS Keychain、1Password 等 SSH Agent、FIDO2/2FA 认证 |
| **配置与工具** | `serde`、`toml`、`serde_json`、`regex`、`url`、`thiserror`、`tracing` | 强类型配置与状态持久化、超链接正则提取、结构化错误与日志 |

### 2.3 架构铁律：核心层与 UI 层强解耦
GPUI 及 `gpui-component` 迭代速度快、API 跨版本变动较多。为防止 UI 框架编译适配反复冲击业务逻辑，项目**必须采用 Cargo Workspace 双层强解耦架构**：

- **`crates/agyer-core`**（**严禁引入任何 GPUI 依赖**）：
  - 封装 `HostBackend` 抽象、`LocalBackend`、`SshBackend`（OpenSSH ControlMaster）、`~/.ssh/config` 解析器、`agy conversations list` 表格解析器、目录树与 `stat` 大文件/二进制拦截、超链接与行号解析引擎、Pending Session ID 发现逻辑、`config.toml` / `state.json` 持久化。
  - 所有核心模块必须具备独立 `cargo test` 单元测试覆盖。
- **`crates/agyer-app`**（主二进制 GUI crate）：
  - 专注 GPUI 窗口管理、三栏布局、`TerminalView`（`alacritty_terminal` GPU 网格渲染与 IME 输入）、`FileViewerView`、`MarkdownView`、弹窗交互与主题系统。
  - 通过异步 Channel / GPUI Async Context 消费 `agyer-core` 的状态更新与事件流。

### 2.4 系统架构图

```mermaid
flowchart TD
    subgraph UI["agyer-app (GPUI + gpui-component + Metal)"]
        Win["Window (Single-Window Single-Host)"]
        Col1["Column 1: Host Switcher & Session List"]
        Col2["Column 2: Dual Directory Tree (Brain + Project)"]
        Col3["Column 3: Tab Bar & Content Area"]
        Tab1["Tab 1: Primary agy Terminal (Unclosable)"]
        TabM["Tab N: Manual Terminal (Closable)"]
        TabF["Tab N: Read-only Code / Markdown / Image Viewer"]
        Win --> Col1
        Win --> Col2
        Win --> Col3
        Col3 --> Tab1
        Col3 --> TabM
        Col3 --> TabF
    end

    subgraph Core["agyer-core (Pure Rust, Zero UI Dependency)"]
        State["AppState & Session-Project Mapping (state.json)"]
        Cfg["Config Loader (config.toml)"]
        Link["Hyperlink & Line-Number Parser (OSC 8 + Regex)"]
        AgyCli["Public agy CLI Parser & Pending ID Detector"]
        Trait["HostBackend Trait (Async Tokio)"]
        Local["LocalBackend (PTY + FSEvents + Local FS)"]
        Ssh["SshBackend (OpenSSH ControlMaster + ~/.ssh/config)"]
        Trait --> Local
        Trait --> Ssh
    end

    Col1 --> AgyCli
    Col1 --> State
    Col2 --> Trait
    Tab1 --> Link
    TabM --> Link
    Tab1 --> Trait
    TabM --> Trait
    TabF --> Trait
    Link --> TabF
    AgyCli --> Trait
```

### 2.5 推荐 Cargo Workspace 目录结构

```text
agyer/
├── Cargo.toml                     # Workspace 定义（先在 M0 锁定精确依赖版本）
├── GEMINI.md                      # 本文档
├── scripts/
│   └── bundle_macos.sh            # Apple Silicon macOS .app 打包脚本
├── assets/
│   └── Info.plist / AppIcon.icns  # macOS 应用元数据与图标
└── crates/
    ├── agyer-core/
    │   ├── Cargo.toml
    │   └── src/
    │       ├── lib.rs
    │       ├── config.rs          # ~/.config/agyer/config.toml 结构与加载
    │       ├── state.rs           # ~/.local/share/agyer/state.json 持久化
    │       ├── agy_cli.rs         # agy conversations list 解析与命令构造
    │       ├── ssh_config.rs      # ~/.ssh/config 解析器
    │       ├── hyperlink.rs       # OSC 8 / 文件路径 / 行号 / URL 解析引擎
    │       ├── fs_guard.rs        # 二进制检测、大文件阈值、超大目录截断规则
    │       └── backend/
    │           ├── mod.rs         # HostBackend async trait 与数据结构
    │           ├── local.rs       # LocalBackend（含 FSEvents 监听封装）
    │           └── ssh.rs         # SshBackend（OpenSSH ControlMaster 生命周期）
    └── agyer-app/
        ├── Cargo.toml
        └── src/
            ├── main.rs            # 应用入口、本地 PATH 继承、窗口启动
            ├── theme.rs           # macOS 深/浅色主题配色与字体配置
            ├── workspace.rs       # 单窗口根状态、Host 切换护栏、三栏布局
            ├── sidebar_sessions.rs# 第 1 栏：Host 切换器、搜索、会话列表、新建弹窗
            ├── sidebar_files.rs   # 第 2 栏：上下双树目录列表、过滤与空态引导
            ├── tab_container.rs   # 第 3 栏：Tab 栏管理、去重与右键菜单
            ├── terminal_view.rs   # 通用类 iTerm2 终端视图（alacritty_terminal + GPUI）
            ├── code_viewer.rs     # 只读代码/文本视图（高亮、行号、搜索、热重载）
            ├── markdown_viewer.rs # Markdown 三态视图（预览 / 源码 / 左右分栏）
            └── image_viewer.rs    # 图片查看与缩放视图
```

---

## 3. 窗口布局、视觉风格与单窗口单设备模型

### 3.1 视觉风格与窗口标识
- **风格**：macOS 原生现代极简风（参考 Zed / Warp 质感），支持**跟随系统深/浅色模式（默认深色）**，可在 `config.toml` 中覆盖指定 `dark` / `light` / `system`。
- **窗口标题栏**：多窗口并存时必须清晰标识身份，统一格式为：
  ```text
  agyer — [Local] · <主终端会话名或 Terminal>
  agyer — [ssh:<host_alias>] · <主终端会话名或 Terminal>
  ```
- **状态恢复**：退出重开时自动恢复上次窗口几何尺寸、前两栏宽度与最近使用的配置偏好。

### 3.2 三栏布局规格

```text
┌────────────────────────────────────────────────────────────────────────────┐
│ agyer — [Local / ssh:prod] · 重构鉴权模块                                    │
├──────────────────┬────────────────────┬────────────────────────────────────┤
│ [● Local ▾]  [+] │ 会话: 重构鉴权模块   │ [>_ agy·重构鉴权] [>_ zsh ×] [plan.md ×] [+] │
│ [🔍 搜索会话... ] │ [切入终端] [↻] [.*] │────────────────────────────────────┤
│ ──────────────── │ [🔍 过滤文件名... ] │                                    │
│ ● 重构鉴权模块    │ ▼ 会话目录 (brain)  │                                    │
│   ~/proj/auth    │   ├ plan.md        │   Tab 1: 正规类 iTerm2 Terminal     │
│   ────────────── │   └ walkthrough.md │   （不可关闭；退出 agy 后为普通 Shell）│
│   修复 SSH 断线  │ ────────────────── │                                    │
│   ~/proj/agyer   │ ▼ 工程目录 (auth)   │   后续 Tab：                         │
│   ────────────── │   ├ Cargo.toml     │   - 可关闭的手工 Terminal Tab       │
│   性能优化笔记   │   └ src/           │   - 只读代码 / Markdown 预览 Tab    │
│   (未绑定目录)    │     └ main.rs      │                                    │
└──────────────────┴────────────────────┴────────────────────────────────────┘
     第 1 栏 (~220px)    第 2 栏 (~260px)           第 3 栏 (自适应主区)
```

- **第 1 栏（细，默认宽度 `220px`，范围 `160px ~ 360px`）**：支持拖拽调宽，快捷键 `Cmd+B` 一键折叠/展开。
- **第 2 栏（细，默认宽度 `260px`，范围 `180px ~ 480px`）**：支持拖拽调宽，快捷键 `Cmd+Shift+E` 一键折叠/展开。
- **第 3 栏（自适应剩余全部空间）**：Tab 栏 + 内容工作区。

### 3.3 单窗口单设备模型与 Host 切换护栏
- **单窗口绑定单设备**：每个窗口在任一时刻只连接一个 `Host`（`Local` 或某个 `SSH Host`）。如需同时在多台机器工作，用户可打开多个独立窗口（`Cmd+N` 或在切换弹窗中一键新开窗口）。
- **Host 切换器**：位于第 1 栏顶部，展示当前 Host 名称与连接状态指示点（绿：已连接 / 黄：连接中 / 红：已断开），下拉菜单包含：
  1. `Local（本机）`
  2. 从 `~/.ssh/config` 自动解析的 SSH Host 列表
  3. 历史快速连接记录 + `+ 连接新 SSH 主机...`（支持输入 `user@host[:port]`）
- **切换 Host 保护护栏**：
  - 若当前窗口存在**正在运行的主终端（Tab 1 跑着 `agy` 或前台命令）或任意手动 Terminal Tab**：切换 Host 时必须弹出确认框：
    - **`[在新窗口打开 <目标Host>（推荐）]`**：保留当前窗口一切不动，打开新窗口连接目标 Host；
    - **`[关闭当前所有终端并切换]`**：终止当前窗口全部 PTY，切换本窗口到目标 Host，并**清空旧 Host 的全部文件 Tab**（避免本地/远端文件混淆）；
    - **`[取消]`**。
  - 若当前窗口无活跃任务（例如刚打开的空闲窗口），直接清空旧文件 Tab 并原地切换。

---

## 4. 设备传输层（`HostBackend` 与 OpenSSH ControlMaster）

### 4.1 统一 `HostBackend` 异步抽象
`agyer-core` 定义统一的 `HostBackend` Trait，屏蔽 Local 与 SSH 差异，所有方法均为异步非阻塞：

```rust
#[async_trait]
pub trait HostBackend: Send + Sync {
    fn host_id(&self) -> &HostId; // Local | Ssh(String)
    async fn status(&self) -> ConnectionStatus;
    async fn home_dir(&self) -> Result<String>;
    async fn list_conversations(&self) -> Result<Vec<ConversationSummary>>;
    async fn compact_conversation(&self, id: &str) -> Result<()>;
    async fn clean_conversation(&self, id: &str) -> Result<()>;
    async fn list_dir(&self, path: &str, max_entries: usize) -> Result<DirListing>;
    async fn stat_file(&self, path: &str) -> Result<FileMeta>;
    async fn read_file_bytes(&self, path: &str, max_bytes: Option<u64>) -> Result<FileContent>;
    async fn spawn_shell_pty(&self, initial_cwd: Option<&str>, cols: u16, rows: u16) -> Result<PtyHandle>;
}
```

### 4.2 `LocalBackend` 与 macOS `.app` PATH 处理
- **终端 PTY**：始终启动用户的真实交互式登录 Shell（读取 `$SHELL`，默认 `/bin/zsh`，加 `-l` 参数），因此终端内部天然继承用户完整的 `.zprofile`/`.zshrc` `PATH`，行为与 iTerm2 完全一致。
- **GUI 后台命令（如 `agy conversations list`）**：
  - 优先读取 `config.toml` 中的 `local.agy_path`；
  - 若未配置，考虑到 macOS 从 Finder/Dock 双击 `.app` 启动时不会注入 `~/.local/bin` 等用户路径，应用启动阶段通过一次本机登录 Shell 获取用户已配置的 `PATH` 供后台子进程继承；
  - 若仍找不到 `agy`，在第 1 栏清晰提示错误并引导用户在 `config.toml` 中配置 `local.agy_path`。

### 4.3 `SshBackend`（OpenSSH ControlMaster 复用引擎）
- **`~/.ssh/config` 解析**：解析 `Host` 块（忽略 `*`、`?` 等泛通配符别名），保留用户原生配置，不重复造轮子（直接将 `Host` 别名交给系统 `/usr/bin/ssh` 解析 `HostName`、`User`、`Port`、`IdentityFile`、`ProxyJump`、`IdentityAgent` 等）。
- **ControlMaster Socket 管理**：
  - Socket 目录：`~/.cache/agyer/ssh/`（目录权限严格设为 `0700`）；
  - Socket 路径参数：`-o ControlPath=~/.cache/agyer/ssh/cm-%C`（使用 OpenSSH 内置 `%C` 哈希防止 Unix Domain Socket 104 字节路径超长问题）；
  - 复用参数：`-o ControlMaster=auto -o ControlPersist=10m -o ServerAliveInterval=30 -o ServerAliveCountMax=3`。
- **终端前置握手（解决密码 / 指纹 / 2FA 黑盒卡死）**：
  - 切换到 SSH 主机时，先执行轻量探测 `ssh -O check -S <control_path> <host>`；
  - 若已有可用复用连接，直接变绿并拉取远端会话列表与目录；
  - 若尚未建立连接：**直接在 Tab 1 可见终端中发起首条交互式 SSH 登录**（`ssh -t -o ControlMaster=auto -o ControlPath=... -o ControlPersist=10m <host>`），让用户在真实终端内直接完成 `yes/no` 指纹确认、输入密码、2FA 或触碰 YubiKey；
  - 后台低频轮询 `ssh -O check`（如每 500ms，登录成功后停止），一旦检测握手成功，顶部状态灯变绿并自动复用该 Socket 加载第 1 栏会话列表与第 2 栏目录树。
- **远端 `agy` 环境严格不越权原则**：
  - 后台经 ControlMaster 调用远端 `agy` 时，直接使用 `agy`（或该主机在 `config.toml` 中显式配置的 `hosts.<alias>.agy_path`），**禁止**客户端私自修改远端配置文件或做隐式 Shell 环境注入；
  - 若远端返回找不到 `agy`（如退出码 127），在第 1 栏直接展示清晰错误信息，由用户自行配置远端环境或在 `config.toml` 指定 `agy_path`。
- **远端文件与目录读取**：
  - 经由同一 ControlMaster 通道执行只读命令（如标准 POSIX `stat` / `ls` / `head -c` / `cat` 或 SFTP 子系统）实现 `list_dir`、`stat_file`、`read_file_bytes`，单次认证后全程免密；
  - 所有传给远端 Shell 的路径参数**必须经过严格的单引号安全转义（POSIX shell escaping）**，彻底杜绝空格、中文、特殊字符与命令注入风险。
- **断线感知与一键重连（应对 macOS 合盖休眠）**：
  - 后台命令或保活探测发现连接断开时，顶部状态灯变红并展示轻量横幅：`SSH 连接已断开 · [重新连接]`；
  - 断线期间**保留当前所有已打开文件 Tab 的缓存内容不丢失**；点击 `[重新连接]` 重新触发前置握手，恢复后支持一键续接原会话。

---

## 5. 第 1 栏：会话列表与「单击浏览 / 双击切入」状态机

### 5.1 会话数据解析
通过公开命令 `agy conversations list --limit 0 --sort age` 拉取会话列表。典型公开输出格式如下：

```text
Saved conversations: 40 (total 204.9 MB)

ID                                    SIZE     MODIFIED          STATUS  TITLE
7903e226-416d-40f1-b5fe-58ac47655576  25.8 MB  2026-09-23 04:36  idle    Cracking Concert LED Wristbands
```

解析器须稳健兼容表头、空列表、大小单位（`B`/`KB`/`MB`/`GB`）、不同状态值（`idle`/`running` 等）以及含空格/中文/符号的 `TITLE`。排序策略：**置顶会话优先 + 按修改时间倒序**。

### 5.2 本地会话-工程目录映射
因为公开 CLI 列表输出不含工程路径，`agyer` 支持以下双源解析策略：
1. **未加密会话数据库只读解析**：在加载会话列表时与 `agy conversations list` 并发执行一次严格只读查询（Local 与 SSH 均支持，使用标准 SQLite `mode=ro` + `PRAGMA query_only = ON`，受限环境自动回退 `immutable=1`，并设 `2s` 超时兜底防止慢盘阻塞），从 `conversation_summaries.db` 提取各会话关联的 `workspace_uris` 工程目录；
2. **本地覆盖与回退映射**：在 `~/.local/share/agyer/state.json` 中维护 `(host_id, conversation_id) -> SessionMeta`（记录用户手动覆盖的 `project_dir`、`extra_dirs`、`pinned`、`last_opened`）；只读数据库仅对尚未绑定 `project_dir` 的会话自动回填，**绝不覆盖用户手动更改过的目录**。

### 5.3 核心交互：单击浏览 vs 双击切入（防误杀核心设计）
第 1 栏严格分离 **“浏览上下文（Browsing Session）”** 与 **“主终端活跃会话（Attached Terminal Session）”**：

| 用户操作 | 行为定义 |
| :--- | :--- |
| **单击会话** | **仅切换浏览上下文**：第 2 栏立即切换展示该会话的 `brain/<id>` 与工程目录，供用户随时点开文件浏览；**绝对不打断、不切换 Tab 1 主终端** |
| **双击会话**（或点第 2 栏顶部 `[切入终端]`） | **主动切入 Tab 1 主终端**：将 Tab 1 切换至目标会话并自动聚焦 Tab 1（详见下方切入流程） |
| **`Cmd + 单击会话`** | 在**新窗口**中打开并直接切入该会话（同一 Host 下多会话并行的快捷入口） |

#### 双击切入 Tab 1 的完整状态流转
1. **检查 Tab 1 当前状态**：
   - 若 Tab 1 当前正在运行 `agy`（或用户在普通 Shell 中正执行前台耗时进程，可通过 PTY 前台进程组检测 + `agy` 状态判定）：弹出防误杀确认框：
     - **`[在新窗口打开（推荐）]`**
     - **`[中断并切换]`**
     - **`[取消]`**
   - 若 Tab 1 已通过 `/exit` 回到空闲 Shell 提示符（或刚打开无活跃任务）：跳过确认框，直接切入。
2. **检查目标会话的 `project_dir` 绑定**：
   - 已绑定：直接使用已记录的 `project_dir`；
   - 未绑定（历史外部会话首次双击）：弹出轻量目录选择器（展示最近常用目录列表 + 系统目录选择器/SSH 手动路径输入 + `[跳过，以当前目录启动]`），选定后永久写入 `state.json`。
3. **在真实登录 Shell 中启动目标会话**：
   - 在 Tab 1 的交互式登录 Shell 中执行：
     ```bash
     cd '<shell_escaped_project_dir>' && agy -r <conversation_id> [--add-dir '<extra_dir>' ...]
     ```
   - 切入后自动聚焦到 Tab 1，并更新“主终端活跃会话”标记与窗口标题。

#### 双态视觉区分（避免用户混淆）
- **主终端活跃会话（Attached）**：第 1 栏该项左侧显示**常亮绿色终端图标/徽章**，Tab 1 标题同步显示 `agy · <会话标题>`；
- **当前浏览会话（Browsing）**：第 1 栏该项显示选中高亮背景底色；第 2 栏顶部清晰展示当前浏览的会话名称；当“浏览会话 ≠ 主终端活跃会话”时，第 2 栏顶部右侧醒目展示 `[切入终端]` 按钮（点击效果等同双击）。

### 5.4 `+ 新建会话` 与 Pending Session ID 自动关联
1. 点击第 1 栏顶部 `+` 按钮弹出新建会话对话框：
   - **工程目录**（必填：本地支持原生目录选择框与最近目录；SSH 支持路径输入与历史目录联想）；
   - **可选公开启动参数**（折叠高级选项）：`--model`、`--mode`（`auto`/`plan`/`accept-edits`）、`--add-dir`（可多项）、`--sandbox`。
2. 确认后（若 Tab 1 有运行中任务先走防误杀护栏），在 Tab 1 真实 Shell 中执行 `cd '<project_dir>' && agy [flags]`，并创建临时 **`Pending Session`** 占位态（第 2 栏工程目录立即生效，`brain/` 区显示“等待首轮对话生成会话 ID...”）。
3. **自动发现新 `conversation_id`**（100% 基于公开观测）：
   - 记录启动前已有的会话 ID 集合；
   - 随后通过低频对比 `agy conversations list --limit 5 --sort age` 新增的 ID（或监听本机 `brain/` 新增 UUID 目录 / 捕获终端 OSC 8 链接中的 `brain/<uuid>`）；
   - 一旦捕获新 ID，自动将 `Pending Session` 升级为正式会话，永久写入 `(host_id, new_id) -> project_dir`，并刷新第 1 栏列表与第 2 栏 `brain/<new_id>` 目录树。

### 5.5 会话搜索与右键菜单
- **顶部实时过滤框**：按会话标题或绑定的工程目录名即时过滤第 1 栏列表。
- **右键菜单**：
  - `切入主终端`
  - `在新窗口打开`
  - `指定 / 更改工程目录...`
  - `置顶 / 取消置顶`
  - `压缩会话 (agy conversations compact)`
  - `删除会话 (agy conversations clean)`（需二次危险确认；须校验命令 `stdout`，若 `agy` 因会话正被其他进程占用等原因返回退出码 `0` 但输出跳过/未匹配信息，须将实际输出原样提示给用户，禁止误报“会话已删除”）
  - `在 Finder 中打开工程目录`（仅 Local）

---

## 6. 第 2 栏：上下双树目录浏览器

第 2 栏顶部工具条包含：当前浏览会话名、按需出现的 `[切入终端]` 按钮、`[刷新]` 按钮、`[显示/隐藏点文件]` 开关以及实时文件名过滤框。

### 6.1 上下双树分区结构
1. **上半区 — 会话目录（Session Artifacts）**：
   - 根目录固定为当前浏览会话对应的 `~/.gemini/antigravity-cli/brain/<conversation_id>`；
   - 若目录尚不存在（如 Pending Session 或空会话），展示柔和空态说明，不报错。
2. **下半区 — 工程目录（Workspace）**：
   - 根目录为该会话绑定的 `project_dir`（若配置了 `--add-dir` 附加目录，则在工程目录区并列展示多个根）；
   - 若该历史会话尚未绑定工程目录，**不强弹窗打断浏览**，下半区展示轻量引导卡片：`未关联工程目录 · [选择目录]`，并支持从 Finder 直接拖入文件夹完成绑定（Local）。

### 6.2 刷新策略与防卡死机制
- **Local 模式**：使用 `notify`（macOS FSEvents）监听已展开目录及 `brain/<id>`，防抖 `200ms` 自动增量刷新树结构。
- **SSH 模式**：
  - 工程目录采用**按需懒加载**（点击文件夹箭头时才请求该层目录列表）+ 手动点击刷新按钮；
  - 仅对已展开的 `brain/<id>` 会话目录执行轻量低频轮询（默认每 `5s` 一次，应用失焦时自动暂停），以便 AI 产出的计划/文档及时浮现。
- **目录降噪与超大目录保护**：
  - 默认折叠并低对比度展示常见构建/依赖目录（`.git`、`target`、`node_modules`、`.venv`、`dist`、`build`）；
  - **超大目录截断保护**：单层目录条目超过 **`2,000` 项**时截断渲染前 `2,000` 项，底部显示提示条“条目过多（共 N 项），请使用顶部过滤框查找”，防止 UI 卡死或 SSH 输出爆炸。

### 6.3 打开文件行为
- **单击文件**：直接在第 3 栏以**正常可关闭 Tab** 打开（不做临时预览 Tab，点击什么打开什么，由用户主动关闭）；
- **同路径去重**：若目标文件路径已在第 3 栏打开，直接激活该已有 Tab，不重复创建。

---

## 7. 第 3 栏：Tab 容器与类 iTerm2 正规终端引擎

### 7.1 三类 Tab 模型与管理规则

```rust
pub enum TabKind {
    PrimaryAgyTerminal,           // 永远固定在索引 0，不可关闭
    ManualTerminal(TerminalId),   // 可关闭、纯手动、独立 PTY，不跟随左侧会话点击/双击变化
    FileViewer(FileTabState),     // 可关闭、只读文件/Markdown/图片浏览器
}
```

- **Tab 1（主 `agy` 终端）**：
  - 永久置顶最左侧，**无关闭按钮**，任何快捷键（含 `Cmd+W`）与右键批量关闭操作都**绝不可关闭 Tab 1**；
  - 底层是真实交互式登录 Shell：用户在 `agy` 中输入 `/exit` 退出后，平滑回落到同一 `<project_dir>` 下的普通 Shell 提示符，可直接当普通终端使用，或手动敲 `agy -c` / 按 `↑` 回车续接原会话。
  - **退出后自由漫游不乱刷目录**：用户在普通 Shell 中临时 `cd` 不强行改写第 2 栏绑定的工程目录，只有主动双击会话或在左侧手动更改绑定时才变更工程目录。
- **可关闭的纯手动 Terminal Tab**：
  - 通过 Tab 栏右侧 `+` 按钮或快捷键 `Cmd+T` 新建；
  - **完全独立**：不受第 1 栏单击或双击会话影响，带有独立关闭按钮 `×`（关闭时终止对应子 PTY）；
  - **默认工作目录**：新建时自动落到当前选中会话的 `project_dir`（若未绑定则落在 `$HOME`）；在 SSH 窗口下自动复用当前 ControlMaster 连接直接打开远端登录 Shell。
- **Tab 栏右键菜单**：
  - `关闭当前 Tab`（Tab 1 置灰禁用）
  - `关闭其他文件 Tab`
  - `关闭所有文件 Tab`（批量清理打开的只读文件 Tab，**自动保留 Tab 1 主终端与所有手动 Terminal Tab**）

### 7.2 类 iTerm2 正规终端规格（主终端与手动终端共用 `TerminalView`）
基于 `alacritty_terminal` + `portable-pty` + GPUI Metal 自绘网格实现，必须满足：
- **色彩与渲染**：24-bit Truecolor、256 色、标准 ANSI 属性（粗体/斜体/下划线/反色/删除线）、高 DPI Retina 清晰度、60/120fps GPU 流畅滚动。
- **文字与中文输入法（关键）**：完整 Unicode / Emoji / CJK 双宽字符对齐；原生 macOS CoreText 字体渲染与回退（Fallback）；**完整的中文/日文/韩文 IME 组合输入支持**（输入法候选窗精准定位在终端光标处，预编辑文本实时显示）；支持等宽编程字体连字（Ligatures）。
- **交互与辅助功能**：
  - 可配置滚动历史（默认 `10,000` 行）；
  - `Cmd+F` 终端历史与视口内文本搜索（支持高亮匹配项与上下跳转）；
  - 完整鼠标协议上报（兼容 `agy` TUI 滚动、选择及 `vim`/`htop`）；
  - 鼠标选区复制、系统剪贴板复制粘贴（`Cmd+C` / `Cmd+V`，支持 Bracketed Paste）；
  - 窗口尺寸变化自动同步 `SIGWINCH` / PTY `resize(cols, rows)`。

### 7.3 全终端超链接引擎（主终端与所有手动 Terminal Tab 均启用）
- **双重识别源**：
  1. **OSC 8 标准转义超链接**（`alacritty_terminal` 原生解析，如 `agy` 输出的 `\x1b]8;;file:///abs/path/to/file.rs#L10-L20\x1b\\...`）；
  2. **正则智能匹配**：识别终端文本中的 `http://` / `https://` URL、绝对路径（`/path/to/file.ext`）、用户主目录路径（`~/...`）、相对路径（`./...`、`src/main.rs`），并自动提取行号/列号后缀（`:42`、`:42:10`、`#L42`、`#L10-L20`）。
- **交互方式**：
  - 按住 **`Cmd`** 并将鼠标悬停在超链接上时，显示下划线高亮与手型指针（可选轻 Tooltip 显示目标路径与行号）；
  - **`Cmd + 单击`** 触发打开：
    - **`http(s)://` 链接**：调用 macOS 系统默认浏览器打开；
    - **`file://` 链接或本地/远端文件路径**：
      - **Local 窗口**：直接解析本地绝对路径（相对路径基于当前会话 `project_dir` 解析）；
      - **SSH 窗口**：`file:///home/user/...` 或 `/home/user/...` **按当前 SSH 远端主机路径解析**，通过 `SshBackend`（复用 ControlMaster）异步拉取远端文件内容；
      - 打开动作：在第 3 栏新建（或激活已有同路径）只读文件 Tab，并**自动滚动居中、临时高亮目标行或行区间（如 `L10-L20`）**。

---

## 8. 第 3 栏：只读高性能文件浏览器与 Markdown 预览

所有文件 Tab 均为**纯只读高性能浏览**，严禁误改文件。

### 8.1 打开前 `stat` 防护策略（兼顾本地与 SSH 远端）
在读取完整内容前，先调用 `HostBackend::stat_file(path)` 并采样前 `8 KB` 魔数/字节：
1. **图片文件**（`png`/`jpg`/`jpeg`/`gif`/`webp`/`bmp`/`svg`）：进入独立图片查看器，支持滚轮/快捷键缩放与自适应窗口（SSH 远端图片异步拉取到内存缓存显示）。
2. **二进制文件**（非图片，含 NUL 字节或高比例非文本字节，如 `.bin`/`.sqlite`/`.o`/`.dylib`/模型权重）：直接展示清晰的元信息卡片（路径、大小、MIME/类型、提示“二进制文件不支持文本预览”），绝不乱码或卡死。
3. **超大文本/日志文件**（默认阈值 `2 MB`，可在 `config.toml` 配置）：默认仅拉取前 **`200 KB`** 预览，顶部显示醒目横幅：`文件较大（例如 128 MB），当前仅预览前 200 KB · [加载完整文件]`，保证 SSH 与本地均毫秒级首屏响应。

### 8.2 代码 / 脚本 / 纯文本浏览器
- **支持格式**：Markdown 源码、Rust/Python/JS/TS/Go/C/C++/Java/Swift/Shell/SQL/JSON/YAML/TOML/XML/HTML/CSS/Dockerfile/Makefile/Log/纯文本等。
- **渲染特性**：
  - 虚拟化滚动渲染（仅排版绘制可视区行，大文件流畅）；
  - 左侧行号沟槽、目标行/区间高亮定位（响应终端与 Markdown 跳转）；
  - 顶部轻量工具条：文件路径面包屑、编码/语言/文件大小、`[刷新]` 按钮、`Cmd+F` 文件内搜索条（高亮与上/下一个匹配）。
- **自动热重载（Auto-Reload）**：
  - **Local 模式**：通过 FSEvents 监听所有已打开的文件 Tab，当 `agy` 修改磁盘文件时自动重新加载内容并**保持当前滚动位置**；
  - **SSH 模式**：提供显式 `[刷新]` 按钮，并在用户切回该文件 Tab 时轻量校验远端 `mtime`/大小，若有变更自动静默刷新或顶部提示更新。

### 8.3 Markdown 与 HTML 预览器
- **支持格式与二态切换**：打开 `.md` / `.markdown` 与 `.html` / `.htm` 文件默认进入 **`预览`** 模式（**左源码 + 右预览**左右分栏，预览区左对齐铺满）；顶部工具栏支持一键切换 **`预览` / `源码`**（纯源码视图）。
- **源码窗格着色规范**：Markdown / HTML 源码窗格统一使用普通文本颜色渲染（保留搜索命中高亮与目标行号跳转高亮），避免语法着色器对注释（如 `<!-- more -->`）或标签误判导致源码异常标红。
- **原生 GPUI 渲染能力**：
  - 标题（H1–H6）、段落、有序/无序列表、嵌套引用、水平分割线；
  - GFM / HTML 表格（列对齐、斑马纹、水平滚动保护）、任务列表复选框（`- [x]` / `- [ ]`）；
  - 围栏代码块 / `<pre><code>` 语法高亮（显示语言标签 + 一键复制代码按钮）、行内代码样式；
  - HTML 解析自动过滤 `<script>` / `<style>` / `<noscript>` / `<template>` 及注释，并完整解码常见与数字 HTML 实体；
  - **GitHub Alerts 样式卡片**：支持 `> [!NOTE]`、`> [!TIP]`、`> [!IMPORTANT]`、`> [!WARNING]`、`> [!CAUTION]`；
  - **图片加载**：支持绝对路径与相对当前文档路径的本地图片及 **SSH 远端图片**（经 `SshBackend` 异步拉取内存缓存并渲染）；
  - **文档内链接打通**：点击文档内的 `file:///...#L10-L20` 或相对路径文件链接，与终端超链接一致——在第 3 栏直接打开/激活对应本地或 SSH 远端文件 Tab 并跳转行号；点击 `http(s)` 调用系统默认浏览器。
- **Mermaid V1 明确降级策略**：V1 对 ` ```mermaid ` 代码块按代码块高亮渲染并在顶部标注 `Mermaid（V1 源码展示）` + 一键复制源码按钮，不渲染为乱码（图形化渲染规划于 V2）。

---

## 9. 配置、持久化、快捷键与非功能指标

### 9.1 用户配置文件（`~/.config/agyer/config.toml`）
首次启动若不存在则自动生成带注释的默认模板：

```toml
[ui]
theme = "system"             # "system" | "dark" | "light"
sidebar_sessions_width = 220
sidebar_files_width = 260

[terminal]
font_family = "JetBrains Mono"
font_size = 13.5
line_height = 1.35
ligatures = true
scrollback_lines = 10000

[viewer]
max_inline_file_mb = 2       # 超过此大小默认仅加载前 200KB 预览
preview_head_kb = 200
max_dir_entries = 2000       # 单层目录最大展示条目数
show_hidden_files = false

[local]
# 可选：若本机 agy 不在默认登录 Shell PATH 中，可手动指定绝对路径
# agy_path = "/Users/yourname/.local/bin/agy"

[ssh]
control_persist = "10m"
server_alive_interval = 30
brain_poll_interval_secs = 5 # SSH 模式下已展开 brain 目录的轮询间隔

# 可选：按 ~/.ssh/config 的 Host 别名单独指定远端 agy 路径
# [hosts.prod-gpu]
# agy_path = "/home/ubuntu/.local/bin/agy"
```

### 9.2 应用状态持久化（`~/.local/share/agyer/state.json`）

```json
{
  "version": 1,
  "window": {
    "width": 1440,
    "height": 900,
    "col1_width": 220,
    "col2_width": 260,
    "col1_collapsed": false,
    "col2_collapsed": false
  },
  "last_host": "local",
  "recent_ssh_targets": ["ubuntu@10.0.0.8"],
  "recent_dirs": {
    "local": ["/Users/alice/agyer"]
  },
  "sessions": {
    "local::7903e226-416d-40f1-b5fe-58ac47655576": {
      "project_dir": "/Users/alice/agyer",
      "extra_dirs": [],
      "pinned": false,
      "last_opened_at": "2026-11-29T22:00:00Z"
    }
  }
}
```

### 9.3 macOS 快捷键对照表

| 快捷键 | 作用域 | 功能 |
| :--- | :--- | :--- |
| `Cmd+1` | 全局 | 秒切回第 1 个 Tab（主 `agy` 终端）并自动聚焦光标 |
| `Cmd+2` ~ `Cmd+9` | 全局 | 快速切换至第 2 ~ 9 个 Tab |
| `Cmd+T` | 全局 | 新建一个可关闭的纯手动 Terminal Tab（默认在当前工程目录） |
| `Cmd+W` | 全局 | 关闭当前 Tab（**若焦点在 Tab 1 主终端则忽略，永久防误关**） |
| `Cmd+N` | 全局 | 打开新的独立应用窗口 |
| `Cmd+B` | 全局 | 折叠 / 展开第 1 栏（会话列表） |
| `Cmd+Shift+E` | 全局 | 折叠 / 展开第 2 栏（目录列表） |
| `Cmd+F` | 终端 / 文件 Tab | 打开终端搜索栏或文件内搜索栏 |
| `Cmd+K` | 终端 Tab | 清屏 |
| `Cmd+Shift+F` | 全局 | 聚焦第 1 栏会话搜索框 |
| `Cmd+点击` | 终端内超链接 | 在第 3 栏打开本地/SSH 文件并跳行（或系统浏览器打开 HTTP URL） |
| `Cmd+点击` | 第 1 栏会话项 | 在新窗口中打开并切入目标会话 |

### 9.4 非功能需求与性能指标
- **响应与帧率**：终端输出洪峰（如 `cat` 大日志）下 UI 仍保持流畅（通过输出批量合帧消费，避免每字节触发重绘），Metal 渲染稳定 60/120fps。
- **零阻塞主线程**：所有磁盘 I/O、子进程执行、`ssh` ControlMaster 命令、Markdown 解析与语法高亮均在 Tokio 后台线程异步完成。
- **内存与资源清理**：关闭手动 Terminal Tab、原地切换 Host、关闭窗口或退出应用时，必须可靠关闭关联 PTY 并回收子进程，杜绝僵尸/孤儿进程；文件缓存受 LRU 上限约束。

---

## 10. 分阶段开发里程碑（M0 ~ M5）与验收标准

Antigravity 须严格按以下阶段推进，每个阶段完成编译、单元测试与功能验收后再进入下一阶段：

### M0：环境校验与强解耦最小骨架
- 检查本机 Rust / Xcode CLT 环境，建立 Cargo Workspace（`agyer-core` + `agyer-app`）；
- 锁定 `Cargo.toml` 中 GPUI 与 `gpui-component` 的精确可编译版本；
- 跑通可拖拽调宽、支持 `Cmd+B`/`Cmd+Shift+E` 折叠、跟随系统深浅色的三栏空白窗口与窗口标题栏格式。
- **验收**：`cargo check --workspace` 与 `cargo test -p agyer-core` 全部通过，窗口正常弹出。

### M1：类 iTerm2 终端引擎与 Tab 容器
- 集成 `alacritty_terminal` + `portable-pty` 实现通用 `TerminalView`（24-bit 真彩色、Unicode/CJK/中文 IME、连字、滚动历史、`Cmd+F` 搜索、鼠标上报、复制粘贴）；
- 落地第 3 栏 Tab 栏：永久不可关闭的 Tab 1 主终端（真实登录 Shell）+ `Cmd+T`/`+` 新建可关闭手动 Terminal Tab + `Cmd+1..9`/`Cmd+W` 快捷键；
- 在 `agyer-core` 完成 `hyperlink.rs`（OSC 8 + 正则文件路径/行号/URL 解析）及全套单元测试，并在所有 Terminal Tab 接入 `Cmd+Hover` 高亮。
- **验收**：Tab 1 与手动 Terminal Tab 中中文输入法、真彩色 TUI（如直接运行 `agy`、`vim`、`htop`）、`/exit` 回落普通 Shell 均正常。

### M2：Local 会话管理与双树目录浏览器
- 实现 `LocalBackend`、`agy conversations list` 解析（含单测）、`config.toml` 与 `state.json` 持久化；
- 实现第 1 栏会话列表、实时搜索、置顶与右键菜单（`compact`/`clean`/指定目录）、**单击浏览与双击切入状态机**（含运行中防误杀弹窗与 `Cmd+点击` 新窗口）、`+ 新建会话` 弹窗与 `Pending Session` ID 自动发现；
- 实现第 2 栏上下双树（`brain/<id>` + 工程目录）、FSEvents 实时监听、过滤、隐藏文件开关、忽略目录折叠、超大目录截断与空态目录绑定卡片。
- **验收**：本机真实加载 `agy conversations list`，单击历史会话看目录不打断运行中的 `agy`，双击可弹出护栏或无缝 `cd + agy -r` 切入。

### M3：只读文件浏览器、Markdown 预览与超链接闭环
- 实现 `stat` 前置拦截（二进制卡片、`>2MB` 首部 `200KB` 预览 + `[加载完整文件]`、图片查看器）；
- 实现代码/脚本只读高亮视图（虚拟滚动、行号定位、`Cmd+F` 搜索、Local FSEvents 自动热重载）；
- 实现 Markdown 三态视图（`预览` / `源码` / `左右分栏`、表格、任务列表、代码块高亮、GitHub Alerts、本地图片、文档内 `file://` 跳转、Mermaid 高亮降级）；
- 打通同路径 Tab 去重、右键“关闭所有文件 Tab”，以及所有 Terminal Tab `Cmd+点击` 超链接打开文件并跳行。
- **验收**：在终端内 `Cmd+点击` `agy` 生成的 `file:///...#L10-L20` 链接及手动终端编译报错路径，均精准打开并高亮定位。

### M4：OpenSSH ControlMaster 远程完整闭环
- 实现 `~/.ssh/config` 解析器（含单测）与 `SshBackend`（ControlMaster Socket 管理、安全路径转义）；
- 实现顶部 `Host` 切换器、Host 切换运行护栏（新窗口打开 / 关闭并切换 / 取消）与旧 Host 文件 Tab 清理；
- 实现**终端前置握手**（支持密码/指纹/2FA 交互认证）、断线状态横幅与一键重连（断线保留已打开文件 Tab）；
- 打通 SSH 远端 `agy` 会话列表、远端找不到 `agy` 的清晰错误引导、远端双树懒加载与 `brain/<id>` 轻量轮询、远端文件/图片/超链接透明打开、远端手动 Terminal Tab 复用连接。
- **验收**：切至真实 SSH 主机完成一次认证后，在远端跑 `agy`、浏览远端双树、点击远端终端 `file://` 超链接打开远端代码与 Markdown（含远端图片），全程免二次输密码。

### M5：打磨、全量测试与 macOS `.app` 打包交付
- 完善深/浅色主题对比度细节、窗口尺寸与分栏宽度记忆、多窗口状态隔离与优雅退出清理；
- 补全 `agyer-core` 全模块单元测试与回归验证；
- 编写 `scripts/bundle_macos.sh` 按架构**分开生成**可直接双击运行的独立 `agyer.app`（支持 `arm64` / `x86_64` / `all`，产出 `dist/arm64/agyer.app` 与 `dist/x86_64/agyer.app`，不合并为 Universal 二进制；含 `Info.plist` 校验、ad-hoc 签名、单架构 Mach-O 校验与 Finder 启动时的本地登录 Shell `PATH` 继承验证）。
- **验收**：通过 `agyer.app` 图标启动可完整完成 Local 与 SSH 全流程端到端验证。

---

## 11. V2 演进方向（明确不在 V1 范围，避免范围蔓延）
以下能力延后至 V2 迭代，V1 开发期间保持克制不提前引入：
1. 代码/文件浏览器的右键“复制带行号路径 / 一键发送引用至主终端”；
2. Markdown 内 Mermaid 图表原生图形化渲染；
3. 终端 Tab 内部窗格分屏（`Cmd+D` / `Cmd+Shift+D`）；
4. 文件浏览器轻度编辑与本地/SSH 远端回写保存；
5. 第 2 栏 Git 状态高亮与跨工程全文搜索；
6. 图形化偏好设置窗口（`Cmd+,`）与 Apple 公证签名 `.dmg` 安装包。
