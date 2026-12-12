#!/usr/bin/env bash
# ============================================================================
# install-retire-shortcut.sh — 在桌面放一个「停用独立 mihomo」的快捷方式。
#
#   ./scripts/install-retire-shortcut.sh            # 安装
#   ./scripts/install-retire-shortcut.sh --uninstall # 删除快捷方式
#
# 生成 `.command` 而非 .app：这一步要 sudo，密码必须在 Terminal 里输，
# 而且要能看见"哪一步做了什么、失败在哪"。.app 会把这些全吞掉。
#
# 它只是 retire-standalone-mihomo.sh 的入口，真正的逻辑在那边（含 --dry-run）。
# ============================================================================
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="$REPO/scripts/retire-standalone-mihomo.sh"
DESKTOP="${HOME}/Desktop"
SHORTCUT="${DESKTOP}/停用独立 mihomo.command"

if [ "${1:-}" = "--uninstall" ]; then
  rm -f "${SHORTCUT}"
  printf '已删除：%s\n' "${SHORTCUT}"
  exit 0
fi

mkdir -p "${DESKTOP}"

if [ ! -x "$TARGET" ]; then
  printf '找不到或不可执行：%s\n' "$TARGET" >&2
  exit 1
fi

cat >"${SHORTCUT}" <<EOF
#!/usr/bin/env bash
# 由 flexclash/scripts/install-retire-shortcut.sh 生成，请勿手改。
# 删除本文件即可移除快捷方式（不影响已执行的结果）。
SCRIPT="${TARGET}"

clear
echo "════════════════════════════════════════════════"
echo "  停用独立 mihomo 守护进程（可回滚）"
echo "════════════════════════════════════════════════"
echo
echo "将执行：备份 plist → bootout + disable → 删除 plist → 清理残留路由"
echo "全程需要一次管理员密码；备份在 flexclash/retired-daemons 目录。"
echo "只想先看看会做什么：在终端里执行"
echo "  ${TARGET} --dry-run"
echo

"\$SCRIPT"
rc=\$?

echo
printf "按回车关闭此窗口… "
read -r _
exit \$rc
EOF

chmod +x "${SHORTCUT}"
printf '已生成：%s\n' "${SHORTCUT}"
