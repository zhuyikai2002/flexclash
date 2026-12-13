🔧 FlexClash v0.7.2

**补丁版本：功能与 v0.7.1 完全一致。** 改的是「TUN 起不来时能不能自己说清原因」，外加把 CI 的一笔技术债清掉。没有新功能，不需要为它改变使用习惯。

## 🩺 macOS：TUN 失败时先诊断，而不是让你照抄一条过时命令

v0.7.1 里，TUN 启动失败只有一句话：「请授权免密 sudo」。这句话在三种完全不同的故障下都会出现，而其中两种照做也没用：

- **规则是旧的**。`/etc/sudoers.d/` 里的路径是逐字匹配的，仓库或 `.app` 一挪位置，规则就全部失效。本机就踩过：规则还写着 `/Volumes/Untitled/...`，而仓库早已搬到 `/Users/rik/Projects/flexclash`。
- **规则在，但被别的规则挡了**。`/etc/sudoers` 里一条更早的拒绝、或者文件权限不是 `0440 root:wheel`，都会让正确的规则不生效。
- **规则没问题，是内核自己起不来**。

现在失败时会先跑一次真实探针，再按结论给不同的处置建议：

```
sudo -n <内核绝对路径> -v      # 而不是 sudo -l
```

用 `sudo -l` 当探针是错的：它本身是需要认证的伪命令，只装了「按命令」的 NOPASSWD 规则时照样回 `a password is required`，会把一条好规则判成缺失。探的是真正要执行的那条命令，结论才对得上。

顺带修的两处：

- 旧提示只让你写内核那一行规则，漏了 `/bin/kill` 的两条 —— 照着做会得到**能连上、关不掉**：停止时要向 root 身份的内核发信号，又回去要密码。
- 一条 `format!` 里的连续空格被压平，渲染出来是一段巨大的空隙，已经修正。

## 🛠 `install-sudoers.sh --render`

渲染结果取决于「以谁的身份执行」和「当前 checkout 在哪」，而写入 `/etc/sudoers.d` 需要 root。这两件事原先绑在一个交互式脚本里，于是 GUI 授权、CI 比对、跨机器审计都没有入口，只能手抄规则 —— 而手抄正是路径漂移的来源。

现在可以只渲染、不落盘：

```
./scripts/install-sudoers.sh --render /tmp/flexclash.sudoers   # 只渲染 + visudo -c
./scripts/install-sudoers.sh                                   # 安装
./scripts/install-sudoers.sh --check                           # 只校验现有规则
```

## 📖 README 补 macOS 章节

之前对 macOS 只字未提免密规则，也没说内核二进制在 macOS 上该叫什么名字。按文档走的人在开 TUN 时必然撞上 `a password is required`。现在补了内核二进制名与 sha256、免密规则的安装三步（`--check` / 安装 / 验证），以及 `aarch64.dmg` 的首次打开方式。

## ⚙️ CI：Actions 升到当前大版本

`checkout` / `setup-node` 原先停在 v4，GitHub 已把 Node 20 标为弃用，每轮 CI 都在日志顶部抛一条 annotation。现已升到 v7（`upload-artifact` 同步），annotation 消失。

更关键的是 `tauri-apps/tauri-action` 从 v0 升到 v1，它把 `includeUpdaterJson` 改名成了 `uploadUpdaterJson`。这类未知输入是被**静默忽略**的 —— 拼错不会报错、步骤依旧绿，结果是发布出一个完全没有 `latest.json` 的 Release，用户端轮询 404 之后再也收不到更新。已在工作流注释里写明这个症状，防止后续回退。

v1 会带来两处**预期内**的资产形态变化，不是回归：

| | v0.7.1 | v0.7.2 起 |
|---|---|---|
| macOS 更新包 | `FlexClash_aarch64.app.tar.gz` | `FlexClash_0.7.2_aarch64.app.tar.gz` |
| `latest.json` 的 URL | browser download URL | github.com 下载地址 |

两者在清单内部都是自洽的，更新链路不受影响，只是 Release 页上的文件名看起来不同。

## 🧪 验证

- `cargo fmt` 干净、`cargo clippy --all-targets -D warnings` 0 告警、`cargo test --lib` **212 passed**。新增的 2 个用例锁住诊断语义（陈旧路径不得判成「已覆盖」、路径必须整 token 相等而非子串），并做过对照实验：把判定改回恒为「已覆盖」时用例确实失败。
- `actionlint v1.7.12` 对全部工作流 0 问题；CI 在 Windows 与 Linux 两个作业上全绿。
- 本机实测（重新渲染规则后）：`sudo -n <内核> -v` 返回 `Mihomo Meta v1.19.32 darwin arm64`；`sudo -n /bin/kill -TERM` 正常返回；`sudo -n /usr/bin/pkill` 被拒 —— 危险的通配杀死规则已从规则集中移除。

## ⚠️ 仍然存在的情况

- macOS 包**未签名、未公证**，且最低要求 macOS 26（Tahoe），仅 Apple Silicon。换一台 Mac 首次打开需右键「打开」，或 `xattr -d com.apple.quarantine /Applications/FlexClash.app`。
- macOS 的 TUN 依赖一份**一次性安装的免密规则**，路径逐字匹配：仓库或 `.app` 挪位置之后必须重跑 `./scripts/install-sudoers.sh`，不要手改路径。
- Windows 与 Linux 的行为与 v0.7.1 一致。
