🚀 What's New in v0.6.6

v0.6.5 修的是「更新装不上」。v0.6.6 修的是**两个每天都在发生、但一直被误判成「网络坏了」的问题**：开机就没网，以及 TUN 明明显示已启用、终端却完全不生效。

一句话总结：**开机不能让用户先断网，TUN 开关不能说谎。**

## 🔌 开机断网：一个「没人回收」的注册表值（首要根因）

`ProxyEnable = 1` + `ProxyServer = 127.0.0.1:7897` 是**持久化**状态。只有正常关闭窗口时 `core::shutdown` 会把它还原，而**注销 / 关机 / 重启根本不发 `CloseRequested`**——进程被直接终止：

```
ProxyEnable : 1
ProxyServer : 127.0.0.1:7897     ← 没人监听这个端口
```

于是下一次开机，所有 WinINET 程序（Edge、Chrome、Steam、Outlook…）都指向一个死端口 → **整机断网**。而用户手动打开 FlexClash 时，界面如实读取注册表，于是显示「代理是开着的」——看起来像是应用自己偷偷开了代理，其实是上一个会话的残骸。

- 新增 `core::selfheal`：**开机自愈**。启动第一步（早于前端任何一次读取）判断「`ProxyEnable=1` + 回环地址 + 该端口确实没人监听」，三条同时成立才判定为残留并关闭；**非回环地址（公司代理 / 局域网）绝不触碰**。
- **退出路径全部收口**：`RunEvent::Exit` / `ExitRequested` / 窗口关闭 / **`WM_ENDSESSION` 子类化**（注销、关机最后一次机会）/ panic 钩子，统一走 `release_on_exit`。Release 构建是 `panic = "abort"`，不会 unwinding，所以 panic 钩子是唯一还能执行的代码。
- 判断「是否残留」用的是一个非阻塞 TCP 连接：**活的端口 → 保留你的设置；死的回环端口 → 判定为残骸**，不会误关正在使用的代理。

## 🕳️ TUN「显示已启用，终端却不生效」：三个连成一条的坑

### 1. 非提权内核启动时还带着 `tun:` 块

崩溃 / 强杀 / 提前回滚失败之后，`config.yaml` 里可能残留 `tun: enable: true`。而普通 sidecar 是 `asInvoker` 启动的，只有提权的 TUN 内核才能创建 WinTun 设备：

```
level=error msg="Start TUN listening error: configure tun interface: Access is denied."
```

内核照常服务 7897，但 **TUN 根本没建起来**——走系统代理的程序正常，终端 / WSL / 游戏这些不吃 WinINET 的程序全部直连。现在在**所有非 TUN 启动路径的唯一收口**（`sidecar::start`）里，拉起进程前检测并剥离残留 `tun:` 块，并把这件事写进内核日志。

### 2. 健康探测认错了进程

TUN 启用后靠 `GET /version` 判断「内核健康」，但 **9091 上任何 mihomo 都会答 200**：上一个会话残留的提权内核、刚被杀还没死透的 sidecar、甚至另一个 Clash 客户端。于是新内核抢不到端口直接退出，探测却读到了旧进程的回应 → **界面显示「已启用」，实际没有任何流量被接管**。

- 启动前先**回收端口**：只有能证明是「自己的」内核（本进程持有的进程句柄，或 `flexclash-tun` 网卡存在）才动手；不认识的占用者只报错、**绝不误杀第三方代理**。
- 健康之后再加两道校验：**我们 spawn 的子进程是否还活着** + **Wintun 网卡与 `0.0.0.0/1` / `128.0.0.0/1` 分流路由是否真的出现**（3 秒内轮询）。缺失时不再假装成功，而是给出可执行的告警。

### 3. 清理逻辑本身是错的，而且会误伤活着的隧道

- `netsh interface delete interface` **这个子命令不存在**（Windows 11 实测 `找不到下列命令`），旧代码一直在调用它，失败还被静默吞掉——所以残留网卡从来没被清过。现在改为 `netsh interface set interface <name> admin=disable`（实测 `exit=0`）；禁用后的 Wintun 不承载任何流量，下次开 TUN 会复用同名设备。
- 关闭 TUN 时，`TerminateProcess` 返回并不代表监听 socket 已经释放。现在**等端口真正释放**再清扫，避免 `route print` 扫不到 → 分流路由残留 → 关掉 TUN 反而断网。
- 清扫增加硬保护：**只要还有内核在服务 9091，就不拆网卡和路由**——否则「修复」本身就是断网原因。
- 改接口状态需要管理员，而应用是 `asInvoker`：失败现在如实上报（`needs admin?`），不再假装清理成功。

## 📝 其他

- 版本号在 5 处（`package.json` / `package-lock.json` × 2 / `Cargo.toml` / `Cargo.lock` / `tauri.conf.json`）全部对齐 0.6.6。
- 新增模块 `src-tauri/src/core/selfheal.rs`（开机自愈 + 统一退出释放 + 端口存活探测）。
- `cargo check --lib --tests` 通过，`rustfmt --check` 干净；新增单测覆盖回环代理识别与 `tun_block_enabled`。
