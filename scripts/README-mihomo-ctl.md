# mihomo 控制面板

独立于 flexclash 主应用的轻量面板。只依赖 mihomo 的 external-controller
API 与 `mihomo-ctl.sh`，不引入 Tauri、不碰 Rust 侧、零第三方 Python 依赖。

## 快速开始

```bash
# 1. 装免密 sudo（TUN 必需）
./scripts/install-sudoers.sh

# 2. 桌面快捷方式（一键启停）
./scripts/install-desktop-shortcut.sh

# 3. 控制面板（图形界面）
./scripts/install-panel-shortcut.sh
```

之后桌面会有两个东西：

| 快捷方式 | 作用 |
|---|---|
| `mihomo 启停.command` | 双击启停，显示实时输出和错误 |
| `mihomo 控制面板.command` | 双击打开面板（另在 `~/Applications/` 放了 .app 版） |

## 命令行

```bash
./scripts/mihomo-ctl.sh start      # 启动（按需自动提权）
./scripts/mihomo-ctl.sh stop       # 停止
./scripts/mihomo-ctl.sh restart
./scripts/mihomo-ctl.sh status     # 进程/端口/控制器三项状态
./scripts/mihomo-ctl.sh logs 40
./scripts/mihomo-ctl.sh toggle     # running → stop，stopped → start

# 面板
python3 scripts/mihomo-panel.py    # 默认 http://127.0.0.1:17817
```

## 面板功能

- **状态三态**：运行中 / 僵占实例（控制器在线但非本面板启动）/ 已停止
- **实时速率**：下载/上传曲线，60 秒窗口
- **模式切换**：规则 / 全局 / 直连
- **代理组切换**：只列可切换的组（Selector/URLTest/Fallback/LoadBalance）

## 设计取舍

**端口不硬编码。** 控制端口、混合端口从 `config.yaml` 解析。独立运行的
mihomo 与 flexclash 应用内用的是不同端口。硬编码的后果不是"连错端口"，
而是健康检查永远不通 → `start` 干等到超时 → 把一次正常启动误报成失败。

**停止只针对自己启的进程。** PID 文件放 work_dir（非 `/tmp`），停止前用
`ps -o comm=` 确认确实是 mihomo。**不按进程名 `pkill`**——本机就有一个
Homebrew 装的 mihomo 常驻，按名字清扫会误杀无关实例。

**不弹密码框。** 内核需root（TUN 必需，macOS 无 file capabilities），
所有提权走 `sudo -n`：规则已装则直接跑，没装则立刻失败并打印修复命令。

**判断成功看 stderr 文本，不看 exit code。** sudoers 没匹配时 sudo 报
`a password is required`，与"权限不足"共享非零退出码。

**每次外部调用都有界。** HTTP 有 timeout，前端轮询用 `setInterval`，
启停请求期间禁用按钮（否则连点三次会起三个进程）。

## 环境变量

| 变量 | 默认 | 说明 |
|---|---|---|
| `MIHOMO_CONFIG` | `~/.config/mihomo/config.yaml` | 配置文件 |
| `MIHOMO_WORK_DIR` | `~/.config/mihomo` | PID / 日志位置 |
| `MIHOMO_PANEL_PORT` | `17817` | 面板端口 |

## 排错

```bash
./scripts/verify-sudoers.sh        # 六项验证，含代码与 sudoers 的漂移检查
./scripts/mihomo-ctl.sh status
./scripts/mihomo-ctl.sh logs 40
```

**面板打不开**：确认 `curl --noproxy '*' http://127.0.0.1:17817/api/state` 通。
本机有代理时 `curl` 会被代理接管返回 502，但浏览器直连通常没问题。

**端口被占**：换 `MIHOMO_PANEL_PORT=17818`。

**TUN 起不来**：`sudoers` 没装或路径不匹配，跑 `verify-sudoers.sh` 看第 5 项。