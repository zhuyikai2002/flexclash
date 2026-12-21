<div align="center">

# FlexClash

### 轻盈的 Mihomo 代理客户端 — 基于 Tauri 2 + Vue 3

[![Tauri](https://img.shields.io/badge/Tauri-2.x-FFC131?logo=tauri&logoColor=white)](https://tauri.app/)
[![Vue 3](https://img.shields.io/badge/Vue-3.5-4FC08D?logo=vuedotjs&logoColor=white)](https://vuejs.org/)
[![Rust](https://img.shields.io/badge/Rust-1.78%2B-DEA584?logo=rust&logoColor=black)](https://www.rust-lang.org/)
[![TypeScript](https://img.shields.io/badge/TypeScript-5.6-3178C6?logo=typescript&logoColor=white)](https://www.typescriptlang.org/)
[![Specta](https://img.shields.io/badge/IPC-Specta%20Type--Safe-blueviolet)](https://github.com/oscartbeaumont/specta)
[![CI](https://img.shields.io/github/actions/workflow/status/zhuyikai2002/flexclash/ci.yml?branch=main&label=CI&logo=githubactions&logoColor=white)](https://github.com/zhuyikai2002/flexclash/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/zhuyikai2002/flexclash?include_prereleases&label=release)](https://github.com/zhuyikai2002/flexclash/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-0078D4?logo=windows&logoColor=white)](#平台支持)
[![Version](https://img.shields.io/badge/release-v0.7.4-success)](https://github.com/zhuyikai2002/flexclash/releases)

<strong>Web 前端打包 ~100 KB gzip · 待机 CPU 趋近 0% · 编译期类型强契约 · 0 警告 0 类型错误</strong>

[核心特性](#核心特性) · [架构拓扑](#架构拓扑) · [快速开始](#快速开始) · [构建发布](#构建发布) · [贡献与协议](#贡献与协议)

</div>

---

## 项目定位

**FlexClash** 是一款面向 **Windows 10/11 与 Linux** 桌面端的高性能、现代化 Mihomo (Clash Meta) 图形代理客户端。

不同于传统 Electron 客户端动辄 200 MB+ 的内存占用与后台高频轮询消耗，FlexClash 基于 **Tauri 2.0 (Rust + 系统 WebView)** 架构，主进程仅 8 MB，安装包仅约 15.8 MB。前端不仅拥有精致的深色 Fluent / Mica 玻璃质感，更实现了 **Rust 统一门面（控制面 + 数据面）+ Specta 端到端类型契约 + 后台单向状态快照广播**——内核的 REST 请求与 WebSocket 推送流均不出 Rust，使应用在后台驻留时的 CPU 占用与内存开销降至冰点。

### 为什么选择 FlexClash？

| 痛点 | 传统方案 | FlexClash (v0.6.8) |
|------|----------|-------------------|
| 资源常驻 | Electron 内存 ≥ 300 MB，后台易 OOM | Tauri 架构，待机内存低，CPU 趋近 0.0% |
| 系统代理 | 单一系统绑定，切换易断网 | WinINET / GNOME gsettings 双平台原子切换 |
| 通信与稳定性 | 前端散落 fetch 轮询，接口变动易白屏 | Rust 门面兜底 + Specta 编译期绝对类型安全 |
| 状态同步 | 前台高频轮询，状态时序错乱横跳 | Rust 后台 1s 下发 `AppStateSnapshot`，内核推送流节流后类型化事件直达 |
| 流式数据 | 渲染进程自建 WebSocket，重连与积压全靠前端 | Rust 独占 `/traffic`・`/logs`，合并/攒批 + 退避重连，前端零 socket |
| TUN 透明代理 | 配置复杂、需手敲路由 | Windows Wintun + UAC / Linux 细粒度 Capabilities，双内核严格串行调度 |
| 视觉体验 | 通用灰底或生硬网页感 | Windows 11 原生 Mica / Linux 深色极简 Fluent 玻璃 |

---

## 界面预览

FlexClash 采用现代深色 Fluent 玻璃设计语言，所有面板共享自研 `--glass-*` 暗色毛玻璃设计令牌（12–20px 高斯模糊 + 饱和度增强，深色/浅色双套）：

| 区域 | 视觉重点 |
|------|----------|
| **顶栏** | 品牌渐变图标 · Running 状态脉动点 · 胶囊导航（Dashboard / Proxies / Connections / Profiles / Stats）· 实时计数与模式切换 |
| **仪表盘** | 三状态卡片（内核状态 / 控制端口 / API 连通性）· 三开关卡（系统代理 / 开机自启 / TUN）· 实时流量（上下行速率）· 折叠内核日志 |
| **策略组** | 策略组与底层节点树级展示 · 节点延迟药丸染色 · 切换防抖与乐观状态同步 · 配置保护机制 |
| **连接页** | 虚拟列表 · 60 fps 滚动 · 速率聚合 · 关键字/策略过滤 · 断开连接模态 |
| **统计页** | 原生 Canvas DPR-aware 波形图（1h / 24h / 7d）· 零第三方重型图表库依赖 |

---

## 核心特性

### 🎨 现代桌面融合
- **Windows 11 Mica / Win10 Acrylic** 毛玻璃原生背景（`window-vibrancy`）
- **自研 `--glass-*` 暗色毛玻璃设计令牌**：12–20px 高斯模糊 + 饱和度增强，深色/浅色令牌双套；长列表节点行（`.glass-row`）不叠加独立 blur，兼顾对比度与渲染性能
- **双语界面**：简体中文 + English 实时切换，选择持久化
- **单实例唤醒**：Single Instance 强制单进程，重复启动自动聚焦既有窗口；桌面项 `StartupNotify=false` 彻底消除窗口二次呼出时的鼠标转圈等待
- **无感自愈**：内核异常退出诊断、持久化 `runtime.log` 记录与用户自定义配置防冲刷保护

### 🛡️ 双模式与跨平台接管
- **Windows 平台**：WinINET 32/64 位注册表双写，覆盖 UWP / Win32 / 控制台应用
- **Linux 平台**：原生对接 GNOME `gsettings` 代理控制协议，避免侵入性改动
- **生产级 TUN 虚拟网卡接管**：
  - Linux：基于 Capabilities（`cap_net_admin,cap_net_bind_service=+ep`）细粒度赋权，告别整机 `sudo` 启动风险；自动处理策略路由（`ip rule` + `auto-route`/`auto-redirect`）与 fake-ip DNS
  - Windows：原生集成 Wintun 驱动与 UAC 提权，NSIS 安装器预清理僵尸 sidecar
- **双内核生命周期调度**：常规 Sidecar 与提权 TUN 内核严格串行——TUN 期间任何 `sidecar::start` 都被统一守卫（`owns_ports`）在命令层 / supervisor / 进程拉起最深处三重拒绝，杜绝 Linux `<defunct>` 僵尸进程与 9091/7897 端口抢占
- **提权内核真回收（v 修复）**：Windows 侧经 `ShellExecuteExW` + `SEE_MASK_NOCLOSEPROCESS` 取得内核进程句柄，以 `TerminateProcess` 跨完整性级别终结，彻底修复 UAC 提权进程回收死锁——此前 `taskkill` 会被 UIPI 拒绝、镜像名 `mihomo.exe` 又匹配不到 `mihomo-x86_64-pc-windows-msvc.exe`，导致内核占住端口不退、Sidecar 重启后立即崩溃
- **TUN 切换全链路有界超时（v0.6.4 修复）**：所有阻塞式外部调用（`taskkill` / `pkill` / `route` / `netsh` / `mihomo -v`）统一收口至带超时、且读管道超时不阻塞的进程执行器；状态锁降级为 RAII 令牌、阻塞体移出异步运行时，彻底修复 Linux TUN 无超时挂死与由此引发的界面整体无响应
- **更新器不再自毁（v0.6.5 修复）**：应用内更新器此前无条件尝试覆盖 `/usr/bin/flexclash`——而该文件属 root，包管理器（pacman/dpkg/rpm）安装的用户必然失败；更糟的是它**先杀内核再装**，失败后不回滚，一次更新报错直接放大成整机 DNS 瘫痪。现在按 `APPIMAGE` 环境变量区分安装方式，包管理器安装改为展示升级指引而非必然失败的按钮，失败路径亦会复活内核
- **开机不再断网（v0.6.6 修复）**：`ProxyEnable=1` 是持久化状态，而注销 / 关机 / 重启不发 `CloseRequested`，上一个会话的残骸让下次开机所有 WinINET 程序指向一个死端口——表现为「开机就没网，打开应用却发现代理是开着的」。现在启动第一步即**自愈**（`ProxyEnable=1` + 回环地址 + 端口无人监听三条同时成立才清理，非回环代理绝不触碰），并把退出释放扩到 `RunEvent::Exit(ed)` / `WM_ENDSESSION` / panic 钩子
- **TUN 开关不再说谎（v0.6.6 修复）**：9091 上任何 mihomo 都能答 `/version`，于是残留内核 / 没死透的 sidecar 都能冒充「新内核健康」；再叠加非提权内核带着残留 `tun:` 块启动（`configure tun interface: Access is denied`），结果就是**界面显示已启用、终端却完全不走代理**。现在启动前回收端口（只回收能证明是自己的内核），健康后再校验子进程存活与 Wintun 网卡 + 分流路由是否真的存在
- **提权内核不再能把自己锁死（v0.6.7 修复）**：TUN 内核由 UAC 拉起，**job object 无法覆盖它**，`hProcess` 又随应用进程一起消失——应用崩溃/被结束后它就成孤儿，继续占着 9091/7897，而 `asInvoker` 的 `taskkill` 会被 UIPI 拒绝。现在清扫结果**以真实进程表验证**（不再相信 `taskkill` 退出码），失败则升级一次 UAC 兜底（开机路径永不弹），彻底终止「开着 TUN 被杀过一次就永久无法再启用 TUN」的死锁
- **TUN 状态以操作系统为准（v0.6.8 修复）**：mihomo 在 Windows 上装的是**一条完整默认路由**（`0.0.0.0/0` via `198.18.0.2`，metric 0），而不是 `0.0.0.0/1` + `128.0.0.0/1` 那一对。只认后者既会误报「没检测到分流路由」，也会让崩溃后的残留默认路由永远清不掉。现在两种形态都认（`/0` 形态用严格网关白名单，按 `目标+掩码+网关` 精确删除），健康检测则直接问系统 `GetBestInterface`，与 `flexclash-tun` 的 ifIndex 比对
- **装更新不再撞锁文件（v0.6.8 修复）**：残留提权内核持有 `%LOCALAPPDATA%\FlexClash\mihomo.exe` 的文件映射，安装器会直接报 `Error opening file for writing` 并卡住。`install_update` 现在在拉起安装器前实测进程表、失败则弹一次 UAC 兜底，仍清理不掉就中止并复活内核，而不是让安装器半装
- **默认端口独立**：采用混合代理端口 `7897`、REST 控制端口 `9091`，避免与常见客户端默认端口（7890/9090）产生冲突

### ⚡ 工业级坚固架构
- **Rust 统一门面（控制面 + 数据面）**：前端零直连——REST 指令与内核 `/traffic`、`/logs` WebSocket 推送流全部收口至 Rust 层
- **Specta 强类型契约**：Rust 结构体与事件自动生成 `src/bindings.ts`，命令参数与事件载荷双双编译期校验，杜绝运行时未定义与空指针崩溃
- **内核版本动态读取**：当前 Mihomo 内核为 **v1.19.32**（版本与 sha256 统一 pin 在 `fetch-mihomo` composite action）；界面上的版本号由 `mihomo -v` 实读二进制得出，前端不再持有任何版本字面量，内核升级后无需改前端即不会说谎
- **单向推模式状态流**：Rust 每秒广播 `AppStateSnapshot`（内核健康 / 系统代理 / 出站模式），实时速率则由内核 `/traffic` 流合并后推送，前端彻底告别 `setInterval` 与自建 WebSocket
- **内建流式 QoS**：traffic 最新值合并（1s 仅推 1 次）、logs 有界批量打包（500ms / 4096 行上限），订阅永久挂起不丢连接、不涨内存

### 🔄 运维与健壮性
- **应用内自动更新**：集成 tauri-plugin-updater，一键检查版本、显示 Release Notes、静默下载与自动重启安装（启用自签名更新通道）
- **TUN 无感静默提权**：`ShellExecuteExW`(SW_HIDE) + 全子进程 `CREATE_NO_WINDOW`，彻底消除 CMD 黑框闪烁
- **配置防冲刷保护**：用户订阅配置永不被冷启动默认值覆盖，节点完整留存
- **崩溃取证落盘**：`runtime.log` 持久化 + sidecar 退出码追踪，长期挂机可诊断

---

## 架构拓扑

```mermaid
graph TB
    subgraph Frontend["Vue 3 Frontend (WebView)"]
        UI[Components & Views<br/>Dashboard / Proxies / Connections]
        Stores[Pinia Stores<br/>appstate / proxies / kernel / connections]
        Bindings[Typed Bindings Client<br/>src/bindings.ts]
        UI --> Stores
        Stores --> Bindings
    end

    subgraph Backend["Rust Core — Control & Data Plane (Tauri 2)"]
        Commands[Specta Tauri Commands<br/>12+ Facade Handlers]
        Watcher[State Watcher Loop<br/>1s AppStateSnapshot Broadcast]
        Ingest[Kernel Ingest Supervisor<br/>tokio-tungstenite 节流 & 攒批]
        Sidecar[Kernel Supervisor<br/>mihomo 进程守护 & 日志落盘]
        Proxy[System Proxy Manager<br/>Windows WinINET / Linux gsettings]
        Tun[TUN Manager<br/>Wintun / Linux Capabilities]
    end

    subgraph Kernel["Mihomo Core (Isolated Process)"]
        REST[REST API :9091]
        WS[WebSocket /traffic · /logs]
        TUN_IF[TUN Interface]
    end

    Bindings -->|Typed IPC Invoke| Commands
    Watcher -.->|app-state-sync| Stores
    Ingest -.->|TrafficPayload · LogBatch| Stores
    Commands -->|reqwest Client| REST
    Commands --> Sidecar
    Commands --> Proxy
    Commands --> Tun
    Ingest -->|WS 订阅| WS
    Sidecar -->|Process Supervision| Kernel
```

> 注：Rust 独占内核数据面。`/traffic` 与 `/logs` 的 WebSocket 由 `core::ingest` 单一监督任务读取，**节流**（traffic 每 1s 仅保留最新瞬时值，丢弃中间帧）与**攒批**（logs 每 500ms 打包一次，有界 4096 行）后，经 `TrafficPayload` / `LogBatch` 类型化事件推入前端；内核重启或断连时按 500ms → 10s 指数退避自动重连，内核停止即 `abort` 孤儿任务。渲染进程已不再打开任何原生 `WebSocket`。

> 双内核生命周期：TUN 开启期间（`Enabling | On`）所有拉起常规 Sidecar 的企图被统一守卫（`owns_ports`）拒绝。提权内核在 Windows 经进程句柄 + `TerminateProcess`、在 Linux 经 SIGTERM→SIGKILL 时钟 escalation 回收，杜绝 `<defunct>` 僵尸与 9091/7897 端口抢占；每一次状态迁移都会打出 `[TUN_LIFECYCLE]` 日志，复用内核日志通道直达前端。

---

## 技术栈

### 前端库

| 库 | 版本 | 用途 |
|----|------|------|
| Vue | 3.5 | 组合式 API + `<script setup>` |
| Vite | 5.4 | 极速构建与 HMR |
| TypeScript | 5.6 | 严格模式编译校验 |
| Pinia | 2.3 | 单向状态存储与快照投影 |
| Tailwind CSS | 3.4 | 原子化设计系统 |
| @tanstack/vue-virtual | 3.10 | 活跃连接虚拟列表（60 fps） |
| @tauri-apps/api | 2.x | 原生窗口与 IPC 通信 |

### 后端 (Rust)

| Crate | 版本 | 用途 |
|-------|------|------|
| tauri | 2.x | 主进程框架与跨平台抽象 |
| specta / tauri-specta | 2.0.0-rc | 编译期 TypeScript 类型契约自动生成 |
| reqwest | 0.12 (rustls) | Mihomo 控制面统一请求与超时保护 |
| tokio | 1.x | 异步任务调度、状态广播心跳与数据面节流 tick |
| tokio-tungstenite | 0.26 | 内核 `/traffic`・`/logs` WebSocket 数据面接管 |
| rusqlite | 0.31 | 本地流量历史持久化 |
| winreg / windows | 0.52 / 0.58 | Windows 注册表与提权控制 |

---

## 平台支持

| 平台 | 状态 | 系统代理方案 | 备注 |
|------|------|--------------|------|
| Windows 11 | ✅ 完整支持 | WinINET / 注册表原子操作 | 支持原生 Mica 背景 + Wintun |
| Windows 10 | ✅ 完整支持 | WinINET / 注册表原子操作 | 支持 Acrylic 背景 + Wintun |
| Linux (GNOME / WSL2 / Arch) | ✅ 完整支持 | gsettings 原生控制 | 平台条件编译，0 Error 构建；Arch/EndeavourOS 提供 PKGBUILD 一键安装 |
| macOS 26 (Apple Silicon) | ⚠️ 预览版（未签名） | networksetup 三族读写 + 快照还原 | 原生 Liquid Glass + 菜单栏模板图图标；TUN 走 `sudo -n` 免密规则。dmg 未做 Apple 签名与公证，首次打开需右键「打开」或 `xattr -d com.apple.quarantine`；仅 arm64 |

---

## 快速开始

### 运行环境

- Node.js >= 20（LTS，CI 实测）
- Rust >= 1.78（stable）
- **Linux 构建依赖**：`libwebkit2gtk-4.1-dev`、`libappindicator3-dev`、`librsvg2-dev`、`patchelf`、`libssl-dev`（Arch 系：`webkit2gtk-4.1`、`libappindicator-gtk3`、`librsvg`、`openssl`）
- **Mihomo Core**：当前 pin 为 **v1.19.32**。将对应平台的二进制放置于 `src-tauri/binaries/`（`bundle.externalBin` 依此命名解析，缺失会导致构建失败）：
  - Windows: `mihomo-x86_64-pc-windows-msvc.exe`（取自 `mihomo-windows-amd64-compatible-v1.19.32.zip` 内的 exe）
  - Linux: `mihomo-x86_64-unknown-linux-gnu`（取自 `mihomo-linux-amd64-v1.19.32.gz` 解压后的二进制，需 `chmod +x`）
  - macOS (Apple Silicon): `mihomo-aarch64-apple-darwin`（取自 `mihomo-darwin-arm64-v1.19.32.gz` 解压后的二进制，需 `chmod +x`；sha256 `94a386ec0149…`，与 CI 中 pin 的值一致）

  升级内核时只需改 `.github/actions/fetch-mihomo/action.yml` 里的 `version` 与两个 `sha256`（版本与摘要刻意 pin 在同一文件），前端显示的版本号会随之自动更新。

### 本地开发

```bash
# 1. 安装依赖
npm install

# 2. 启动开发模式（前端 Vite + 后端 Tauri 热重载）
npm run tauri dev
```

### macOS：TUN 需要一次性安装免密规则

macOS 没有 Linux 的 file capabilities（`setcap`），内核每次开启 TUN 都必须**真正以
root 运行**；而 GUI 应用无法渲染安全的密码输入框，所以代码统一走 `sudo -n`：要么
已经免密、要么立即失败，绝不挂起等密码。

规则由模板渲染，路径是**逐字匹配**的——仓库或 `.app` 挪过位置后旧规则立刻失效，
表现为开启 TUN 时报 `a password is required`。所以改路径只能重跑脚本，不要手改：

```bash
./scripts/install-sudoers.sh --check   # 先预览将要写入的规则并过一遍 visudo -c
./scripts/install-sudoers.sh           # 正式安装（需输入一次密码）
./scripts/verify-sudoers.sh            # 复核：规则存在 / 语法 / kill 免密 / 内核免密
```

规则只放行「内核二进制（开发态实际路径、软链接路径、`.app` 内 sidecar）+ `/bin/kill`
的 TERM/KILL」，不含 `ALL`，也不含 `pkill`。缺了 `kill` 两条会得到「能开不能关」：
停止时要向 root 内核发信号。

### 代码检查

```bash
# 前端类型检查
npx vue-tsc --noEmit

# 后端编译检查
cd src-tauri && cargo check
```

---

## 下载与安装

### GitHub Actions 多平台产物（v0.6.3 起）

推送 `v*` tag 自动触发 `.github/workflows/release.yml` 矩阵构建，经 `tauri-action` 自动发布到 [Releases](https://github.com/zhuyikai2002/flexclash/releases)：

| 平台 | 产物 |
|------|------|
| Windows | `FlexClash_<ver>_x64-setup.exe`（NSIS 安装包）、`FlexClash_<ver>_x64_en-US.msi` |
| Linux | `FlexClash_<ver>_amd64.deb`、`FlexClash_<ver>_amd64.AppImage` |
| macOS (Apple Silicon) | `FlexClash_<ver>_aarch64.dmg`（未签名、未公证；首次打开需右键「打开」，或 `xattr -d com.apple.quarantine /Applications/FlexClash.app`） |

### Arch / EndeavourOS 一键安装

```bash
git clone https://github.com/zhuyikai2002/flexclash.git
cd flexclash/packaging/arch
makepkg -si
```

`packaging/arch/PKGBUILD`（`flexclash-bin`）会从 GitHub Release 下载并解包 `.deb` 载荷（二进制落位于 `/usr/bin/flexclash`，内核 `/usr/bin/mihomo`）；`flexclash.install` 的 `post_install` / `post_upgrade` 已内置 `setcap cap_net_admin,cap_net_bind_service=+ep /usr/bin/mihomo`，**安装即享免密码启用 TUN**。桌面项统一为小写 `flexclash.desktop`（`StartupNotify=false`），不会出现重复启动项。

---

## 发版历史

按时间顺序（GitHub Releases）：

| 版本 | 日期 | 主题 |
|------|------|------|
| [v0.1.0](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.1.0) | 2026-09-08 | The Genesis Release：集成 Mihomo 内核、全静默后台、告别黑窗口与孤儿进程 |
| [v0.2.0](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.2.0) | 2026-09-08 | Core IPC & Platform Architecture：Rust 统一门面（12+ API）+ Specta 类型契约 |
| [v0.2.1](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.2.1) | 2026-09-08 | Silent TUN、自动更新通道、韧性加固 |
| [v0.2.2](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.2.2) | 2026-09-11 | 纯静默 TUN 架构：`CREATE_NO_WINDOW` + `SW_HIDE`，消除提权黑框 |
| [v0.2.3](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.2.3) | 2026-09-11 | 内核守护：Windows Job Object（`KILL_ON_JOB_CLOSE`）兜底子进程回收 |
| [v0.2.4](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.2.4) | 2026-09-12 | 回归修复：TUN 无法转发流量 + 「重置应用」清理不彻底 |
| [v0.2.5](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.2.5) | 2026-09-13 | TUN 进阶开关落地（严格路由 / DNS 劫持）+ DNS 泄漏修复 |
| [v0.3.0](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.3.0) | 2026-09-16 | 迭代版本（详见完整变更） |
| [v0.4.0](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.4.0) | 2026-09-16 | Geo 库自动保鲜 + 数据面下沉 Rust + 万级节点列表（19 commits / 88 files / +6610 −1603） |
| [v0.6.0](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.6.0) | 2026-09-17 | 自动死链清理 + 内核彻底可控（12 commits / 61 files / +5734 −475，含 v0.5.x 升级体验） |
| [v0.6.1](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.6.1) | 2026-09-17 | 交互与视觉打磨（滚动 / 点击 / 动画） |
| [v0.6.2](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.6.2) | 2026-09-19 | 核心体验与 Bugfix 专场 |
| [v0.6.3](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.6.3) | 2026-09-21 | 多平台产物：`deb` / `rpm` / `AppImage` + NSIS `exe` / `msi` |
| [v0.6.4](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.6.4) | 2026-10-10 | 根因清理：TUN 关闭卡死连根拔起，内核升级至 Mihomo v1.19.32，界面版本号改由二进制回答 |
| [v0.6.5](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.6.5) | 2026-12-05 | 更新器不再自毁：包管理器安装拒绝自我替换、失败后复活内核、兜底清理不再误杀同名服务 |
| [v0.6.6](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.6.6) | 2026-12-12 | 开机自愈：不再留下一个没人监听的系统代理；TUN 不再「显示已启用却终端不生效」（端口回收 + 子进程存活 + 网卡/路由实证校验），清扫改用真实存在的 `netsh` 子命令 |
| [v0.6.7](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.6.7) | 2026-12-12 | 解除 TUN 死锁：孤儿提权内核不再既杀不掉又谎报已杀——杀完实测进程表，失败则升级一次 UAC 兜底（开机永不弹） |
| [v0.6.8](https://github.com/zhuyikai2002/flexclash/releases/tag/v0.6.8) | 2026-12-12 | 别再猜：TUN 状态改为问系统（`GetBestInterface`），同时修正 mihomo 在 Windows 上用的默认路由形态与精确清扫；装更新前清理锁住 `mihomo.exe` 的残留内核 |

节奏上的三条观察：

- **09-08 → 09-13 六天七版**：v0.1 → v0.2.5，集中焊死「桌面壳 ↔ 内核」之间的缝隙（静默提权、进程守护、TUN 转发、DNS 泄漏）。
- **09-16 → 09-17 一天两个大版本**：v0.3 → v0.4 → v0.6，重心从「能用」转向「工程边界」：Geo 自动更新、数据面下沉 Rust、编译期类型强校验。
- **09-19 → 10-10 三版全是修**：v0.6.2 纯 bugfix、v0.6.4 把 v0.6.3 的「按住症状」改成「拔掉根因」。
- **10-10 → 12-05 修的是「修复路径本身」**：v0.6.5 修应用内更新器——它在包管理器安装的版本上注定失败，且失败时连坐杀掉内核，把一次更新报错放大成整机 DNS 瘫痪。
- **12-05 → 12-12 修的是「状态残留」**：v0.6.6 处理两类跨进程生命周期残留——注册表里的系统代理开关、文件里的 `tun:` 块。共同点：它们都活过了进程，于是用户看到的是「应用自己开了代理」和「TUN 开着却不生效」。
- **同日晚间三版收口**：v0.6.4 让清理真的能跑，v0.6.6 让状态不再游离于进程之外，v0.6.7 则接受一个事实——**进程总会死，所以任何「只能靠持有句柄才能回收」的资源都必须有提权兜底**。
- **v0.6.8 是「少猜」版**：前三个版本里，看门狗依据的假设自己错了两次——`netsh` 子命令不存在、路由形态认错。于是判定改用操作系统的答案（进程表 / `GetBestInterface`），而不再靠模式匹配去推断现实。

## 构建发布

```bash
# 全量生产打包（Linux: deb / rpm / AppImage；Windows: NSIS / MSI）
npm run tauri build
```

### 产物参考 (v0.6.8)

- Windows NSIS 安装包：`src-tauri/target/release/bundle/nsis/FlexClash_0.6.8_x64-setup.exe`
- Windows MSI 企业包：`src-tauri/target/release/bundle/msi/FlexClash_0.6.8_x64_en-US.msi`
- Linux Debian 包：`src-tauri/target/release/bundle/deb/FlexClash_0.6.8_amd64.deb`
- Linux AppImage：`src-tauri/target/release/bundle/appimage/FlexClash_0.6.8_amd64.AppImage`

> CI 门禁（`.github/workflows/ci.yml`，push/PR）：`cargo fmt`、`clippy -D warnings`、Rust 单测、bindings 漂移检查、`vue-tsc`。发布（`.github/workflows/release.yml`，`v*` tag）：Ubuntu-22.04 / Windows-latest 矩阵 + `tauri-action` 自动打包上传，含更新器 `latest.json`；Mihomo sidecar 由 `fetch-mihomo` composite action 按平台下载并做 sha256 校验。

---

## 贡献与协议

本项目基于 **MIT License** 开源。

- [Mihomo (MetaCubeX)](https://github.com/MetaCubeX/mihomo) — 强大的核心网络代理引擎
- [Tauri](https://tauri.app/) — 轻量级、高安全性的跨平台应用框架
- [Specta](https://github.com/oscartbeaumont/specta) — 优雅的 Rust-to-TypeScript 类型桥梁

Made with 🦀 Rust + 💚 Vue 3
