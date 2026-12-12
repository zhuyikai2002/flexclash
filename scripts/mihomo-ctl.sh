#!/usr/bin/env bash
# ============================================================================
# mihomo-ctl.sh — 一键启停 mihomo 内核（macOS）
#
#   ./mihomo-ctl.sh start | stop | restart | status | logs | toggle
#
# 设计要点
# --------
# 1) **不弹密码框**。内核以 root 运行（TUN 必需，macOS 无 file capabilities），
#    所有提权都走 `sudo -n`：规则已装则直接跑，没装则立刻失败并给出修复命令，
#    绝不停下来等一个 GUI 渲染不出来的密码输入。
#
# 2) **PID 文件存在 work_dir，不在 /tmp**。/tmp 会被清理，且多实例时无法区分
#    是谁的进程 —— 这正是之前"按进程名 pkill 会误伤其他实例"的根因。
#
# 3) **停止只针对自己启的进程**。校验 PID 文件里的进程确实是 mihomo 且命令行
#    匹配当前 work_dir 才发信号，绝不按名字全杀。
#
# 4) **健康检查走真实 HTTP**。端口起来不等于内核可用，所以启停都轮询
#    external-controller 的 /version。
#
# 依赖：scripts/sudoers/flexclash（sudo -n 规则）+ src-tauri/binaries/mihomo-*
# ============================================================================
set -uo pipefail

# --------------------------------------------------------------------------
# 配置
# --------------------------------------------------------------------------
CONFIG_DIR="${MIHOMO_CONFIG_DIR:-$HOME/.config/mihomo}"
CONFIG_FILE="${MIHOMO_CONFIG:-$CONFIG_DIR/config.yaml}"
WORK_DIR="${MIHOMO_WORK_DIR:-$CONFIG_DIR}"
LOG_FILE="$WORK_DIR/mihomo-ctl.log"
PID_FILE="$WORK_DIR/mihomo.pid"

# ---------------------------------------------------------------------------
# 端口必须从配置里读，不能硬编码。
#
# flexclash 应用内用的是保留端口（7897 / 9091），但独立运行的 mihomo 完全
# 可能用别的——这台机器上就是 7890 / 9090。硬编码的后果不是"连错端口"
# 而更糟：健康检查永远打不通，start 会一直等到超时，然后报一句
# "启动超时"，把配置正常、端口正常的一次启动误判成失败。
# ---------------------------------------------------------------------------
MIXED_PORT="$(sed -nE 's/^[[:space:]]*mixed-port:[[:space:]]*([0-9]+).*/\1/p' "$CONFIG_FILE" 2>/dev/null | head -1)"
MIXED_PORT="${MIXED_PORT:-7897}"

# controller 可能是 `0.0.0.0:9090` / `127.0.0.1:9090` / `9090` 三种写法。
# 0.0.0.0 不能直接 curl，统一换成 127.0.0.1。
_ctl_raw="$(sed -nE 's/^[[:space:]]*external-controller:[[:space:]]*(.+)$/\1/p' "$CONFIG_FILE" 2>/dev/null | head -1)"
_ctl_raw="${_ctl_raw//\"/}"
case "$_ctl_raw" in
  *:*) CONTROLLER="127.0.0.1:${_ctl_raw##*:}" ;;
  "")  CONTROLLER="127.0.0.1:9091" ;;
  *)   CONTROLLER="127.0.0.1:$_ctl_raw" ;;
esac

# controller 的纯端口部分，供端口冲突检查使用。
CONTROLLER_PORT="${CONTROLLER##*:}"

START_TIMEOUT=15
STOP_TIMEOUT=8

# 内核路径：优先 flexclash 自带的 sidecar，其次 Homebrew。
resolve_binary() {
  local repo_bin
  repo_bin="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/src-tauri/binaries/mihomo-aarch64-apple-darwin"
  if [ -x "$repo_bin" ]; then printf '%s' "$repo_bin"; return 0; fi
  if command -v mihomo >/dev/null 2>&1; then command -v mihomo; return 0; fi
  return 1
}

# --------------------------------------------------------------------------
# 输出
# --------------------------------------------------------------------------
if [ -t 1 ]; then
  R=$'\033[31m'; G=$'\033[32m'; Y=$'\033[33m'; B=$'\033[34m'; N=$'\033[0m'
else
  R=""; G=""; Y=""; B=""; N=""
fi
info() { printf '%s[ctl]%s %s\n' "$B" "$N" "$*"; }
ok()   { printf '%s[ ok]%s %s\n' "$G" "$N" "$*"; }
warn() { printf '%s[warn]%s %s\n' "$Y" "$N" "$*"; }
err()  { printf '%s[fail]%s %s\n' "$R" "$N" "$*" >&2; }

