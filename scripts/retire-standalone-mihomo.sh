#!/usr/bin/env bash
# ============================================================================
# retire-standalone-mihomo.sh — 停用并卸载本机独立的 mihomo 系统守护进程
#
#   ./scripts/retire-standalone-mihomo.sh --dry-run   # 只打印将执行的命令
#   ./scripts/retire-standalone-mihomo.sh             # 真正执行（会要密码）
#
# 为什么要这一步
# --------------
# 开发机上曾用 Homebrew 的 mihomo 配合 /Library/LaunchDaemons/com.mihomo.daemon.plist
# 做过系统级代理。该守护进程以 root 运行、KeepAlive + RunAtLoad 常驻，并且
# 配置里 tun.enable=true（198.18.0.1 + auto-route，把默认路由整段指向 utun0）。
#
# FlexClash 的 TUN 需要同一份 198.18.0.0/15 网段、同一组默认路由，两者不可能
# 共存。表现出来就是：「FlexClash 没开，网络却仍是 mihomo 代理着」（那是守护
# 进程），「打开 FlexClash 内核是绿的，但 TUN 起不来、流量也没变化」（路由被
# 守护进程握着）。
#
# 本脚本只做四件事，全部可回滚
# ----------------------------
#   1. 运行时状态与 plist 备份到
#      ~/Library/Application Support/flexclash/retired-daemons/
#   2. bootout + disable 该 LaunchDaemon
#   3. 删除 /Library/LaunchDaemons/com.mihomo.daemon.plist
#   4. 若还有残留进程或 198.18.0.1 路由，按「精确命令行匹配」清理
#
# 刻意不做的事
# ------------
# * 不按进程名 mihomo 全杀：本机可能同时跑着别的实例（甚至 FlexClash 自己的
#   内核），按名字清扫是数据损失。这里只认 `-d <该守护进程的配置目录>` 的
#   那一个命令行。
# * 不删除 ~/.config/mihomo（配置、规则、订阅都在里面），卸载之后想回去仍可用。
# * 不碰 DNS：该守护进程走 TUN + dns-hijack，没有改写系统 DNS（实测仍是
#   scutil 里的原 nameserver），所以这里也不需要还原 DNS。
# ============================================================================
set -uo pipefail

LABEL="com.mihomo.daemon"
PLIST="/Library/LaunchDaemons/${LABEL}.plist"
CONFIG_DIR="${MIHOMO_CONFIG_DIR:-$HOME/.config/mihomo}"
EXE="/opt/homebrew/bin/mihomo"
BACKUP_DIR="${HOME}/Library/Application Support/flexclash/retired-daemons"
BACKUP_PLIST="${BACKUP_DIR}/${LABEL}.plist"
TUN_ADDR="198.18.0.1"

DRY_RUN=0
for arg in "$@"; do
  case "$arg" in
    --dry-run) DRY_RUN=1 ;;
    -h|--help) sed -n '2,40p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) printf '未知参数：%s（可用：--dry-run）\n' "$arg" >&2; exit 2 ;;
  esac
done

say()  { printf '%s\n' "$*"; }
step() { printf '\n\033[1m==> %s\033[0m\n' "$*"; }
warn() { printf '\033[33m[warn]\033[0m %s\n' "$*"; }
die()  { printf '\033[31m[error]\033[0m %s\n' "$*" >&2; exit 1; }

run() {
  if [ "$DRY_RUN" -eq 1 ]; then
    printf '  (dry-run) %s\n' "$*"
    return 0
  fi
  "$@"
}

# --------------------------------------------------------------------------
# 0. 现场快照：先记录，出问题时能对照
# --------------------------------------------------------------------------
step "0/6 当前状态"
say "  plist      : $([ -f "$PLIST" ] && echo 存在 || echo 不存在)"
say "  配置目录   : $CONFIG_DIR"
say "  TUN 地址   : ${TUN_ADDR}（出现即在被 hijack）"
if launchctl print "system/${LABEL}" >/dev/null 2>&1; then
  say "  launchd    : 已加载（root 常驻）"
else
  say "  launchd    : 未加载"
fi
PID="$(pgrep -fx "${EXE} -d ${CONFIG_DIR}" 2>/dev/null | head -1)"
say "  进程       : ${PID:-无}"
say "  默认路由   : $(netstat -rn -f inet 2>/dev/null | awk '$1=="default"{print $2" via "$NF; exit}')"

