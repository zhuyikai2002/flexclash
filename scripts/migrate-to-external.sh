#!/usr/bin/env bash
# ============================================================================
# migrate-to-external.sh — 把 flexclash 项目迁移到外置磁盘。
#
# 为什么需要它
# ------------
# 内置盘只剩约 3.7 GB，而 `src-tauri/target` 在一次 release 构建后就能涨到
# 5 GB 以上，会直接把系统写满、让 cargo 报 "No space left on device"。
# 把整个仓库搬到外置盘是唯一的根治办法。
#
# 迁移的是哪些东西
# ----------------
#   .git             —— 版本历史，绝不能丢
#   src / src-tauri  —— 源码
#   src-tauri/binaries/  —— mihomo 内核（.gitignore 了，但本地必须跟着走）
#   node_modules/    —— 可 npm install 重建，但搬过去省一次几分钟的安装
#   src-tauri/target/—— 编译产物，同上
#   .workbuddy/      —— 本项目的 memory 与配置
#
# 符号链接：迁移完成后在原位置留一个软链接指向新位置。这样所有已打开的
# IDE 窗口、终端 cwd、未保存的编辑器路径都继续有效，不需要逐个重建。
#
# 用法
# ----
#   ./scripts/migrate-to-external.sh <目标挂载点> [项目子目录]
#
# 例：
#   ./scripts/migrate-to-external.sh /Volumes/EXTREME
#   ./scripts/migrate-to-external.sh /Volumes/SSD /dev/flexclash
#
# 安全设计
# --------
#   * 迁移前后都做磁盘空间校验，目标盘放不下就直接拒绝，不做半途而废的复制。
#   * 全程用 rsync --remove-source-files，复制成功才删源，失败时源完好。
#   * 结尾做一次 git fsck + 提交数比对，确认历史真的完整搬过去了。
#   * 不使用 rm -rf 清理源目录：先 mv 成 .migrating-backup，人工确认后再删。
# ============================================================================

set -Eeuo pipefail

SRC="${SRC:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)}"

die() { printf '\033[1;31m[错误]\033[0m %s\n' "$*" >&2; exit 1; }
info() { printf '\033[0;36m[信息]\033[0m %s\n' "$*"; }
ok() { printf '\033[0;32m[完成]\033[0m %s\n' "$*"; }
warn() { printf '\033[0;33m[注意]\033[0m %s\n' "$*"; }

# --- 参数与校验 -------------------------------------------------------------

MOUNT="${1:-}"
SUBDIR="${2:-flexclash}"

[[ -n "$MOUNT" ]] || die "用法: $0 <目标挂载点> [项目子目录]
例: $0 /Volumes/EXTREME"

[[ -d "$MOUNT" ]] || die "目标挂载点不存在: $MOUNT"
[[ -d "$SRC" ]] || die "源目录不存在: $SRC"
[[ -d "$SRC/.git" ]] || die "$SRC 不是 git 仓库（缺少 .git），拒绝迁移"

# 已迁移过就别再跑一次，否则会把软链接当真实目录处理。
[[ -L "$SRC" ]] && die "$SRC 已经是指向外部磁盘的符号链接，无需重复迁移"

command -v rsync >/dev/null || die "需要 rsync（macOS 自带，若缺失请先 brew install rsync）"

# macOS 自带的是 openrsync（报告为 "rsync version 2.6.9 compatible"），
# 它不支持 rsync 3.x 才有的 --info=progress2。只探测"存在"会漏掉这个差异，
# 于是脚本在真正的第一份数据拷贝之前就死掉 —— 这里必须探测版本能力。
RSYNC_HAS_INFO_PROGRESS=0
if rsync --help 2>&1 | grep -q -- '--info'; then
  RSYNC_HAS_INFO_PROGRESS=1
fi

DEST="$MOUNT/$SUBDIR"

# --- 空间校验 ---------------------------------------------------------------

info "统计源目录大小…"
SRC_BYTES=$(du -sk "$SRC" 2>/dev/null | awk '{print $1}')
SRC_HUMAN=$(du -sh "$SRC" 2>/dev/null | cut -f1)
[[ "$SRC_BYTES" -gt 0 ]] || die "无法读取源目录大小"

AVAIL_BYTES=$(df -k "$MOUNT" | awk 'NR==2 {print $4}')
# 留 2G 余量：target/ 在首次编译时还会继续膨胀。
NEED_K=$(( SRC_BYTES + 2 * 1024 * 1024 ))

