🚀 What's New in v0.6.5

v0.6.4 让 TUN 关得掉、进程杀得死。v0.6.5 修的是**另一个把用户坑得更隐蔽的方向**：应用内「检查更新」在包管理器安装的版本上注定失败，而且失败时顺手把内核杀了——用户看到的却不是更新报错，而是**整个代理瘫掉、DNS 解析全部失败**。

一句话总结：**装不上就直说装不上，别再顺手拆掉用户正在用的网络。**

## 🔒 包管理器安装不再尝试自我替换（首要根因）

从 Arch（`flexclash-bin`）、Debian（`.deb`）、Fedora（`.rpm`）安装的用户，可执行文件位于 `/usr/bin/flexclash`，**属主是 root**。而应用内更新器下载的是 AppImage（约 104 MB），并试图用 `Update::install` **直接覆盖那个 root 拥有的文件**：

```
install failed: Permission denied (os error 13)
```

这不是用户操作错误，而是**「包管理器安装」与「应用内自更新」天生互斥**——文件所有权在系统，不在应用。

- 新增 `UpdateMode`（`selfUpdate` / `systemManaged`），由 AppImage 运行时导出的 `APPIMAGE` 环境变量判定——这是**唯一**「应用自己拥有该可执行文件」的布局。
- 新增 `update_mode` 命令暴露给前端；**Windows 恒为 `selfUpdate`**（NSIS/MSI 装进用户目录，应用本就拥有它），因此 Windows 行为完全不变。
- 设置页与更新弹窗在 `systemManaged` 下**不再给出注定失败的按钮**，改为直接展示升级路径（`yay -Syu flexclash-bin`），并说明「请通过包管理器升级后重启」。
- 冷启动的「发现新版本」提示对这类安装**不再弹出**——它只会引导用户走进死路。

## 💀 安装失败不再连坐内核（危害更大的连带 bug）

这是本版真正要紧的一条。`install_update` 的执行顺序是：

```
1. 关闭系统代理
2. 停止 sidecar        ← mihomo 被杀
3. hard_cleanup()      ← pkill -9
4. update.install()    ← 在这里失败
```

**第 4 步失败后没有任何回滚**。日志证据：`[sidecar] mihomo exited (code=None, signal=Some(9))`。于是：内核没了 → 7897/9091 无监听 → 所有 DNS 与代理请求失败 → 用户以为是 DNS 配置坏了，去改 DNS 配置（**这完全不解决问题**）。

- 现在 `systemManaged` 的拒绝发生在**第 1 步之前**，内核完全不受影响，并丢弃已下载的字节以杜绝重试重蹈覆辙。
- 即便在合法自更新路径上仍可能失败（磁盘满、只读文件系统），现在会调用 `revive_sidecar()` 用**当前二进制**把内核拉回来——新版本本就没写到磁盘，恢复旧版正是期望行为。
- 错误文案从裸的 `Permission denied` 改为明确指引：*这个版本由系统包管理器安装，无法自我更新，请通过它升级（例如 `yay -Syu flexclash-bin`）后重启 FlexClash*。

## 🔪 `hard_cleanup` 不再误杀系统上的同名服务

Linux/macOS 的兜底清理用的是：

```bash
pkill -9 -f mihomo
```

这个模式匹配**任何命令行里含 mihomo 的进程**。若用户同时跑着一个独立管理的系统服务（典型如 `/usr/local/bin/mihomo -d /etc/mihomo`，systemd 托管、占着 7890/9090），FlexClash 退出时会**把它一并 SIGKILL**——用户的流量在不知情的情况下换了守护进程，且该服务不会自动重启。

现在收窄为 `-f /com.flexclash.app/mihomo`：sidecar 恒以 `-d <app data>/mihomo` 启动，锚定该路径片段即可精确命中自己的进程。同时保留 v0.6.4 引入的 `run_with_timeout` 有界预算，不会让清理阶段卡住关闭流程。

## 🧹 顺带修掉一个会红的 CI 检查

`route_guard.rs` 里的 `use std::time::Duration` 只被 `#[cfg(target_os = "windows")]` 的 `SWEEP_TIMEOUT` 使用，非 Windows 构建即成为未使用导入，在 `clippy -D warnings` 下直接失败。已加条件编译。

## 📝 其他

- 版本号在 5 处（`package.json` / `package-lock.json` × 2 / `Cargo.toml` / `Cargo.lock` / `tauri.conf.json`）全部对齐 0.6.5。
- 新增中英文文案：`updater.system_managed` / `updater.system_managed_hint` / `updater.system_managed_cmd`。
- 全部既有测试通过（186 + 12 + 4），`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`vue-tsc` 均干净。