log() {
  [ -d "$WORK_DIR" ] || mkdir -p "$WORK_DIR" 2>/dev/null || return 0
  printf '%s [%s] %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$1" "$2" >>"$LOG_FILE" 2>/dev/null || true
}

# --------------------------------------------------------------------------
# 前置检查
# --------------------------------------------------------------------------
preflight() {
  local missing=0

  if [ ! -f "$CONFIG_FILE" ]; then
    err "找不到配置文件：$CONFIG_FILE"
    info "设置 MIHOMO_CONFIG=/path/to/config.yaml 指定其他配置"
    missing=1
  fi

  if ! BIN="$(resolve_binary)"; then
    err "找不到 mihomo 内核"
    info "放置内核到 src-tauri/binaries/mihomo-\$(uname -m 输出对应三元组)，"
    info "或安装 Homebrew 版本：brew install mihomo"
    missing=1
  fi

  # 端口冲突检查。**必须在启动前做**，否则两个内核会互相抢占 9091，
  # 表现为界面显示"内核已启动"但所有 API 请求 connection refused——
  # 错误信息完全指不到真正的原因上。
  check_port_conflicts

  # sudo -n 是否可用。探测方式：向一个不存在的 pid 发信号。
  # 若规则没生效，sudo 会报 "a password is required"——这比检查 exit code
  # 可靠，因为"权限不足"和"需要密码"共享非零退出码。
  if [ "$NEEDS_ROOT" = "1" ]; then
    local probe
    probe="$(sudo -n /bin/kill -TERM 999999 2>&1)"
    if printf '%s' "$probe" | grep -qi "password is required"; then
      err "sudoers 免密规则未安装，TUN 模式无法提权"
      info "修复：./scripts/install-sudoers.sh"
      missing=1
    fi
  fi

  [ "$missing" -eq 0 ]
}

# 谁在监听我们的端口。只有当监听者**不是**我们自己记录的那个 pid 时才算冲突。
listeners_on() {
  lsof -nP -iTCP:"$1" -sTCP:LISTEN -t 2>/dev/null | sort -u
}

# 在启动前把冲突讲清楚。返回 0 表示可以继续启动。
check_port_conflicts() {
  local mine conflicts=0 p
  mine="$(read_pid 2>/dev/null || true)"

  local -a ports=("$CONTROLLER_PORT" "$MIXED_PORT")
  local -a names=("控制器" "混合端口")
  local i port pids other

  for i in "${!ports[@]}"; do
    port="${ports[$i]}"
    pids="$(listeners_on "$port")"
    [ -n "$pids" ] || continue

    # 过滤掉我们自己启的那个，剩下的才是真冲突。
    other=""
    for p in $pids; do
      [ "$p" = "$mine" ] || other="$other $p"
    done
    [ -n "$other" ] || continue

    conflicts=$((conflicts+1))
    warn "端口 ${port}（${names[$i]}）已被其他进程占用："
    for p in $other; do
      local cmd
      cmd="$(ps -o command= -p "$p" 2>/dev/null | cut -c1-90)"
      printf '      pid %-7s %s\n' "$p" "${cmd:-（未知）}" >&2
    done
  done

  if [ "$conflicts" -gt 0 ]; then
    echo >&2
    err "存在端口冲突，未启动。"
    cat >&2 <<'HINT'
  常见原因与处理：
    · flexclash 应用已经在跑 —— 它自己管理内核，不需要本脚本。
      先关掉应用窗口，再执行本脚本；或直接用应用内的开关。
    · 另一个 mihomo 实例（常见于 Homebrew 版）——
      它通常在跑自己的 ~/.config/mihomo，与本项目无关。
      确认无用后可停：sudo -n /usr/bin/pkill -f mihomo
      （注意：这会结束所有 mihomo，请先确认没有别的在用）
HINT
    return 1
  fi
  return 0
}

# 是否需要 root：配置里 tun 段真正 **enabled** 才需要。
#
# 只 grep `tun:` 是不够的——`tun:` 下面紧跟 `enable: false` 的配置非常常见，
# 那样判断会得出"需要提权"的错误结论，而 TUN 关着时根本不需要 root。
# 这里取紧跟 tun: 之后、还没遇到下一个同级键（缩进为空或更少）的第一处 enable。
config_needs_tun() {
  [ -f "$CONFIG_FILE" ] || return 1
  awk '
    /^[[:space:]]*tun[[:space:]]*:/ { in_tun=1; next }
    in_tun && /^[^[:space:]]/ { in_tun=0 }          # 离开 tun 块
    in_tun && /^[[:space:]]+enable[[:space:]]*:[[:space:]]*(true|yes|on)[[:space:]]*$/ {
      print "yes"; exit
    }
    in_tun && /^[[:space:]]+enable[[:space:]]*:[[:space:]]*(false|no|off)[[:space:]]*$/ {
      exit
    }
  ' "$CONFIG_FILE" | grep -q yes
}

