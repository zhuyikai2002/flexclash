🚀 What's New in v0.7.1

**v0.7.1 是补发版本：内容与 v0.7.0 相同，修好了 Linux 构建，并补齐了 Linux 产物。** v0.7.0 发布时 Ubuntu 那一行在编译阶段失败，所以那次只有 Windows 与 macOS 的包。用 Linux 的话请直接取这一版。

## 🐧 为什么 0.7.0 的 Linux 包缺失

托盘在 v0.7.0 从「只有 Windows 编译」扩到「Windows + macOS」，`is_active` / `icon_for` 加了平台条件编译，但唯一调用它们的 `install_impl` 漏了同样的条件。macOS 与 Windows 都能解析到，Linux 上这两个函数根本不存在：

```
error[E0425]: cannot find function `is_active` in this scope
error[E0425]: cannot find function `icon_for` in this scope
```

这是**名字解析错误，不是 lint**，所以模块顶部的 `allow(dead_code)` 与 clippy 的 `-D warnings` 都拦不住。CI 也一直没发现，因为 `ci.yml` 只有一个 `windows-latest` 作业 —— Linux 只在发布时编译，而发布一旦开始就已经是公开的了。

修法有两层：

1. 给 `install_impl` 与托盘那组运行时函数（菜单事件、图标事件、显示/隐藏窗口、两个状态订阅）补上与调用点一致的条件编译；`proxy/unix.rs` 的测试模块整体收口到 macOS（里面每个用例本来就已经是 macOS 专属）。
2. **`ci.yml` 新增 `linux` 作业**（`ubuntu-22.04`）：装 TK/AppIndicator/RSVG 头文件、拉 Linux sidecar、`cargo clippy --all-targets -D warnings` + `cargo test --lib`。今后这类「只在非 Windows 平台才编不过」的问题会在 PR 阶段暴露，而不是在下次发版。

## 🍎 macOS（与 v0.7.0 相同）

首个 macOS 版本，面向 macOS 26（Tahoe）：

- **Liquid Glass** 只作用于侧边栏导航层，主内容区保持不透明（`window-vibrancy 0.8.1` 的 `apply_liquid_glass`）。
- **菜单栏状态项**用模板图，状态靠形状区分而非颜色：已连接 = 实心猫身 + 挖空眼睛，直连 = 空心轮廓 + 实心眼睛（AppKit 只读 alpha，彩色图会被压成同一个剪影）。
- **系统代理**走 `networksetup`，HTTP/HTTPS/SOCKS 三族读写，切换前快照原值、退出时还原。
- **TUN** 走 `sudo -n` 免密规则，无权限时直接失败而不是静默降级；僵占内核按 work_dir 精确定位后击杀，不再按进程名清扫。
- Quit 不再依赖 `window.close()`（macOS 关最后一个窗口不退出进程），改走统一退出清理 + `app.exit(0)`。

### macOS 的三个限制

1. **最低 macOS 26** —— Liquid Glass 的硬要求。
2. **未签名、未公证** —— dmg 只在构建机上能直接双击打开；换一台 Mac 需右键「打开」，或
   ```
   xattr -d com.apple.quarantine /Applications/FlexClash.app
   ```
3. **仅 Apple Silicon（arm64）**；用了 AppKit 私有 API，不能上架 Mac App Store。

## 📝 其他

- 版本号在 5 处（`package.json` / `package-lock.json` × 2 / `Cargo.toml` / `Cargo.lock` / `tauri.conf.json`）全部对齐 0.7.1。
- 发布矩阵的 macOS 行用 `macos-15`：`macos-14` 镜像已被 GitHub 于 2026-11-02 退役，写它的作业会在排队阶段就被取消。
- 新增 `macOS bundle check` 工作流（手动触发、不创建 Release），在打 tag 前验证 sidecar 拉取、打包与 dmg 产物。
- `src-tauri/icons/icon.icns` 入库（原先被 `.gitignore` 挡着，CI 干净检出会缺图标导致 macOS 打包失败）。
- Windows 与 Linux 的功能行为与 v0.6.8 一致。

## 🧪 还没验证的部分

macOS 的 **TUN 实机启停（utun 创建与清理）**、**系统代理实机切换**、**菜单栏图标观感** 尚未在真机上走完一轮 —— 需要管理员口令，且当前环境无录屏权限。代码路径与打包链路已验证，功能验收请以实际使用为准。
