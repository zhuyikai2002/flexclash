#!/usr/bin/env bash
# ============================================================================
# install-sudoers.sh — 为 FlexClash 的 TUN 模式安装 macOS 免密 sudo 规则。
#
#   ./scripts/install-sudoers.sh            # 安装
#   ./scripts/install-sudoers.sh --uninstall # 卸载
#   ./scripts/install-sudoers.sh --check    # 只校验，不写入
#
# 为什么需要它
# ------------
# macOS 没有 Linux 的 file capabilities，mihomo 每次开启 TUN 都必须真正以
# root 运行。GUI 应用无法渲染安全的密码框，所以代码走 `sudo -n`：要么已经
# 免密、要么立即失败。免密规则就由本脚本安装。
#
# 安全边界：模板里的每条规则都绑定到**具体命令**，不含 `ALL`。这个脚本不会
# 覆盖已有的 /etc/sudoers.d/*，卸载时也只删自己那一个文件。
# ============================================================================
set -euo pipefail

TEMPLATE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TEMPLATE="${TEMPLATE_DIR}/sudoers/flexclash"
TARGET="/etc/sudoers.d/flexclash"

# 中文提示里 ${VAR} 必须带花括号：bash 会把中文当变量名的一部分。
ACTION="install"
case "${1:-}" in
  --uninstall) ACTION="uninstall" ;;
  --check)     ACTION="check" ;;
  "")          ;;
  *) printf '未知参数：%s\n（支持 --uninstall / --check）\n' "$1" >&2; exit 2 ;;
esac

USER_NAME="$(id -un)"
GROUP_NAME="$(id -gn)"

if [ "$ACTION" = "uninstall" ]; then
  if [ ! -f "$TARGET" ]; then
    printf '未安装，无需卸载：%s 不存在\n' "$TARGET"
    exit 0
  fi
  printf '即将删除：%s\n' "$TARGET"
  sudo rm -f "$TARGET"
  printf '已卸载。sudoers 规则已移除。\n'
  exit 0
fi

if [ ! -f "$TEMPLATE" ]; then
  printf '找不到模板：%s\n' "$TEMPLATE" >&2
  exit 1
fi

# ---------------------------------------------------------------------------
# 渲染：把 %USER% 换成真实登录名。
#
# 路径不能也用占位符——sudoers 的路径必须逐字匹配，而内核的真实位置取决于
# externalBin 的 target triple（aarch64 / x86_64）和当前 checkout 路径。
# 模板里已经写死了本机的三条实际路径，换机器时必须重新编辑。
# ---------------------------------------------------------------------------
RENDERED="$(mktemp -t flexclash-sudoers)"
# shellcheck disable=SC2064
trap "rm -f '$RENDERED'" EXIT

sed "s/%USER%/${USER_NAME}/g" "$TEMPLATE" >"$RENDERED"
chmod 0440 "$RENDERED"

printf '即将安装以下规则到 %s：\n\n' "$TARGET"
grep -v '^#' "$RENDERED" | grep -v '^[[:space:]]*$' | sed 's/^/  /'
printf '\n'

# ---------------------------------------------------------------------------
# 语法校验：先过 visudo -c，再考虑写入。
#
# visudo 会在真正落盘的那一步再做一次校验，但那时已经晚了——写坏 sudoers 会
# 让整台机器的 sudo 全部失效，只能进恢复模式。所以这里提前拦一道。
# ---------------------------------------------------------------------------
if ! CHECK_OUT="$(visudo -c -f "$RENDERED" 2>&1)"; then
  printf '语法校验未通过，已中止，未写入任何文件：\n%s\n' "$CHECK_OUT" >&2
  exit 1
fi
printf '语法校验通过：%s\n' "$CHECK_OUT"

if [ "$ACTION" = "check" ]; then
  printf '\n--check 模式，未写入。如需安装请去掉 --check。\n'
  exit 0
fi

if [ -f "$TARGET" ]; then
  BACKUP="${TARGET}.bak.$(date +%Y%m%d%H%M%S)"
  printf '已存在同名规则，先备份到 %s\n' "$BACKUP"
  sudo cp "$TARGET" "$BACKUP"
  sudo chmod 0440 "$BACKUP"
fi

sudo cp "$RENDERED" "$TARGET"
sudo chmod 0440 "$TARGET"
sudo chown root:wheel "$TARGET"

# 落地后用真实路径再校验一次——sudoers 存在 @includedir 之外的语法问题时
# 只有这一步能发现。
if ! FINAL_OUT="$(sudo visudo -c 2>&1)"; then
  printf '写入后整体校验失败，正在回滚：\n%s\n' "$FINAL_OUT" >&2
  sudo rm -f "$TARGET"
  if [ -n "${BACKUP:-}" ] && [ -f "$BACKUP" ]; then
    sudo cp "$BACKUP" "$TARGET"
    printf '已回滚到备份版本：%s\n' "$BACKUP"
  fi
  exit 1
fi
printf '写入完成，整体校验通过。\n'

printf '\n验证是否生效（应看到 mihomo 路径而不再提示密码）：\n'
printf '  sudo -n -l | grep -A2 mihomo\n'
printf '\n卸载：\n  sudo rm %s\n' "$TARGET"