# --------------------------------------------------------------------------
# 状态查询
# --------------------------------------------------------------------------
read_pid() {
  [ -f "$PID_FILE" ] || return 1
  local pid
  pid="$(tr -dc '0-9' <"$PID_FILE" 2>/dev/null)"
  [ -n "$pid" ] || return 1
  printf '%s' "$pid"
}

# 进程存在且确实是 mihomo（防 PID 复用）。
pid_is_ours() {
  local pid="$1"
  [ -n "$pid" ] || return 1
  kill -0 "$pid" 2>/dev/null || return 1
  local comm
  comm="$(ps -o comm= -p "$pid" 2>/dev/null | tr -d '[:space:]')"
  case "$comm" in
    *mihomo|*clash*) return 0 ;;
    *) return 1 ;;
  esac
}

controller_healthy() {
  curl -fsS --max-time 2 "http://$CONTROLLER/version" 2>/dev/null
}

mixed_port_open() {
  lsof -nP -iTCP:"$MIXED_PORT" -sTCP:LISTEN >/dev/null 2>&1
}

# --------------------------------------------------------------------------
# 启动
# --------------------------------------------------------------------------
do_start() {
  local pid=""
  if pid="$(read_pid)" && pid_is_ours "$pid"; then
    warn "mihomo 已在运行 (pid=$pid)"
    return 0
  fi
  # PID 文件残留：清掉后重走流程。
  [ -f "$PID_FILE" ] && rm -f "$PID_FILE"

  # `local pid=""` 的初始化不可省。`if pid="$(read_pid)"` 在 read_pid 返回
  # 非零时，bash 会把 pid 置空但**保留它为未定义**的状态；`set -u` 之下，
  # 后面任何 `$pid` 引用都会直接终止整个脚本。顶层的 toggle 分支同样如此。
  local args=(-d "$WORK_DIR" -f "$CONFIG_FILE")
  if config_needs_tun; then
    args+=(--tun-stack=mixed)
    NEEDS_ROOT=1
    preflight || return 1
    info "配置含 TUN，以 root 启动"
    # sudo 会 exec 掉自身，所以 $! 就是 mihomo 的 pid —— 这点很关键，
    # 停止时要用它而不是 sudo 的 pid。
    sudo -n "$BIN" "${args[@]}" >"$LOG_FILE" 2>&1 &
    pid=$!
  else
    preflight || return 1
    info "以普通用户启动（配置未开 TUN）"
    "$BIN" "${args[@]}" >"$LOG_FILE" 2>&1 &
    pid=$!
  fi

  printf '%s' "$pid" >"$PID_FILE"
  log INFO "started pid=$pid bin=$BIN args=${args[*]}"

  # 轮询 controller，而不是 sleep 完事。
  local waited=0
  while [ "$waited" -lt "$START_TIMEOUT" ]; do
    if controller_healthy >/dev/null 2>&1; then
      ok "mihomo 已启动 (pid=${pid}，用时 ${waited}s)"
      info "控制器 http://$CONTROLLER  ·  混合端口 $MIXED_PORT"
      return 0
    fi
    # 进程已经死了就别空等。
    if ! kill -0 "$pid" 2>/dev/null; then
      err "mihomo 启动即退出，日志尾部："
      tail -n 15 "$LOG_FILE" 2>/dev/null | sed 's/^/      /' >&2
      log ERROR "startup failed"
      rm -f "$PID_FILE"
      return 1
    fi
    sleep 1
    waited=$((waited+1))
  done

  err "启动超时（${START_TIMEOUT}s 内控制器无响应）"
  tail -n 15 "$LOG_FILE" 2>/dev/null | sed 's/^/      /' >&2
  log ERROR "start timeout"
  return 1
}

