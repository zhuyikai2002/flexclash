#!/usr/bin/env bash
# ============================================================================
# install-desktop-shortcut.sh — 在桌面放一个 mihomo 一键启停的快捷方式。
#
#   ./scripts/install-desktop-shortcut.sh
#
# 生成的是 `.command` 文件而非 .app：双击即可在 Terminal 里跑、可以看到
# 实时输出和错误信息，出问题时还能直接看到日志尾部。.app 会把这些全部吞掉，
# 出错只剩一个"意外退出"的弹窗——对一个启停代理的开关来说太不友好了。
#
# 每次双击的行为：running → stop，stopped → start（toggle）。
# 想看详细输出，右键 → 打开，或在终端里 ./mihomo-ctl.sh status。
# ============================================================================
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CTL="$REPO/scripts/mihomo-ctl.sh"
DESKTOP="$HOME/Desktop"
SHORTCUT="$DESKTOP/mihomo 启停.command"

# 中文路径里 "$DESKTOP" 后紧跟中文时 bash 会把中文当变量名的一部分，
# 花括号是必须的。
mkdir -p "${DESKTOP}"

if [ ! -x "$CTL" ]; then
  printf '找不到或不可执行：%s\n' "$CTL" >&2
  exit 1
fi

cat >"$SHORTCUT" <<EOF
#!/usr/bin/env bash
# 由 flexclash/scripts/install-desktop-shortcut.sh 生成，请勿手改。
# 删除本文件即可卸载快捷方式。
CTL="${CTL}"

clear
echo "════════════════════════════════════════"
echo "  mihomo 一键启停"
echo "════════════════════════════════════════"
echo

# Terminal 若以 root 身份打开（很少见），sudo -n 反而会失败，这里统一降级。
if [ "\$(id -u)" -eq 0 ]; then
  echo "[warn] 当前以 root 运行，若提权失败可改用 MIHOMO_NEEDS_ROOT=0 跳过"
fi

"\$CTL" toggle
rc=\$?

echo
case "\$rc" in
  0) ;;
  *) echo "操作失败，请查看上方输出。完整日志：\$CTL logs 40" ;;
esac

echo
printf "按回车关闭此窗口… "
read -r _
exit \$rc
EOF

chmod +x "$SHORTCUT"

# macOS 的 Gatekeeper 会对新生成的可执行文件打 quarantine 标记的困扰：
# 本地生成的文件没有 com.apple.quarantine 属性，所以这里只需去掉继承的。
xattr -d com.apple.quarantine "$SHORTCUT" 2>/dev/null || true

printf '\n已创建桌面快捷方式：\n  %s\n\n' "$SHORTCUT"
printf '双击即可启停（running → 停止，stopped → 启动）。\n'
printf '查看状态：%s status\n' "$CTL"
printf '查看日志：%s logs 40\n\n' "$CTL"
printf '卸载：rm "%s"\n' "$SHORTCUT"