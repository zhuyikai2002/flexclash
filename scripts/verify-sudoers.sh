#!/usr/bin/env bash
# ============================================================================
# verify-sudoers.sh — 验证 flexclash 的免密 sudo 规则是否真的可用。
#
#   ./scripts/verify-sudoers.sh
#
# 全部为只读 / 无副作用检查，不会启动 TUN、不会改任何系统配置。
# 每项都设计成「能区分成功与静默失败」——sudoers 配错时最典型的表现是
# 命令以非零码退出，而一个只检查 exit code 的脚本会把这个当成成功。
# ============================================================================
set -uo pipefail

PASS=0
FAIL=0

check() {
  local label="$1"; shift
  local expect="$1"; shift
  local out rc
  out="$("$@" 2>&1)"; rc=$?
  if [ "$rc" = 0 ]; then
    printf '  \033[32m✓\033[0m %s\n' "$label"
    PASS=$((PASS+1))
  else
    printf '  \033[31m✗\033[0m %s\n' "$label"
    printf '      期望 exit=%s，实际 exit=%s\n' "$expect" "$rc"
    printf '      输出：%s\n' "$out"
    FAIL=$((FAIL+1))
  fi
}

printf '\n\033[1m1. 规则已安装\033[0m\n'
if [ -f /etc/sudoers.d/flexclash ]; then
  ls -l /etc/sudoers.d/flexclash | sed 's/^/    /'
else
  printf '  \033[31m✗\033[0m /etc/sudoers.d/flexclash 不存在，请先运行 ./scripts/install-sudoers.sh\n'
  exit 1
fi

printf '\n\033[1m2. 语法有效\033[0m\n'
if sudo visudo -c >/dev/null 2>&1; then
  printf '  \033[32m✓\033[0m sudo visudo -c 通过\n'; PASS=$((PASS+1))
else
  printf '  \033[31m✗\033[0m sudo visudo -c 失败\n'; FAIL=$((FAIL+1))
fi

printf '\n\033[1m3. 免密执行（关键）\033[0m\n'
# 用一个必然不存在的 pid：若规则生效，sudo 不会问密码，直接报 no such process；
# 若规则没生效，sudo 会报 "a password is required" ——两者靠 stderr 文本区分，
# 不能只看 exit code。
out="$(sudo -n /bin/kill -TERM 999999 2>&1)"
if printf '%s' "$out" | grep -qi "password is required"; then
  printf '  \033[31m✗\033[0m kill 仍需密码：规则未匹配\n'; FAIL=$((FAIL+1))
elif printf '%s' "$out" | grep -qiE "no such process|No such process"; then
  printf '  \033[32m✓\033[0m kill 免密生效（预期的 no such process）\n'; PASS=$((PASS+1))
else
  printf '  \033[33m?\033[0m kill 输出异常，请人工确认：%s\n' "$out"; FAIL=$((FAIL+1))
fi

printf '\n\033[1m4. mihomo 内核可经 sudo 执行\033[0m\n'
BIN="$(ls -1 "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/src-tauri/binaries/"mihomo-*-apple-darwin 2>/dev/null | head -1)"
if [ -z "$BIN" ]; then
  printf '  \033[33m?\033[0m 未找到 mihomo-*-apple-darwin，跳过\n'
else
  printf '    目标：%s\n' "$BIN"
  out="$(sudo -n "$BIN" -v 2>&1)"
  if printf '%s' "$out" | grep -qi "password is required"; then
    printf '  \033[31m✗\033[0m 内核仍需密码：请检查 sudoers 中的路径是否与上方一致\n'; FAIL=$((FAIL+1))
  elif printf '%s' "$out" | grep -qiE "Mihomo|version"; then
    printf '  \033[32m✓\033[0m 内核免密执行成功：%s\n' "$(printf '%s' "$out" | head -1)"
    PASS=$((PASS+1))
  else
    printf '  \033[33m?\033[0m 内核输出异常，请人工确认：%s\n' "$out"; FAIL=$((FAIL+1))
  fi
fi

printf '\n\033[1m5. 代码与 sudoers 规则是否仍匹配\033[0m\n'
# 规则写错 / 代码改了参数，sudo 会在运行时才报错，用户看到的只是一句
# "sudo: a password is required"，极难定位。这里做静态交叉校验。
ELEVATE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/src-tauri/src/core/elevate.rs"
if [ ! -f "$ELEVATE" ]; then
  printf '  \033[33m?\033[0m 未找到 elevate.rs，跳过\n'
else
  # 从代码里抽出所有 run_privileged 的首个参数（工具名），与 sudoers 比对。
  CODE_TOOLS="$(grep -oE 'run_privileged\(&\["[a-z_]+"' "$ELEVATE" \
    | sed 's/.*\["//; s/"$//' | sort -u)"
  printf '    代码中经提权调用的工具：%s\n' "$(printf '%s' "$CODE_TOOLS" | tr '\n' ' ')"
  for tool in $CODE_TOOLS; do
    if sudo -n -l 2>/dev/null | grep -q "NOPASSWD: /[a-z/]*${tool}"; then
      printf '  \033[32m✓\033[0m %s 有对应的 NOPASSWD 规则\n' "$tool"; PASS=$((PASS+1))
    else
      printf '  \033[31m✗\033[0m %s 无对应规则 —— 该调用会在运行时要求密码\n' "$tool"
      printf '      请在 scripts/sudoers/flexclash 补充 /完整路径/%s ...\n' "$tool"
      FAIL=$((FAIL+1))
    fi
  done

  # 反向检查：sudoers 里不该再有 pkill。
  # 按进程名清扫会误杀本机上任何其他 mihomo（开发环境就常驻一个 Homebrew
  # 实例），僵占内核已改为按 work_dir 精确定位，放行 pkill 只会让风险回来。
  if sudo -n -l 2>/dev/null | grep -q "NOPASSWD:.*pkill"; then
    printf '  \033[31m✗\033[0m sudoers 里仍有 pkill 规则 —— 应移除\n'; FAIL=$((FAIL+1))
  else
    printf '  \033[32m✓\033[0m 无 pkill 规则（符合精确击杀设计）\n'; PASS=$((PASS+1))
  fi
fi

printf '\n\033[1m6. 当前环境提示\033[0m\n'
if pgrep -f "bin/mihomo" >/dev/null 2>&1; then
  printf '  \033[33m!\033[0m 检测到其他 mihomo 实例在运行：\n'
  pgrep -fl mihomo | sed 's/^/      /'
  printf '      FlexClash 不会按进程名清扫（僵占内核只按 work_dir 精确定位后击杀），\n'
  printf '      但两个 mihomo 抢同一组端口 / 同一份 198.18.0.0/15 路由时，TUN 一定起不来。\n'
  printf '      若该实例不属于 FlexClash，请在开启 TUN 前先停掉。\n'
else
  printf '  \033[32m✓\033[0m 无其他 mihomo 实例占用\n'
fi

printf '\n\033[1m结果\033[0m：%d 通过，%d 失败\n\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || exit 1