if [ ! -f "$PLIST" ] && [ -z "$PID" ] && ! launchctl print "system/${LABEL}" >/dev/null 2>&1; then
  say ""
  say "该守护进程已经不存在了，无需处理。"
  if ifconfig 2>/dev/null | grep -q "$TUN_ADDR"; then
    warn "但 $TUN_ADDR 仍绑在某个接口上，可能还有别的 TUN 客户端在跑："
    ifconfig 2>/dev/null | grep -B1 "$TUN_ADDR" | sed 's/^/    /'
  fi
  exit 0
fi

# --------------------------------------------------------------------------
# 1. 提权
# --------------------------------------------------------------------------
step "1/6 请求管理员权限（只需一次）"
if [ "$DRY_RUN" -eq 0 ]; then
  sudo -v || die "没有拿到管理员权限，已中止；系统未做任何修改。"
fi

# --------------------------------------------------------------------------
# 2. 备份
# --------------------------------------------------------------------------
step "2/6 备份 plist 与运行时状态到 $BACKUP_DIR"
run mkdir -p "$BACKUP_DIR"
if [ -f "$PLIST" ]; then
  run sudo cp "$PLIST" "$BACKUP_PLIST"
  say "  plist  -> $BACKUP_PLIST"
fi
if [ "$DRY_RUN" -eq 0 ]; then
  launchctl print "system/${LABEL}" >"$BACKUP_DIR/${LABEL}.launchctl-print.txt" 2>&1 || true
  netstat -rn -f inet >"$BACKUP_DIR/routes-before.txt" 2>&1 || true
  say "  路由表 -> $BACKUP_DIR/routes-before.txt"
fi

# --------------------------------------------------------------------------
# 3. 停止并禁用
# --------------------------------------------------------------------------
step "3/6 bootout + disable"
if launchctl print "system/${LABEL}" >/dev/null 2>&1; then
  run sudo launchctl bootout "system/${LABEL}" || warn "bootout 报错，继续执行"
else
  say "  未加载，跳过 bootout"
fi
# disable 的意义在于「即使 plist 被谁恢复，也不会被 RunAtLoad 拉起来」。
# 这里用 -w 写法保持与老版本 launchctl 的兼容。
run sudo launchctl disable "system/${LABEL}" || warn "disable 报错（通常无害）"

# --------------------------------------------------------------------------
# 4. 移除 plist
# --------------------------------------------------------------------------
step "4/6 移除 $PLIST"
if [ -f "$PLIST" ]; then
  run sudo rm -f "$PLIST"
  if [ "$DRY_RUN" -eq 1 ]; then
    say "  (dry-run) 将移除（备份会留在 ${BACKUP_PLIST}）"
  else
    say "  已移除（备份在 ${BACKUP_PLIST}）"
  fi
else
  say "  已不存在，跳过"
fi

# --------------------------------------------------------------------------
# 5. 残留进程与路由
# --------------------------------------------------------------------------
step "5/6 清理残留进程 / 路由"
if [ "$DRY_RUN" -eq 0 ]; then
  # bootout 之后通常已经没了；再等 5 秒确认，而不是立刻补刀。
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    PID="$(pgrep -fx "${EXE} -d ${CONFIG_DIR}" 2>/dev/null | head -1)"
    [ -z "$PID" ] && break
    sleep 0.5
  done
  if [ -n "${PID:-}" ]; then
    warn "进程 $PID 仍在，发送 SIGTERM（只针对这条精确命令行）"
    sudo kill -TERM "$PID" 2>/dev/null || true
    sleep 2
    PID="$(pgrep -fx "${EXE} -d ${CONFIG_DIR}" 2>/dev/null | head -1)"
    if [ -n "${PID:-}" ]; then
      warn "SIGTERM 未生效，升级为 SIGKILL（pid=${PID}）"
      sudo kill -KILL "$PID" 2>/dev/null || true
      sleep 1
    fi
  else
    say "  无残留进程"
  fi

  # 进程退出时内核会连 utun 一起回收；只有确认 utun 没了、路由还在时才删。
  if ifconfig 2>/dev/null | grep -q "$TUN_ADDR"; then
    warn "$TUN_ADDR 仍在线，可能有其他 TUN 客户端占用，未删除任何路由"
    ifconfig 2>/dev/null | grep -B1 "$TUN_ADDR" | sed 's/^/    /'
  else
    LEFTOVER="$(netstat -rn -f inet 2>/dev/null | awk -v gw="$TUN_ADDR" '$2==gw {print $1}')"
    if [ -z "$LEFTOVER" ]; then
      say "  无残留路由"
    else
      say "  发现指向 $TUN_ADDR 的残留路由，逐条删除："
      for dest in $LEFTOVER; do
        if sudo route delete "$dest" >/dev/null 2>&1 \
          || sudo route delete -net "$dest" >/dev/null 2>&1 \
          || sudo route delete -host "$dest" >/dev/null 2>&1; then
          say "    - $dest 已删除"
        else
          warn "    - $dest 删除失败（可能已随接口一起消失）"
        fi
      done
    fi
  fi
