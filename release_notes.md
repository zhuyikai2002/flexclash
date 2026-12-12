🚀 What's New in v0.6.8

v0.6.7 上线几分钟后就被真机打出两条新证据：**安装器装不上**（`Error opening file for writing`），以及**TUN 明明在跑流量，界面却报「没有检测到分流路由」**。前者的根因还是那个孤儿提权内核（它锁着要覆盖的 `mihomo.exe`），后者的根因则是**我们认错了 mihomo 在 Windows 上的真实路由形态**。

一句话总结：**别猜，去问操作系统。**

## 📦 安装器装不上：内核锁着它要覆盖的文件

你在安装 0.6.7 时遇到的是这个：

```
Error opening file for writing:
C:\Users\Administrator\AppData\Local\FlexClash\mihomo.exe
```

`hard_cleanup` 已经做过一次 `taskkill /IM mihomo*.exe /T /F`，但对**提权内核**而言这次清扫会被 UIPI 拒绝——于是进程继续持有 `mihomo.exe` 的文件映射，NSIS 无法覆盖，setup 直接卡在那个对话框上。

`install_update` 现在在交出控制权之前多一道闸：

1. 用 `tasklist` 扫**真实进程表**确认没有 `mihomo*.exe` 存活（不信 `taskkill` 的退出码，原因见 v0.6.7）；
2. 还有存活 → **弹一次 UAC** 提权清理并复验；
3. 仍然存活 → **在拉起安装器之前中止**，并把内核复活（`revive_sidecar`），文案直接说清「退出 FlexClash → 管理员终端 kill mihomo.exe → 重试」。

宁可报错，也不给用户一个半装到锁文件上的安装器。

## 🧭 TUN 红条误报：mihomo 装的不是「分流路由对」

真机路由表（TUN 正在工作、终端 `curl` 直连返回 204）：

```
          0.0.0.0          0.0.0.0      192.168.0.1     192.168.0.19     25   ← 物理
          0.0.0.0          0.0.0.0       198.18.0.2       198.18.0.1      0   ← TUN
```

**根本没有** `0.0.0.0/1` + `128.0.0.0/1`。v0.6.6 的健康检查只认那一对，于是对一条正在跑流量的隧道喊「没检测到分流路由」。更严重的连带问题：**清扫逻辑也只认那一对**——崩溃后残留的 `0.0.0.0/0 → 198.18.0.2` 永远清不掉，默认路由一直指向一个死掉的 Wintun 网卡，这就是又一个「开机断网」的独立成因。

修法有三层：

- **两种形态都认**：`0.0.0.0/1 + 128.0.0.0/1` 对，或 `0.0.0.0/0` 经 TUN。
- **删除必须精确**：`route delete 0.0.0.0 mask 0.0.0.0` 单独用会删掉**所有**默认路由（包括物理那条，等于立刻断网），所以按 `目标 + 掩码 + 网关` 三要素删除；`/0` 形态的网关再用严格白名单（仅 `198.18.` / `198.19.` / `169.254.`），`10.*`、`192.168.*` 是真实 LAN 网关，永不匹配。
- **健康检测直接问操作系统**：`GetBestInterface(1.1.1.1)` 取 ifIndex，与 `flexclash-tun` 的 ifIndex 比对——不再猜路由形状，也顺带能识别出「被 VPN / 第二张网卡抢走默认路由」这种真实失效。适配器 ifIndex 从 `netsh interface ipv4 show interfaces` 的 `Idx` 列取（`route print` 的 Interface List 显示的是适配器**描述** `Meta Tunnel`，不是我们配置的名字，所以那条路走不通）。

现场验证：

```
netsh interface ipv4 show interfaces   →   15  ...  flexclash-tun
Find-NetRoute 1.1.1.1                  →   InterfaceIndex 15 (flexclash-tun)
parse_auto_route_rows(真实路由表)       →   选中 1 条: 0.0.0.0 0.0.0.0 198.18.0.2
```

## 📝 其他

- 版本号在 5 处（`package.json` / `package-lock.json` × 2 / `Cargo.toml` / `Cargo.lock` / `tauri.conf.json`）全部对齐 0.6.8。
- 新增 Windows 依赖特性 `Win32_NetworkManagement_IpHelper`（`GetBestInterface`）。
- 新增单测：真实 `route print` 快照（含 `Meta Tunnel` 接口行）必须只选中 TUN 默认路由，且物理 `/0` 与 LAN 网关永不被选中。
- 无 IPC 类型变更，`src/bindings.ts` 无需重新生成。`cargo check --lib --tests` 通过，`rustfmt --check` 干净，CI 绿灯。
