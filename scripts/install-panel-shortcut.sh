#!/usr/bin/env bash
# ============================================================================
# install-panel-shortcut.sh — 在桌面放一个打开控制面板的快捷方式。
#
#   ./scripts/install-panel-shortcut.sh
#
# 会同时在「启动台/应用程序」里放一份，方便开机自启或 Spotlight 搜索。
# ============================================================================
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PANEL="$REPO/scripts/mihomo-panel.py"
DESKTOP="$HOME/Desktop"
APPS="$HOME/Applications"
SHORTCUT="${DESKTOP}/mihomo 控制面板.command"

if [ ! -f "$PANEL" ]; then
  printf '找不到面板脚本：%s\n' "$PANEL" >&2
  exit 1
fi

mkdir -p "${DESKTOP}" "${APPS}"

cat >"$SHORTCUT" <<EOF
#!/usr/bin/env bash
# 由 flexclash/scripts/install-panel-shortcut.sh 生成，请勿手改。
PANEL="${PANEL}"
PORT="\${MIHOMO_PANEL_PORT:-17817}"

# 已在跑就别再起一个——每次 open 都多一个监听 + 一个后台线程，
# 端口冲突时后者会直接退出，用户看到的却是"打不开"。
if curl -fsS --noproxy '*' --max-time 1 "http://127.0.0.1:\${PORT}/api/state" >/dev/null 2>&1; then
  open "http://127.0.0.1:\${PORT}"
  exit 0
fi

printf '正在启动 mihomo 控制面板…\n\n'
python3 "\$PANEL" &
PANEL_PID=\$!

# 等它监听成功再开浏览器，否则会看到一个"无法连接"的错误页。
for i in \$(seq 1 20); do
  if curl -fsS --noproxy '*' --max-time 1 "http://127.0.0.1:\${PORT}/api/state" >/dev/null 2>&1; then
    sleep 0.4
    open "http://127.0.0.1:\${PORT}"
    printf '已在浏览器中打开。要停止面板：\n  kill %s\n' "\$PANEL_PID"
    exit 0
  fi
  sleep 0.3
done

printf '面板启动超时，请手动运行查看错误：\n  python3 "%s"\n' "\$PANEL"
EOF

chmod +x "$SHORTCUT"
xattr -d com.apple.quarantine "$SHORTCUT" 2>/dev/null || true

# 应用程序里的副本用 .app 包装，双击不会带 Terminal 窗口。
APP="${APPS}/mihomo 控制面板.app"
mkdir -p "${APP}/Contents/MacOS"

# 必须连同 panel.html / panel.css / panel.js 一起复制：panel.py 的 _file()
# 是按自身所在目录解析这三个文件的，只搬 .py 会得到一个能起服务但一片
# 白屏的 app——因为 / 返回 404。
for asset in panel.html panel.css panel.js; do
  if [ ! -f "$REPO/scripts/$asset" ]; then
    printf '缺少面板资源：%s\n' "$REPO/scripts/$asset" >&2
    exit 1
  fi
  cp "${REPO}/scripts/$asset" "${APP}/Contents/MacOS/$asset"
done
cp "${PANEL}" "${APP}/Contents/MacOS/panel.py"

cat >"${APP}/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>            <string>mihomo 控制面板</string>
  <key>CFBundleDisplayName</key>     <string>mihomo 控制面板</string>
  <key>CFBundleExecutable</key>      <string>panel</string>
  <key>CFBundleIdentifier</key>      <string>local.flexclash.mihomopanel</string>
  <key>CFBundleVersion</key>         <string>1.0</string>
  <key>CFBundleShortVersionString</key><string>1.0</string>
  <key>LSUIElement</key>            <true/>
</dict>
</plist>
PLIST

cat >"${APP}/Contents/MacOS/panel" <<'LAUNCHER'
#!/usr/bin/env bash
# 无 Terminal 窗口的后台启动器。
PORT="${MIHOMO_PANEL_PORT:-17817}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if curl -fsS --noproxy '*' --max-time 1 "http://127.0.0.1:${PORT}/api/state" >/dev/null 2>&1; then
  open "http://127.0.0.1:${PORT}"
  exit 0
fi

nohup python3 "$HERE/panel.py" >/dev/null 2>&1 &
for _ in $(seq 1 20); do
  if curl -fsS --noproxy '*' --max-time 1 "http://127.0.0.1:${PORT}/api/state" >/dev/null 2>&1; then
    sleep 0.4
    open "http://127.0.0.1:${PORT}"
    exit 0
  fi
  sleep 0.3
done
osascript -e 'display alert "启动失败" message "面板未能监听端口 '"${PORT}"'，请在终端手动运行 python3 '"${HERE}"'/panel.py 查看错误。"' 2>/dev/null || true
LAUNCHER

chmod +x "${APP}/Contents/MacOS/panel"

printf '\n已创建：\n'
printf '  桌面    %s\n' "$SHORTCUT"
printf '  应用程序 %s\n' "$APP"
printf '\n双击即可打开面板（默认 http://127.0.0.1:17817）。\n'
printf '停止面板：pkill -f mihomo-panel.py\n'
printf '卸载：rm "%s" "%s"\n' "$SHORTCUT" "$APP"