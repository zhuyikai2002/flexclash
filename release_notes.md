🛡️ FlexClash v0.7.5

**这一版只做一件事：把空闲时的开销压下去，顺手修掉几处会悄悄失真的数据路径。** 界面的默认观感不变；低配机器想进一步提速，可以在设置里打开新的「低性能模式」。

## 🖥️ 低性能模式：为老核显准备（Surface Pro 4 等）

- 设置 → 常规新增开关，默认关闭，开启后立即生效并持久化。
- 打开后同时做两件事：后端清掉原生窗口材质（Windows 的 Mica / Acrylic，macOS 的 Liquid Glass），前端把 `backdrop-filter` 全部关掉、换成不透明纯色背景，并停用脉动类装饰动画与平滑滚动。
- 只去掉模糊、厚阴影和循环动画，布局、配色与层级关系不变；代理、内核、TUN 与流量记录完全不受影响。

## 🌙 窗口藏起来就不再空转

- 窗口隐藏到托盘、或最小化时，实时速率与内核日志不再向 WebView 推送；内核、代理服务、TUN、告警、托盘与历史采样照常运行。
- 重新显示窗口时会主动补发一次最新状态快照，回来看到的是当前值，而不是藏起来那一刻的旧值。
- 状态快照改为「变化时才广播」，另加低频心跳，空闲时不再每秒产生一次 IPC 唤醒。
- 统计页的历史查询只在切到该页且窗口可见时运行；离开页面即停止，切 1h / 24h / 7d 时迟到的旧响应不会串进新区间。

## 🧯 日志暴发不再拖慢界面

- 内核日志批次先裁剪到界面保留的最后 120 行，再一次性更新列表；此前是逐条格式化后整表截断。
- 超过 4096 行上限时仍丢最旧，但在 stderr 记录被丢弃的行数——被静默截断的日志正是让崩溃无法诊断的原因。
- `runtime.log` 改为缓存句柄写入，并在 5 MB 时轮转为 `runtime.log.old`（保留一代）；「重置应用」会先关闭该句柄再删文件，避免 Windows 上因占用而删除失败。

## 🔗 连接页：不重复请求，也不回退到旧数据

- 连接拉取改为单飞：定时轮询与手动刷新共享同一次请求，不再叠两条 `/connections` 互相抢写。
- 请求带序号，强制刷新会作废在途请求；迟到的旧帧直接丢弃，不会覆盖已经显示的更新帧。
- 全帧去重摘要纳入连接 ID 与速率、状态等展示字段，「总量相同但连接已换了一批」不再被误判为没变化。
- 刷新间隔（1s / 2s / 5s）切换后立即按新档位重启定时器，不再等到重进页面才生效。
- 策略组刷新加了同样的在途合并与序号保护，订阅导入与分组页同时触发时不会用旧树覆盖新树。

## 🔐 控制器调用统一鉴权

- 状态监听与历史采样此前是匿名请求（内核返回 `401`），表现为模式快照不更新、历史图凭空缺段；现在全部复用统一的 Bearer 凭据。
- 所有本机控制器调用共用一个绕过系统代理的 HTTP 客户端，仅按调用语义覆盖单次超时；不再为每次请求重建连接池。

## 🗄️ SQLite 不再占住异步线程

- 历史写入、30 天清理以及历史查询都挪到阻塞线程池执行，慢盘或长查询不会卡住负责内核事件与 WebSocket 的异步工作线程。
- 历史保留期、索引与桶粒度均未改动。
- 退出与「重置应用」会先取消采样任务并等待其真正停止，再删除数据库文件，避免删库瞬间的写入竞态。

## 🧪 CI 与格式

- 修复 Windows 上性能模式命令的泛型类型不匹配（`apply_native_backdrop` 需要具体的 `WebviewWindow`），并补上 Linux 分支未使用参数导致的 `-D warnings` 失败。
- 格式化 `src-tauri/src/commands/updater.rs` 中两处超长函数签名；`cargo fmt --check` 在 CI 上恢复通过。
- Windows（Lint / Clippy / 单测 / 集成测试 / 绑定漂移 / 前端类型检查）与 Linux 两个作业全绿。

## ✅ 验证

- `cargo test --lib` **255 passed**，`cargo test --test profile` **12 passed**，`cargo clippy --all-targets -- -D warnings` 0 告警，`cargo fmt --all -- --check` 无差异。
- `npx vue-tsc --noEmit` 与 `npm run build:web` 通过；`tests/connection-frame.test.mjs`（Node 内置 `node:test`）9 项全过，覆盖连接乱序、摘要碰撞与轮询切档。
- `src/bindings.ts` 与 Rust 命令签名一致，无漂移。

---

**English summary**

Low-performance mode (opaque window, no native material and no CSS blur, no looping decorations) for old integrated GPUs; UI-only traffic/log events are gated on window visibility with a fresh snapshot on re-show; the stats tab owns its own history polling; log batches are trimmed before formatting and `runtime.log` rotates at 5 MB; connections polling is single-flight and version-guarded; every controller call now shares one authenticated, proxy-free client; SQLite writes and history queries run on blocking threads; Windows/Linux CI is green again.
