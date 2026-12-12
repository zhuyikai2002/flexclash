# macOS 移植进度总结

**项目**：flexclash（zhuyikai2002/flexclash）v0.6.4
**分支**：`feat/macos-system-proxy`
**日期**：2026-10-19（状态更新于 2026-12-04）
**环境**：macOS 26.2 (build 25C56) · arm64 · Rust 1.99.1 · Node 22.19.0

---

## 状态更新（2026-12-04）

本文写于提交之前。后续进展：

| 项 | 状态 |
|---|---|
| 代码提交 | 全部完成，分支上共 **11 个 commit**（`main..HEAD`），工作区干净 |
| 静态检查 | fmt 干净 · clippy `--all-targets` 0 error 0 warning · `cargo test --lib` **200 passed** |
| **Liquid Glass** | **✅ 已实测生效** —— 启动日志输出 `liquid glass applied (native macOS 26+)` |
| `npm run dev` | **✅ 全链路跑通** —— Vite 就绪 → Rust 编译 → 应用启动 → 内核 v1.19.32 起来（9091 响应） |
| 配置键名 | 修正：`bundle.macOS` 必须是驼峰（`macos` 只是 serde 别名，CLI 的 JSON Schema 校验只认规范名） |
| 环境 | cargo 已写入 `~/.zprofile`（rustup env 脚本），登录 shell 可用 |
| sudoers | 已安装 5 条免密规则（`pkill` 规则已移除，改为按 work_dir 精确击杀） |
| 桌面快捷方式 | `mihomo 启停.command` 与 `mihomo 控制面板.command` 均已生成 |
| **菜单栏图标** | **✅ 已接入** —— 模板图（实心/空心双态）、左键弹菜单、Quit 直连退出；启动日志 `[startup] tray installed`，新增 4 个图标产物单测 |

**仍待实机验证**：TUN 启停 + utun 创建/清理 · 系统代理实机切换 ·
Liquid Glass 的视觉观感（逻辑已生效，样式仍需肉眼确认）。

**发布侧缺口**：`release.yml` 的矩阵只有 ubuntu-22.04 与 windows-latest，
**没有 macOS runner**，因此 GitHub Releases 目前不产出 macOS 产物。
README 的平台徽章已相应修正（此前误含 macOS）。

---

## 一句话结论（写于 2026-10-19）

macOS 端从「三个入口全部返回 not implemented」到**系统代理、TUN 免密启停、
打包链路、原生 Liquid Glass、独立控制面板**全部打通，静态检查与单测全绿；
剩余工作集中在**必须真机操作**的验证项（GUI 启停、utun 实测）与**需要人工决策**的收尾项（提交拆分）。

---

## 已完成工作

### 1. 系统代理（已提交 `9cc4baf`）

macOS 原先三个入口（enable / disable / query）全部走 `unsupported` 分支。现已通过
`networksetup` 真实接入 SystemConfiguration。

实现要点（`src-tauri/src/proxy/unix.rs`）：

| 要点 | 说明 |
|---|---|
| 按网络服务枚举 | 代理状态**按服务存**，不是全局单键 |
| 定位生效服务 | `-listnetworkserviceorder` 的顺序 ≠ 实际生效顺序，需用 `route -n get default` 拿默认路由接口反查 |
| 显式启用 | `-setwebproxy` 不自动启用，必须补发 `-set*proxystate` |
| 快照还原 | disable 时还原上一次的 server/port，而非硬编码清零——避免覆盖其他代理软件配置 |
| 有界执行 | 全部走 `core::proc::run_with_timeout`（`networksetup` 会在 configd 忙时阻塞数秒） |

改动规模：3 文件 / +820 −41。

### 2. 工程环境与磁盘治理（已提交 `d24ebdd` `dc94da6`）

本机原本没有 Rust，已装 rustup + stable 1.99.1。mihomo 内核 v1.19.32 的
darwin-arm64 资产就位（`externalBin` 按目标三元组追加后缀，Intel Mac 对应
`x86_64-apple-darwin`）。

磁盘从**仅剩 696 MiB** 恢复到 **41 GiB 可用**：

- 项目迁至外置盘 `/Volumes/Untitled/flexclash`（2TB，**Case-sensitive APFS**——
  大小写敏感对 Rust/Node 工具链是必需的）