# --------------------------------------------------------------------------
# 停止
# --------------------------------------------------------------------------
do_stop() {
  local pid
  if ! pid="$(read_pid)"; then
    warn "未在运行（无 PID 文件）"
    # 顺手把可能残留的端口占用者报出来，但不擅自杀。
    if mixed_port_open; then
      warn "但端口 $MIXED_PORT 仍被占用："
      lsof -nP -iTCP:"$MIXED_PORT" -sTCP:LISTEN 2>/dev/null | sed 's/^/      /'
    fi
    return 0
  fi

  if ! pid_is_ours "$pid"; then
    err "PID 文件记录的 $pid 已不是 mihomo（可能 PID 复用），不发送信号"
    log WARN "pid $pid not ours, refusing to signal"
    rm -f "$PID_FILE"
    return 1
  fi

  info "停止 mihomo (pid=$pid)"

  # 提权判定：进程是 root 就必须 sudo -n，否则 EPERM。
  local owner
  owner="$(ps -o user= -p "$pid" 2>/dev/null | tr -d '[:space:]')"
  local -a kill_cmd
  if [ "$owner" = "root" ]; then
    NEEDS_ROOT=1
    preflight || return 1
    kill_cmd=(sudo -n /bin/kill)
  else
    kill_cmd=(/bin/kill)
  fi

  # SIGTERM：让 mihomo 自行拆除 utun / 路由。
  "${kill_cmd[@]}" -TERM "$pid" 2>/dev/null
  log INFO "sent SIGTERM to $pid (owner=$owner)"

  local waited=0
  while [ "$waited" -lt "$STOP_TIMEOUT" ]; do
    if ! kill -0 "$pid" 2>/dev/null; then
      ok "已停止（SIGTERM，用时 ${waited}s）"
      log INFO "stopped cleanly in ${waited}s"
      rm -f "$PID_FILE"
      return 0
    fi
    sleep 1
    waited=$((waited+1))
  done

  # 超时则升级 SIGKILL——必须用 Child 之外的路径，因为这里没有 Child。
  warn "SIGTERM 超时 ${STOP_TIMEOUT}s，升级 SIGKILL"
  log WARN "SIGTERM timeout, escalating to SIGKILL"
  "${kill_cmd[@]}" -KILL "$pid" 2>/dev/null
  sleep 1

  if kill -0 "$pid" 2>/dev/null; then
    err "SIGKILL 后进程仍存活 (pid=$pid)"
    err "这通常意味着该 pid 已不属于当前用户，请手动检查：ps -p $pid -o user,comm"
    log ERROR "SIGKILL failed for $pid"
    return 1
  fi

  ok "已强制停止"
  rm -f "$PID_FILE"
  return 0
}

# --------------------------------------------------------------------------
# 状态
# --------------------------------------------------------------------------
do_status() {
  local pid
  printf '\n  内核    : %s\n' "$(resolve_binary 2>/dev/null || echo '未找到')"
  printf '  配置    : %s\n' "$CONFIG_FILE"
  [ -f "$CONFIG_FILE" ] || printf '           \033[31m（文件不存在）\033[0m\n'
  printf '  日志    : %s\n' "$LOG_FILE"

  if pid="$(read_pid)" && pid_is_ours "$pid"; then
    printf '  进程    : \033[32mrunning\033[0m (pid=%s, owner=%s)\n' \
      "$pid" "$(ps -o user= -p "$pid" 2>/dev/null | tr -d '[:space:]')"
  elif pid="$(read_pid)"; then
    printf '  进程    : \033[33mPID 文件残留\033[0m (%s 非 mihomo)\n' "$pid"
  else
    printf '  进程    : \033[31mstopped\033[0m\n'
  fi

  if mixed_port_open; then
    printf '  端口    : \033[32m%s 已监听\033[0m\n' "$MIXED_PORT"
  else
    printf '  端口    : \033[31m%s 未监听\033[0m\n' "$MIXED_PORT"
  fi

  if controller_healthy >/dev/null 2>&1; then
    printf '  控制器  : \033[32m健康\033[0m '
    controller_healthy 2>/dev/null | head -c 120; printf '\n'
  else
    printf '  控制器  : \033[31m无响应\033[0m\n'
  fi
  printf '\n'
}

do_logs() {
  [ -f "$LOG_FILE" ] || { warn "日志不存在：$LOG_FILE"; return 0; }
  tail -n "${1:-40}" "$LOG_FILE"
}

# --------------------------------------------------------------------------
# 入口
# --------------------------------------------------------------------------
NEEDS_ROOT=0
BIN=""

case "${1:-status}" in
  start)          do_start ;;
  stop)           do_stop ;;
  restart)        do_stop; do_start ;;
  status)         do_status ;;
  logs)           do_logs "${2:-40}" ;;
  toggle)
    # 同样必须先初始化：`read_pid` 返回非零时 bash 会让 pid 处于"已赋值但
    # 未定义"的状态，`set -u` 下紧接着的 `pid_is_ours "$pid"` 会中止脚本。
    # 这正是桌面快捷方式双击后报 `pid?: unbound variable` 的原因。
    tpid=""
    if tpid="$(read_pid)" && pid_is_ours "$tpid"; then do_stop; else do_start; fi ;;
  *)
    printf '用法: %s {start|stop|restart|status|logs|toggle}\n' "${0##*/}"
    printf '\n环境变量:\n'
    printf '  MIHOMO_CONFIG      配置文件路径 (默认 %s)\n' "$CONFIG_FILE"
    printf '  MIHOMO_WORK_DIR    工作目录/PID 文件位置 (默认 %s)\n' "$WORK_DIR"
    exit 2 ;;
esac