else
  printf '  (dry-run) 检查 %s -d %s 的进程并精确终止\n' "$EXE" "$CONFIG_DIR"
  printf '  (dry-run) 若 %s 下线后仍有指向它的路由，逐条 route delete\n' "$TUN_ADDR"
fi

# --------------------------------------------------------------------------
# 6. 验收
# --------------------------------------------------------------------------
step "6/6 验收"
if [ "$DRY_RUN" -eq 1 ]; then
  say "  dry-run 结束，未做任何修改。"
  exit 0
fi

FAIL=0
if launchctl print "system/${LABEL}" >/dev/null 2>&1; then
  warn "launchd 仍能查到 ${LABEL}"; FAIL=1
else
  say "  ✓ launchd 中已无 ${LABEL}"
fi
if [ -f "$PLIST" ]; then
  warn "plist 仍在 $PLIST"; FAIL=1
else
  say "  ✓ plist 已移除"
fi
if pgrep -fx "${EXE} -d ${CONFIG_DIR}" >/dev/null 2>&1; then
  warn "进程仍在运行"; FAIL=1
else
  say "  ✓ 该配置目录的 mihomo 进程已退出"
fi
if ifconfig 2>/dev/null | grep -q "$TUN_ADDR"; then
  warn "$TUN_ADDR 仍被占用（若是其他客户端，请一并处理）"; FAIL=1
else
  say "  ✓ TUN 地址 $TUN_ADDR 已释放"
fi
DEF="$(netstat -rn -f inet 2>/dev/null | awk '$1=="default"{print $NF; exit}')"
case "$DEF" in
  utun*) warn "默认路由仍指向 $DEF"; FAIL=1 ;;
  *)     say "  ✓ 默认路由回到物理网卡（${DEF}）" ;;
esac

# TUN 需要的那条免密规则是否还在：只看，不装。
BIN="$(dirname "$0")/../src-tauri/binaries/mihomo-aarch64-apple-darwin"
if [ -x "$BIN" ]; then
  if sudo -n -l "$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")" >/dev/null 2>&1; then
    say "  ✓ TUN 所需的 sudo -n 规则可用"
  else
    warn "TUN 的 sudo -n 规则未命中该内核路径，开启 TUN 会失败并可看到修复命令"
    warn "需要时执行：./scripts/install-sudoers.sh"
  fi
fi

cat <<EOF

────────────────────────────────────────
$( [ "$FAIL" -eq 0 ] && echo "完成：独立 mihomo 已停用并卸载。" || echo "部分步骤未达成，见上方 warn。" )

接下来的网络状态
  * 现在没有系统级代理在接管流量，网络是直连（或仍走你原有的 DNS/网关）。
  * 打开 FlexClash：内核会自动在 127.0.0.1:9091 起来，混合端口 127.0.0.1:7897。
  * 需要全局透明时再开 TUN（它现在能独占 198.18.0.1 与默认路由了）。

想恢复原来的独立 mihomo
  sudo cp "$BACKUP_PLIST" "$PLIST"
  sudo launchctl enable system/${LABEL}
  sudo launchctl bootstrap system "$PLIST"
  # 配置与规则一直留在 ${CONFIG_DIR}，未做改动。

备份目录
  $BACKUP_DIR
────────────────────────────────────────
EOF

exit "$FAIL"
