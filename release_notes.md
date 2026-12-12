🚀 What's New in v0.6.7

v0.6.6 上线几小时内就被现场打脸：启用 TUN 直接弹「controller port 127.0.0.1:9091 is still in use」。这不是误报，而是**把界面报错修对了之后，底下两个更老的坑露了出来**——它们叠加起来的结果是「**开着 TUN 时应用被杀过一次，TUN 就永久无法再启用**」。

一句话总结：**允许进程被杀，不许状态死锁。**

## 🧟 孤儿提权内核：一个设计上必然会出现的窟窿

TUN 内核必须 UAC 提权启动，而我们拿到的唯一「生杀大权」是 `ShellExecuteExW` 填回来的 `hProcess`。问题是：

- **它活在这个进程的内存里**：进程一死（崩溃、任务管理器结束、更新重启），句柄随之消失；
- **job object 也救不了**：`kill-on-close` 的作业对象无法把 UAC 跨越完整性级别拉起的子进程纳入（`sidecar::start` 里的 job 守卫对提权内核恒为 `false`，日志里那句 `not job-guarded (elevated or unavailable)` 就是它）。

于是提权内核成了孤儿，继续占着 `9091` / `7897`、继续持有 `flexclash-tun` 网卡。而新启动的 FlexClash 是 `asInvoker`：

```
taskkill /IM mihomo*.exe /T /F      ← UIPI 直接拒绝
拒绝访问
```

现场证据（真机）：

```
mihomo.exe  pid=32052  启动 19:35  父进程 30624（已死） ← 孤儿
监听 9091 / 7897 —— 占用者 32052
flexclash.exe pid=8720 启动 20:27  ← 新实例，从未拥有过它
flexclash-tun  Status=Up           ← 它创建的，所以它是提权内核
```

## 🎯 修复一：不再相信 `taskkill` 的退出码

旧代码在镜像名清扫后直接 `Ok(())`，所以日志写着 `Elevated kernel terminated`，而进程**根本没死**——「拒绝访问」和「没有匹配目标」是两件事，退出码却都不足以区分。

现在杀完立刻用 `tasklist` 扫**真实进程表**：仍存活的 `mihomo*.exe` 会被逐个报出 pid，并判定为**失败**，日志写明「higher integrity level — needs administrator rights」。杀不掉就说杀不掉。

## 🛡️ 修复二：卡住时升级一次 UAC，而不是让用户重装系统

清扫没能释放端口时，`clear_stale_kernel` 现在会：

1. 用 `ShellExecuteExW(runas)` 拉起**提权的** `taskkill /IM mihomo*.exe /T /F`（用户点一次「是」）；
2. 再次验证 `9091` 是否真的释放，而不是假设成功；
3. 仍然占用才报错，且文案直接给出可行路径（接受管理员提示 / 以管理员运行一次 / 退出别的 Clash 客户端）。

没有这一步，上面那个孤儿就是一个**只能靠重启电脑**才能解除的死锁。

## 🤫 修复三：开机路径永远不弹 UAC

新增 `clear_stale_kernel_quiet`：启动自愈只**报告**残留（写进内核日志与 `last_error`），把提权留给下一次用户主动点 TUN。

理由很直白：用户双击应用是为了「把网弄回来」，开机第一屏弹一个安全对话框是不可接受的。同理，**第三方 Clash/mihomo 的占用永远只报错、绝不误杀**——判断「是不是自己的内核」只认两条：本进程持有的句柄，或 `flexclash-tun` 网卡存在。

## 📝 其他

- 版本号在 5 处（`package.json` / `package-lock.json` × 2 / `Cargo.toml` / `Cargo.lock` / `tauri.conf.json`）全部对齐 0.6.7。
- 无 IPC 类型变更，`src/bindings.ts` 无需重新生成（CI bindings 漂移检查已通过）。
- `cargo check --lib --tests` 通过，`rustfmt --check` 干净，CI 绿灯。
