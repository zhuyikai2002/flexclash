🔧 FlexClash v0.7.3

**补丁版本：没有新功能，也没有需要改变使用习惯的地方。** 这一版清掉了前端依赖里的死重量，并把 macOS 上每秒一次的系统代理查询降到 5 秒一次——后台常驻时少掉的那部分进程创建，是这次最实际的收益。

## 🧹 前端依赖清理

- 删除 `axios`、`ws`、`@types/ws`：三者在本仓库已经没有任何引用，只剩注释里还提到旧名字。
- 删除 5 个前端从未导入的 `@tauri-apps/plugin-*` npm 包（autostart / fs / http / process / shell）。对应的 Rust 插件仍在，sidecar 与自动启动继续由后端使用，不受影响。
- `vue-i18n` 从 `devDependencies` 移到 `dependencies`。它从第一天起就是运行时依赖，只是以前被放在了错误的分组里。
- 安装包的内容与功能不变，变的是一份更诚实的依赖清单。

## ⚙️ 后台开销

- macOS 的系统代理状态原先每秒查询一次，每次要跑 `networksetup -listnetworkserviceorder`、`route -n get default` 和 `networksetup -getwebproxy`。现在改为每 5 秒一次，并放进阻塞线程池执行，不再占用 async 运行时的工作线程。
- 外部手动改动系统代理后，界面上的开关最多延迟约 5 秒才反映；应用内点击切换仍然即时。这是刻意的取舍：1 Hz 的进程创建对常驻客户端来说太贵了。
- 流量采样器的 `/traffic` 地址不再硬编码 `127.0.0.1:9091`，改为复用控制器地址常量，端口只保留一个来源。
- 数据泵的 `watch` 去掉了对 computed 数组的 `deep` 遍历——依赖变化本来就会产生新数组，引用比较已经足够。

## 🧪 验证

- `vue-tsc --noEmit` 0 error，`vite build` 成功（465.59 kB / gzip 148.21 kB）。
- `cargo clippy --all-targets -- -D warnings` 0 告警，`cargo test --lib` **212 passed**。
- Windows 与 Linux 两个 CI 作业全绿。