- 清出原神 24G 容器残留（账号数据已独立备份到 `/Volumes/Untitled/_backup/`）
- 清理可重建缓存约 10G（go-build 6.8G / JetBrains 索引 2.5G / target/debug 5.0G）

迁移脚本在实跑中暴露两个 bug（均已修复）：`"$VAR紧跟中文"` 会被 bash 当成变量名
的一部分；macOS 自带 **openrsync 2.6.9 不支持 `--info=progress2`**，
只探测 rsync 存在不够，必须探测能力并回退。

### 3. TUN 免密链路（已装并验证）

macOS 无 Linux 的 file capabilities，mihomo 必须真正以 root 运行。GUI 无法渲染
安全密码框，因此代码走 `sudo -n`，并配了限定单一二进制的免密规则。

**过程中发现一个会导致 TUN 关不掉的缺陷**：`sudo -n mihomo` 会 exec 掉 sudo 自身，
所以子进程是 **root 拥有**的；原代码 `graceful_stop` 里的 `kill -TERM` / `pkill`
以普通用户身份执行必然 EPERM，内核会持续占用 9091/7897。修法是新增
`run_privileged()` 作为两平台提权模型的**唯一**分叉点（macOS 前缀 `sudo -n`，
Linux 直跑），并把停止路径全部改走它。

已安装 6 条规则（`/etc/sudoers.d/flexclash`，0440 root:wheel）：
内核三路径 · `kill -TERM/-KILL` · `pkill -9 -f mihomo`。全部绑定具体命令，不含 `ALL`。

**用户实跑验证通过**：内核免密执行成功（Mihomo Meta v1.19.32 darwin arm64 with go1.26.8）。

### 4. 打包链路（待提交）

`tauri.conf.json` 补 `bundle.macos`（dmg 段、`minimumSystemVersion`）、
category/描述/copyright、`bundle.icon` 加入 `icons/icon.icns`
（由 `app-icon.svg` → 10 尺寸 iconset → `iconutil` 生成）。

踩坑：`dmg.minimumWindowSize` 当前 tauri-build 不识别，报 `unknown field`。
**写 Tauri 配置前先查 `tauri-utils/src/config.rs` 的 struct 定义，不要凭记忆。**

### 5. Finder 打开目录（待提交）

`commands/profile.rs` 两个 stub 换成真实实现：macOS `open` / `open -R`，
Linux `xdg-open`。新增 `safe_arg()` 只接受**存在的单个文件**并先 canonicalize——
防的不是引号而是**参数注入**（`Command` 不过 shell，路径若以 `-` 开头或指向目录
就不该到达 opener）。全部走 `run_with_timeout`。

### 6. Liquid Glass（待提交）

**技术栈不需要改。** flexclash 前端本就是完整的 CSS glassmorphism
（`--glass-*` token、`html/body` 已 transparent、窗口已 `transparent: true`），
缺的只是原生背板，接入成本极低。

三个与直觉相反的查证结论：

1. **包名没变，只有版本升了。** GitHub dev 分支把 package 改名为
   `tauri-plugin-vibrancy`，但**发布到 crates.io 时仍叫 `window-vibrancy`**，
   版本 0.8.1。照 dev 分支的 Cargo.toml 写会直接 `cargo add` 失败。
2. **原 `window-vibrancy = "0.5"` 根本产不出玻璃**，且是**死依赖**（全项目零调用）。
   0.6.0 的 `src/` 里搜 `glass` 一个 token 都没有。
3. **`apply_liquid_glass` 签名有两层。** lib.rs 层收 `impl HasWindowHandle`，
   **库内部自己从 RawWindowHandle 提取 NSView**——直接传 `&window` 即可，
   本 crate 连 `objc2-app-kit` 都不需要。且该层带 `#[cfg(target_os="macos")]`，
   非 macOS 上函数根本不存在，门控只能用 `#[cfg]` 属性做在函数上。

选 `NSGlassEffectViewStyle::Sidebar` 而非 Clear（侧边栏才是导航层），
`radius(0.0)` 跟随系统窗口圆角（macOS 27 又改了形状，硬编码必然失配）。
`GlassStatus` 四态，**任何情况都不 panic、不阻断启动**，且 `UnsupportedVersion`
的措辞刻意区别于失败——macOS 15 用户每次启动都会看到它，不能读得像崩溃。

### 7. 独立控制面板（待提交）