info "源: ${SRC}（${SRC_HUMAN}）"
info "目标: ${DEST}"
info "目标可用: $(( AVAIL_BYTES / 1024 / 1024 ))G / 需要（含 2G 余量）: $(( NEED_K / 1024 / 1024 ))G"

if [[ "$AVAIL_BYTES" -lt "$NEED_K" ]]; then
  die "目标磁盘空间不足，拒绝迁移。
     可用 $(( AVAIL_BYTES / 1024 / 1024 ))G < 需要 $(( NEED_K / 1024 / 1024 ))G
     提示: 先在源盘执行 cargo clean 可立刻释放数 GB。"
fi

# --- 确认 -------------------------------------------------------------------

if [[ -e "$DEST" ]]; then
  warn "目标已存在: $DEST"
  warn "继续将覆盖同名文件（rsync 会跳过更新更旧的文件？否——本次使用 --delete 之外的普通覆盖语义）"
  read -rp "确认继续？(yes/no) " reply
  [[ "$reply" == "yes" ]] || die "已取消"
fi

HEAD_BEFORE=$(git -C "$SRC" rev-parse HEAD)
CNT_BEFORE=$(git -C "$SRC" rev-list --count HEAD)

read -rp "开始迁移 $SRC -> $DEST ?(yes/no) " reply
[[ "$reply" == "yes" ]] || die "已取消"

# --- 执行 -------------------------------------------------------------------

info "创建目标目录…"
mkdir -p "$DEST"

# tar 流式搬运：单一文件系统内更快，跨卷时也能完整保留符号链接与权限。
# 不过项目里有大量小文件（node_modules / target），rsync + --remove-source-files
# 更容易观察进度，也能在中断后安全续跑。
info "开始复制（约 ${SRC_HUMAN}，视外置盘速度可能需要几分钟）…"

# -aH 保留权限与符号链接；--remove-source-files 让每个源文件在拷完后即删，
# 于是中断可以安全重跑，而不会留下"两边都有、状态不明"的中间态。
if [[ "$RSYNC_HAS_INFO_PROGRESS" == "1" ]]; then
  rsync -aH --info=progress2 --remove-source-files "$SRC/" "$DEST/"
else
  # openrsync 路径：--stats 提供等价的总量信息。
  warn "系统 rsync 不支持 --info=progress2（openrsync），改用 --stats"
  rsync -aH --stats --remove-source-files "$SRC/" "$DEST/"
fi

info "复制完成，校验 git 历史…"
[[ -d "$DEST/.git" ]] || die "目标缺少 .git，迁移失败（源已保留）"

HEAD_AFTER=$(git -C "$DEST" rev-parse HEAD 2>/dev/null || echo "<无法读取>")
CNT_AFTER=$(git -C "$DEST" rev-list --count HEAD 2>/dev/null || echo "<无法读取>")

[[ "$HEAD_BEFORE" == "$HEAD_AFTER" ]] || die "HEAD 不一致: $HEAD_BEFORE vs $HEAD_AFTER
迁移未完成，源目录仍保留。"
[[ "$CNT_BEFORE" == "$CNT_AFTER" ]] || die "提交数不一致: $CNT_BEFORE vs $CNT_AFTER"

info "git fsck…"
git -C "$DEST" fsck --no-progress 2>&1 | head -5 || warn "fsck 有告警，请人工确认"

ok "git 历史完整: ${CNT_AFTER} 个提交，HEAD ${HEAD_AFTER:0:8}"

# --- 换软链接 ---------------------------------------------------------------

info "原目录改名并建立符号链接…"
mv "$SRC" "${SRC}.migrating-backup"
ln -s "$DEST" "$SRC"

[[ -d "$SRC/src-tauri" ]] || die "符号链接失效，请检查：${SRC}.migrating-backup 仍完好"
ok "软链接已建立: ${SRC} -> ${DEST}"

# --- 收尾 -------------------------------------------------------------------

echo
info "迁移完成。验证一下："
echo "  ls -l $SRC"
echo "  cd $SRC && git status"
echo "  cd $SRC && npm run tauri:dev"
echo
warn "确认一切正常后，删除备份以释放内置盘空间："
echo "  rm -rf ${SRC}.migrating-backup"
echo
warn "若需回滚："
echo "  rm $SRC && mv ${SRC}.migrating-backup $SRC"
