#!/usr/bin/env bash
# ============================================================================
# install-sudoers.sh — 为 FlexClash 的 TUN 模式安装 macOS 免密 sudo 规则。
#
#   ./scripts/install-sudoers.sh            # 安装
#   ./scripts/install-sudoers.sh --uninstall # 卸载
#   ./scripts/install-sudoers.sh --check    # 只校验，不写入
#   ./scripts/install-sudoers.sh --render /tmp/flexclash.sudoers
#                                           # 只渲染到指定文件，不写入 /etc
#
# `--render` 存在的原因：渲染结果取决于**以谁的身份**执行（用户名）和**当前
# checkout 在哪**，所以渲染必须由普通用户完成；而写入 /etc/sudoers.d 需要
# root。把两件事拆开，才能先让人看清楚要装什么、再单独提权落盘（GUI 授权、
# CI 产物比对、跨机器审计都走这条路）。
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
RENDER_TO=""
case "${1:-}" in
  --uninstall) ACTION="uninstall" ;;
  --check)     ACTION="check" ;;
  --render)
               ACTION="render"
               # 缺参数时 $2 不存在，`set -u` 会让整段直接退出——先自己报错。
               RENDER_TO="${2:-}"
               if [ -z "$RENDER_TO" ]; then
                 printf '用法：%s --render <输出文件>\n' "$0" >&2
                 exit 2
               fi
               ;;
  "")          ;;
  *) printf '未知参数：%s\n（支持 --uninstall / --check / --render <file>）\n' "$1" >&2; exit 2 ;;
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
# 渲染：把模板里的占位符换成真实值。
#
# sudoers 的路径必须逐字匹配，不能写通配符；但把某台机器的 checkout 路径
# 写进仓库同样不行（换机器、换挂载点就失效，而且那属于把本机配置带进版本库）。
# 所以路径在**安装时**算：内核文件名取自 externalBin 的 target triple
# （aarch64 / x86_64），目录取自当前 checkout 的两种形态（真实路径 + 软链接
# 路径），再加打包后的 .app 内 sidecar 路径。
# ---------------------------------------------------------------------------

# target triple：优先问 rustc（与 externalBin 命名一致），没有则按架构推断。
detect_triple() {
  local host=""
  if command -v rustc >/dev/null 2>&1; then
    host="$(rustc -vV 2>/dev/null | sed -n 's/^host: //p')"
  fi
  if [ -z "$host" ]; then
    case "$(uname -m)" in
      arm64)  host="aarch64-apple-darwin" ;;
      x86_64) host="x86_64-apple-darwin" ;;
      *)      host="$(uname -m)-apple-darwin" ;;
    esac
  fi
  printf '%s' "$host"
}

# sed 替换串里的 & | \ 需要转义，否则路径里的这些字符会被当成语法。
sed_escape() { printf '%s' "$1" | sed 's/[&|\\]/\\&/g'; }

TRIPLE="$(detect_triple)"
REPO_REAL="$(cd "${TEMPLATE_DIR}/.." && pwd -P)"
REPO_DEV="$(cd "${TEMPLATE_DIR}/.." && pwd -L)"
KERNEL_NAME="mihomo-${TRIPLE}"
KERNEL_DEV="${REPO_REAL}/src-tauri/binaries/${KERNEL_NAME}"
KERNEL_DEV_ALT="${REPO_DEV}/src-tauri/binaries/${KERNEL_NAME}"
KERNEL_APP="/Applications/FlexClash.app/Contents/MacOS/${KERNEL_NAME}"

printf '内核 target triple：%s\n' "$TRIPLE"
printf '开发态内核路径：%s\n' "$KERNEL_DEV"
if [ ! -f "$KERNEL_DEV" ]; then
  printf '注意：该文件当前不存在。规则仍会写入（打包后的 .app 路径可能才是你\n' >&2
  printf '      实际在用的），但开发态 TUN 会因 "a password is required" 失败。\n' >&2
  printf '      先把内核放到 src-tauri/binaries/ 再重跑本脚本即可。\n' >&2
fi
printf '\n'

RENDERED="$(mktemp -t flexclash-sudoers)"
# shellcheck disable=SC2064
trap "rm -f '$RENDERED'" EXIT

# 同一路径出现两次（checkout 本身不是软链接时 REPO_REAL == REPO_DEV）没有意义，
# 用 awk 去重并保留顺序，避免渲染出两条一模一样的规则。
sed -e "s|%USER%|$(sed_escape "$USER_NAME")|g" \
    -e "s|%KERNEL_DEV%|$(sed_escape "$KERNEL_DEV")|g" \
    -e "s|%KERNEL_DEV_ALT%|$(sed_escape "$KERNEL_DEV_ALT")|g" \
    -e "s|%KERNEL_APP%|$(sed_escape "$KERNEL_APP")|g" \
    "$TEMPLATE" | awk '!seen[$0]++' >"$RENDERED"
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

if [ "$ACTION" = "render" ]; then
  # 复制而非移动：`$RENDERED` 由 trap 负责清理，这里只交出一份等价拷贝。
  # 保留 0440，安装时 `install -m 0440` 的目标权限与手装完全一致。
  cp "$RENDERED" "$RENDER_TO"
  chmod 0440 "$RENDER_TO"
  printf '\n已渲染到 %s（未安装）。\n' "$RENDER_TO"
  printf '安装（需 root）：sudo install -o root -g wheel -m 0440 %s %s\n' "$RENDER_TO" "$TARGET"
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