`scripts/mihomo-panel.py` + `panel.html/css/js`：纯标准库 HTTP 服务，
**零第三方依赖**——面板要能 `python3 mihomo-panel.py` 直接跑，少一个装不上的依赖
就少一类排查成本。启停委托给 `mihomo-ctl.sh`，不重复实现进程管理
（否则两份提权逻辑迟早不一致）。

功能：状态三态（运行中/僵占实例/已停止）· 60 秒速率曲线 · 模式切换 · 代理组切换
（只列 Selector/URLTest/Fallback/LoadBalance）。

### 8. 一键启停脚本与桌面快捷方式（待提交）

`mihomo-ctl.sh`（start/stop/restart/status/logs/toggle）：

- **PID 文件放 work_dir 而非 `/tmp`**，停止前 `ps -o comm=` 确认确实是 mihomo
- **不按进程名 pkill**——本机有个 Homebrew 装的 mihomo 常驻，按名字清扫会误杀
- 提权判定看 `ps -o user=`，是 root 才走 `sudo -n`

桌面已生成 `mihomo 启停.command` 与 `mihomo 控制面板.command`，
另在 `~/Applications/` 放了 .app 版。

### 9. macOS 菜单栏图标（本次涉及）

`tray.rs` 原本只在 Windows 编译，macOS 上 `install()` 是空实现。现在两端共用
同一套菜单与事件逻辑，差异点收敛成三处：

| 维度 | Windows | macOS |
|---|---|---|
| 图标 | 彩色 PNG 32px（霓虹猫 / 石墨猫） | **模板图** 64px（实心 / 空心） |
| 应用图标 | `set_icon` | `set_icon_with_as_template`（一次调用，避免闪烁） |
| 左键 | 切换窗口显隐 | 打开菜单（`show_menu_on_left_click(true)`） |

- **必须用模板图**：AppKit 只读 alpha 通道再按菜单栏深浅着色，彩色图会被压成
  纯黑剪影。所以 macOS 状态只能靠**形状**区分：连接=实心猫身+挖空眼睛，断开=
  空心轮廓+实心眼睛。两个 SVG 的注释里写明了这一点。
- **眼睛用 `fill-rule="evenodd"` 挖出来**，叠在猫身上画是挖不动的。
- **退出改成直连**：macOS 关掉最后一个窗口不会退出进程（Cocoa 惯例），原来的
  "置 ExitFlag → `window.close()`" 会让清理跑完却留下一个无窗口的进程。现在
  `-- 菜单 Quit` 直接调用新抽出的 `shutdown::perform_exit()` 再 `app.exit(0)`，
  还原代理 → 杀 sidecar 的顺序只写一遍。
- **`--silent` 隐藏窗口挪到平台无关分支**：自启参数在 macOS 上也生效，否则登录
  自启会弹窗。
- 新增 4 个单测锁住图标产物：尺寸（Win 32 / mac 64）、两态位图不同、模板图必须
  纯黑+带透明、以及"实心/空心"的关键像素关系（猫身中心与眼睛的 alpha 互换）。

---

## 验证结果

| 项目 | 结果 |
|---|---|
| `cargo fmt --check` | 干净 |
| `cargo clippy --all-targets` | 0 error · 0 warning |
| `cargo test --lib` | **196 passed**（本次新增 4 个 glass 测试） |
| `cargo test --test profile` | 12 passed |
| `cargo build --lib` | 链接成功（验证 vibrancy 双版本共存无冲突） |
| `npx vue-tsc --noEmit` | 0 error |
| bindings.ts | 零漂移（未触及 IPC 契约） |
| sudoers 免密执行 | **用户实跑确认成功** |
| 面板 6 端点 + 4 类错误处理 | 全部正确 |

---

## 未完成 / 待决策

### 必须人工验证（我做不了）

1. **TUN 实机启停** — 需 sudo 密码，本工具沙箱禁止；`sudo -n -l` 在沙箱内报
   `operation not permitted`，规则本身在（2323B / 0440 / root:wheel，已确认）
2. **utun 设备创建与残留清理** — 停止 TUN 后确认接口消失、路由复原
3. **Liquid Glass 实际视觉效果** — 需 `npm run dev` 肉眼确认壁纸是否真的透出
4. **系统代理实机切换** — networksetup 路径只在代码层验证过
5. **菜单栏图标观感** — 代码路径已验证（启动日志 `[startup] tray installed`，
   模板图已按 AppKit 语义渲染预览），但菜单栏里的实际大小/着色/点击弹菜单
   需要肉眼确认。本工具环境无录屏权限（`screencapture` 报
   `could not create image from display`），System Events 也因辅助功能权限被拒，
   所以这一步无法代为完成。

