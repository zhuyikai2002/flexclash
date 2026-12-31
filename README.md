<div align="center">

# FlexClash

基于 Tauri 2 与 Vue 3 的 Mihomo（Clash Meta）桌面代理客户端

仓库当前版本：**0.7.4**（`package.json`、`src-tauri/Cargo.toml`、`src-tauri/tauri.conf.json` 三处一致）

[License: MIT](./LICENSE)

[功能](#功能) · [平台支持](#平台支持) · [下载与安装](#下载与安装) · [本地开发](#本地开发) · [构建与发布](#构建与发布) · [开源协议与致谢](#开源协议与致谢)

</div>

FlexClash 是一个使用 Tauri 2（Rust + 系统 WebView）和 Vue 3 编写的 Mihomo（Clash Meta）桌面客户端，面向 Windows 与 Linux，另提供 macOS Apple Silicon 预览版。

控制面请求、系统代理切换、TUN 生命周期管理以及 `/traffic`、`/logs` WebSocket 数据流都收口在 Rust 后端，前端通过 Specta 生成的类型化 IPC 接收状态与数据。

默认端口为混合代理端口 `7897`、REST 控制端口 `9091`（避开常见的 `7890` / `9090`），两者在 `src-tauri/src/config/profile.rs` 中为保留字段，会覆盖订阅里的同名字段。

## 功能

* **基础视图**：仪表盘（内核状态、系统代理/开机自启/TUN 开关、实时速率、折叠日志）、策略组与节点延迟测速、虚拟列表连接页（支持过滤与断开）、原生 Canvas 流量统计图（1h / 24h / 7d）。
* **桌面集成**：Windows 11 Mica / Windows 10 Acrylic 背景（`window-vibrancy`，按 build number 选择，失败时静默回退）；支持简体中文与 English 实时切换；单实例运行，重复启动会聚焦已有窗口；异常退出诊断与持久化 `runtime.log`。
* **系统代理**：Windows 写入 WinINET 32/64 位注册表；Linux 调用 GNOME `gsettings`；macOS 使用 `networksetup`。启动时会对残留的死端口回环代理做自愈清理（非回环代理不动），退出时按系统事件释放。
* **TUN 模式**：Windows 集成 Wintun 并通过 UAC 提权（`ShellExecuteExW` + `CREATE_NO_WINDOW` 隐藏控制台）；Linux 通过 file capabilities（`cap_net_admin,cap_net_bind_service=+ep`）免 `sudo` 运行；macOS 通过 `sudo -n` 配合一次性安装的 sudoers 规则运行。TUN 开启期间常规 sidecar 启动会被守卫拒绝，避免双内核抢占端口。
* **数据流与 IPC**：Rust 后台每秒广播一次 `AppStateSnapshot`；`/traffic` 每秒仅推送最新值，`/logs` 每 500ms 攒批推送（上限 4096 行，超出丢弃最旧行），断连后按 500ms–10s 指数退避重连。Specta 自动生成 `src/bindings.ts`。
* **内核与应用更新**：当前内置 Mihomo 内核为 **v1.19.32**（版本与 sha256 固定在 `.github/actions/fetch-mihomo/action.yml`），界面显示的版本号直接读取 `mihomo -v`。集成 `tauri-plugin-updater` 支持检查更新与展示 Release Notes；Linux 通过包管理器安装时仅提示升级指引，不直接覆盖 `/usr/bin/flexclash`。

## 平台支持

| 平台 | 状态 | 系统代理 | 备注 |
| --- | --- | --- | --- |
| Windows 11 | 支持 | WinINET / 注册表 | Mica 背景 + Wintun |
| Windows 10 | 支持 | WinINET / 注册表 | Acrylic 背景 + Wintun |
| Linux (GNOME / WSL2 / Arch) | 支持 | gsettings | Arch / EndeavourOS 提供 PKGBUILD |
| macOS 26 (Apple Silicon) | 预览版（未签名） | networksetup | 仅 arm64；首次打开需右键「打开」或 `xattr -d com.apple.quarantine`；TUN 需配置 `sudo -n` |

## 下载与安装

从 [Releases](https://github.com/zhuyikai2002/flexclash/releases) 下载对应平台产物：

| 平台 | 安装包 |
| --- | --- |
| Windows | `FlexClash_<ver>_x64-setup.exe`（NSIS）、`FlexClash_<ver>_x64_en-US.msi` |
| Linux | `FlexClash_<ver>_amd64.deb`、`FlexClash_<ver>_amd64.AppImage`，以及 Tauri 默认命名的 `.rpm` |
| macOS (Apple Silicon) | `FlexClash_<ver>_aarch64.dmg`（未签名、未公证） |

产物种类由 `src-tauri/tauri.conf.json` 的 `bundle.targets: "all"` 决定：Windows 为 NSIS + MSI，Linux 为 deb + rpm + AppImage，macOS 为 dmg（最低系统版本 26.0）。安装包体积与内存占用请以自己平台的发布构建实测为准，本文档不列未经测量的数字。

### Arch / EndeavourOS

仓库内提供了 `flexclash-bin` 的 PKGBUILD，会从 GitHub Release 下载 `.deb` 解包，并在安装/升级钩子中执行 `setcap cap_net_admin,cap_net_bind_service=+ep /usr/bin/mihomo`：

```bash
git clone https://github.com/zhuyikai2002/flexclash.git
cd flexclash/packaging/arch
makepkg -si
```

> ⚠️ `packaging/arch/PKGBUILD` 里的 `pkgver` 目前仍固定为 `0.6.3`，落后于仓库版本 `0.7.4`。直接 `makepkg -si` 会去下载 `v0.6.3` 的 `.deb`，安装前请按需手改 `pkgver`（并同步 `sha256sums_x86_64`，目前为 `SKIP`），或等打包文件更新后再安装。

## 架构概览

```mermaid
graph TB
    subgraph Frontend["Vue 3 Frontend (WebView)"]
        UI["Views & Components"]
        Stores["Pinia Stores"]
        Bindings["src/bindings.ts"]
        UI --> Stores --> Bindings
    end

    subgraph Backend["Rust Core (Tauri 2)"]
        Commands["Specta Commands"]
        Watcher["State Watcher (1s)"]
        Ingest["WS Ingest (tokio-tungstenite)"]
        Sidecar["Kernel Supervisor"]
        Proxy["System Proxy Manager"]
        Tun["TUN Manager"]
    end

    subgraph Kernel["Mihomo Core"]
        REST["REST API :9091"]
        WS["WebSocket /traffic · /logs"]
        TUN_IF["TUN Interface"]
    end

    Bindings --> Commands
    Watcher -.-> Stores
    Ingest -.-> Stores
    Commands --> REST
    Commands --> Sidecar
    Commands --> Proxy
    Commands --> Tun
    Ingest --> WS
    Sidecar --> Kernel
```

## 技术栈

* **前端**：Vue 3.5、Vite 5.4、TypeScript 5.6、Pinia 2.3、Tailwind CSS 3.4、`@tanstack/vue-virtual` 3.10、`vue-i18n` 11.4、`@tauri-apps/api` 2.x
* **后端**：Rust 1.78+、Tauri 2.x、`specta` / `tauri-specta` 2.0.0-rc.25、`reqwest` 0.12（rustls）、`tokio` 1.x、`tokio-tungstenite` 0.26、`rusqlite` 0.31（bundled）、`window-vibrancy` 0.8、`winreg` 0.52 / `windows` 0.58（仅 Windows）

## 本地开发

### 环境要求

* Node.js >= 20
* Rust >= 1.78（stable，见 `src-tauri/Cargo.toml` 的 `rust-version`）
* **Linux 构建依赖**：`libwebkit2gtk-4.1-dev`、`libappindicator3-dev`、`librsvg2-dev`、`patchelf`、`libssl-dev`（Arch 系：`webkit2gtk-4.1`、`libappindicator-gtk3`、`librsvg`、`openssl`）
* **Mihomo 二进制**：当前固定为 `v1.19.32`，需放入 `src-tauri/binaries/` 并按 Tauri `externalBin` 规则命名（该目录被 `.gitignore` 忽略，必须本地自备；缺失会让 `tauri-build` 在解析 `bundle.externalBin` 时直接失败，`cargo check`/`clippy`/`test` 也跑不起来）：
  * Windows：`mihomo-x86_64-pc-windows-msvc.exe`（来自 `mihomo-windows-amd64-compatible-v1.19.32.zip`）
  * Linux：`mihomo-x86_64-unknown-linux-gnu`（来自 `mihomo-linux-amd64-v1.19.32.gz`，需 `chmod +x`）
  * macOS (Apple Silicon)：`mihomo-aarch64-apple-darwin`（来自 `mihomo-darwin-arm64-v1.19.32.gz`，需 `chmod +x`）

升级内核时修改 `.github/actions/fetch-mihomo/action.yml` 中的 `version` 与对应 `sha256` 即可。

### 启动与检查

```bash
# 安装前端依赖
npm install

# 启动开发模式（Vite dev server + Tauri 热重载）
npm run dev

# 仅拉前端页面（不启动 Rust 侧）
npm run dev:web
```

### 代码检查

CI（`.github/workflows/ci.yml`）实际执行的命令，按同样顺序本地跑一遍即可复现门禁：

```bash
# 前端类型检查（等价于 npm run check:types）
npx vue-tsc --noEmit

# 以下命令在 src-tauri 目录内执行
cd src-tauri
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --lib
cargo test --test profile
```

`cargo test`（无参数）不是推荐的默认命令：`src-tauri/tests/proxy.rs` 会写 `HKCU`，CI 有意只跑 `--lib` 与纯逻辑的 `tests/profile.rs`。

CI 还有一步绑定漂移检查，**它会改写工作树里的 `src/bindings.ts`**，因此只能在可写副本或 CI 中执行：

```bash
cd src-tauri
cargo run --bin export-bindings --features export-bindings
git diff --exit-code -- src/bindings.ts
```

### macOS TUN 免密规则（一次性）

macOS 不支持 Linux 的 `setcap`，GUI 也不弹出密码框，因此 TUN 统一走 `sudo -n`。规则按路径逐字匹配，仓库或 `.app` 移动后需要重新运行脚本：

```bash
./scripts/install-sudoers.sh --check   # 预览规则并运行 visudo -c
./scripts/install-sudoers.sh           # 正式安装（需要输入一次密码）
./scripts/verify-sudoers.sh            # 验证规则、语法与免密调用
```

规则仅放行内核二进制路径与 `/bin/kill` 的 `TERM` / `KILL`，不包含 `ALL` 或 `pkill`。

## 构建与发布

```bash
# 生产打包（内含 npm run build:web：vue-tsc --noEmit && vite build）
npm run build
```

产物位于 `src-tauri/target/release/bundle/` 下对应目录（`nsis/`、`msi/`、`deb/`、`rpm/`、`appimage/` 等）。

* **CI（`.github/workflows/ci.yml`）**：push 到 `main` / 面向 `main` 的 PR 触发，两个 job——Windows 上跑 `cargo fmt --check`、`clippy -D warnings`、`geodata-smoke` 编译、`cargo test --lib`、`cargo test --test profile`、bindings 漂移检查与 `vue-tsc`；Ubuntu 22.04 上单独跑 `clippy` 与 `cargo test --lib`，用于提前暴露只在 Linux 暴露的 cfg/名称解析错误。所有 cargo 步骤之前都会先由 `fetch-mihomo` action 准备 sidecar。
* **Release（`.github/workflows/release.yml`）**：推送 `v*` tag 后，在 Ubuntu 22.04（x86_64）、Windows latest（x86_64）、macOS 15（Apple Silicon，arm64）三平台矩阵上通过 `tauri-action` 打包并发布到 GitHub Releases（含更新器 `latest.json`）；Mihomo sidecar 由 `fetch-mihomo` action 下载并校验 sha256。更新器产物用 minisign 私钥签名，与 macOS 的 Apple 代码签名是两回事——dmg 目前未签名、未公证。

各版本详细变更见 [Releases](https://github.com/zhuyikai2002/flexclash/releases)。

## 开源协议与致谢

本项目基于 [MIT License](./LICENSE) 开源。

* [Mihomo (MetaCubeX)](https://github.com/MetaCubeX/mihomo) — 代理内核
* [Tauri](https://tauri.app/) — 跨平台桌面应用框架
* [Specta](https://github.com/oscartbeaumont/specta) — Rust 到 TypeScript 的类型绑定生成
