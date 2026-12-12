🚀 What's New in v0.7.0

这是 FlexClash 的**首个 macOS 版本**，面向 macOS 26（Tahoe）。Windows / Linux 的代码路径未改动，行为与 v0.6.8 一致。

底子是 v0.6.8：本版把它之后的提交（macOS 移植，含上游 v0.6.5–v0.6.8 的同步）一并发布，并补上了 macOS 的打包与发布链路。

## ⚠️ macOS 是「可用但未签名」的首次发布

三件事请先知道，再决定要不要装：

1. **最低 macOS 26**。`minimumSystemVersion` 从 11.0 提到 26.0 —— Liquid Glass 的硬要求，不是可选。
2. **没有 Apple 签名，也没有公证**。dmg 只在构建机上能双击直接打开；换一台 Mac 会被 Gatekeeper 拦住，需要右键「打开」，或
   ```
   xattr -d com.apple.quarantine /Applications/FlexClash.app
   ```
3. **只出 Apple Silicon（arm64）**，Intel Mac 本次没有产物。

另外用了 AppKit 私有 API（Liquid Glass 需要），所以**不能上架 Mac App Store**，只能直分发。

## 🍎 Liquid Glass 只用在导航层

vibrancy 走 `window-vibrancy 0.8.1` 的 `apply_liquid_glass`，但**只作用于侧边栏**，主内容区保持不透明 —— 玻璃是导航层的材质，不是内容背景。启动日志会打印 `[startup] liquid glass applied (native macOS 26+)`。

## ⌘ 菜单栏状态项用「形状」表达状态

macOS 菜单栏只读模板图的 **alpha 通道**，再按菜单栏深浅重新着色 —— 彩色的连接/断开图标会被压成同一个纯黑剪影。所以状态改成形状区分：

| 状态 | 图标 |
|---|---|
| 已连接（系统代理或 TUN 开） | 实心猫身，眼睛用 `fill-rule="evenodd"` 挖空 |
| 直连 | 空心轮廓，实心眼睛 |

同时修了两个只在 macOS 上才会犯的错：Quit 不再依赖 `window.close()`（macOS 关掉最后一个窗口进程不会退出，会留下一个没有窗口的幽灵），改为走统一的退出清理再 `app.exit(0)`；`--silent` 隐藏窗口移出 Windows 分支，登录自启不再弹窗。

## 🌐 系统代理与 TUN

- **系统代理**走 `networksetup`，HTTP / HTTPS / SOCKS 三族都能读写；切换前快照原值，退出时按快照还原，不会覆盖你原有的代理配置。
- **TUN** 需要 root，走 `sudo -n` 免密规则（`scripts/install-sudoers.sh` 安装，规则只绑定内核与 `/bin/kill` 的具体路径，不含 `ALL`）。没有权限时**直接失败**，不会静默降级成「看起来开了其实没开」。
- 僵占内核的清扫**不再按进程名 kill**，改为读 PID 文件 → 用 `lsof` 确认该进程确实持有本应用的 work_dir → 只杀这一个 pid。按名字清扫会误伤本机上任何其他 mihomo。

## 🧰 附带的独立工具

`scripts/` 下有一套与主应用解耦的备用控制路径，零依赖：

- `mihomo-ctl.sh` —— start / stop / restart / status / logs / toggle，端口全部从 `config.yaml` 解析，不硬编码
- `mihomo-panel.py` + `panel.html` —— 单文件控制面板（状态、模式、代理组、规则、连接、流量）
- `install-desktop-shortcut.sh` / `install-panel-shortcut.sh` —— 生成桌面入口
- `retire-standalone-mihomo.sh` —— 本机若另装了一个开机自启的 mihomo（root LaunchDaemon 且开着 TUN），它会占住 `198.18.0.0/15` 与默认路由，FlexClash 的 TUN 永远起不来。这个脚本可回滚地停用并卸载它

⚠️ 主应用运行期间请使用应用内的开关；`mihomo-ctl.sh` 是独立实例的备用工具，两者同时管理同一个内核会互相抢端口。

## 🐞 本版顺带修掉的

- `tray.rs` 的图标测试辅助函数只在 macOS 有调用点，Windows 目标下成了死代码 —— 之前本地 clippy 一直是干净的，因为本地就是 macOS。这类缺口现在由 CI 的 Windows runner 兜住。
- `src/bindings.ts` 生成物与 `profile.rs` 的文档注释不同步，触发 bindings drift。
- 透明代理与开机自启两张卡片在 macOS 上还在说 Windows 的事（Wintun、UAC、注册表路径），已按平台分支。
- `scripts/sudoers/flexclash` 模板里写死了开发机的绝对路径，改为安装时解析（triple 问 `rustc`，路径取 `pwd -P` / `pwd -L` 两种形态）。

## 📝 其他

- 版本号在 5 处（`package.json` / `package-lock.json` × 2 / `Cargo.toml` / `Cargo.lock` / `tauri.conf.json`）全部对齐 0.7.0。
- `src-tauri/icons/icon.icns` 从 `.gitignore` 移出并入库 —— CI 干净检出后没有它，macOS 打包会直接报找不到图标。
- 发布矩阵新增 `macos-14`（`aarch64-apple-darwin`），sidecar 拉取动作新增 darwin 资产与其 sha256。
- CI（`windows-latest`）全绿：rustfmt / clippy `-D warnings` / 单测 / 集成测试 / bindings drift / 前端 type-check。

## 🧪 还没验证的部分

macOS 的 **TUN 实机启停（utun 创建与清理）**、**系统代理实机切换**、**菜单栏图标观感** 都还没有在真机上走完一轮 —— 需要管理员口令，且当前环境无录屏权限。代码路径与打包链路已验证，功能验收请以实际使用为准；发现问题直接提 issue。