### 代码层面待改进（已知未做）

1. **macOS 菜单栏图标已实现**（见第 9 节），`install()` 不再是空实现。
   仍未做的是**菜单项本身的能力对齐**：Windows 菜单有代理开关勾选态，
   macOS 上勾选态依赖 `CheckMenuItem`，同样已生效；但 macOS 惯例还应提供
   "跟随系统显示 dock 图标 / 仅菜单栏模式"（`ActivationPolicy::Accessory`），
   这属于产品决策，未擅自加。
2. 浏览器渲染截图未做（agent-browser 需下载 500MB Chromium），改用
   curl 验 DOM 结构 + node 抽纯函数测边界值代替

### 环境侧遗留

- `~/Library/Containers/com.tencent.xinWeChat` **约 23G**（微信数据，未动）
- `/Users/rik/flexclash.migrating-backup` 目录已空（0B），可删

### Git 提交建议

当前 **8 个改动文件 + 11 个新文件**未提交，建议拆三个：

```
feat(macos): 接入 Liquid Glass 原生材质          # Cargo.toml/tauri.conf/glass.rs/lib.rs/mod.rs
fix(macos): TUN 停止路径需经 sudo 提权            # elevate.rs + sudoers 脚本
feat(macos): 补 dmg/icns 打包配置与 Finder 打开目录 # profile.rs + tauri.conf.json 部分
feat(scripts): mihomo 独立启停与控制面板          # scripts/ 全部
```

前两者是修 bug / 加能力，混在一起不好回滚。

---

## 环境风险备忘

- **磁盘曾只剩 696 MiB**，cargo 编译会 `No space left on device`。
  `df` 因 APFS purgeable 统计滞后不可靠，验证清理效果要用 `du` 实测。
- **macOS 自带 openrsync 2.6.9**，功能是 rsync 3.x 的子集，写脚本时别假设
  GNU rsync 的选项都可用。
- **本机有代理**，`curl` 本地服务会被代理接管返回 502，测本地必须加 `--noproxy '*'`。
---

## TUN 起不来的真实原因：本机还装着一个独立 mihomo 守护进程（2026-12-13）

现象：FlexClash 没开，网络却是「mihomo 代理中」；打开 App 后内核是绿的
（`9091` 返回 v1.19.32、`7897` 监听正常），但 TUN 起不来、流量也没变化。

排查结论：这台机器上还有**第二个 mihomo**，与本项目无关：

| 项 | 值 |
|---|---|
| 载体 | `/Library/LaunchDaemons/com.mihomo.daemon.plist`（root，`RunAtLoad` + `KeepAlive`） |
| 程序 | `/opt/homebrew/bin/mihomo` v1.19.19（Homebrew，2026-01-28 安装） |
| 配置 | `-d /Users/rik/.config/mihomo`（`mixed-port: 7890`、`external-controller: 0.0.0.0:9090`） |
| TUN | `tun.enable: true`，`stack: system`，`auto-route: true` → `utun0 = 198.18.0.1`，`1/2/4/8/16/32/64/128` 全部路由指向它 |

它开机即起、被 `KeepAlive` 守住，所以「软件没开也在代理」的是它。
FlexClash 的 TUN 需要同一份 `198.18.0.0/15` 与默认路由，两者不可能共存，
这才是 TUN 失败的原因 —— 内核本身启动是成功的（已实测）。

处理：`scripts/retire-standalone-mihomo.sh`（桌面入口 `停用独立 mihomo.command`）
先备份 plist 到 `~/Library/Application Support/flexclash/retired-daemons/`，
再 `bootout` + `disable` + 删 plist，最后按「精确命令行」清残留进程、逐条删
指向 `198.18.0.1` 的残留路由。**不按进程名全杀、不动 `~/.config/mihomo`、
不改系统 DNS（实测 DNS 仍是 223.5.5.5，该守护进程走 dns-hijack 未改系统设置）**。
回滚命令打印在脚本收尾。

顺带记一条产品缺口（未实现）：FlexClash 目前不会检测「别的 mihomo 占着
198.18.0.1 / utun」，只表现为内核绿、TUN 红。若要根治，可在 TUN 开启前做一次
冲突探测并给出可操作提示。
