#!/usr/bin/env bash
# 打 Safari 版扩展：把同一份 browser-extension/ 源码配上 Safari 专用的清单，
# 单独铺一个目录、单独打一个 zip。
#
#   ./scripts/build-safari.sh [输出目录，默认 dist]
#
# 为什么两个版本要**彻底分开**（用户 m55869：「一定要分开了，不然到时候不好
# 用需要删除的时候比较快」）：
#   · Chromium 版装在 Edge/Chrome 里，靠 native messaging + downloads 权限
#     自动接管；Safari 版两者都没有，只能拦页面里的文件链接。
#   · 用户想删掉其中一个时，两边是一模一样的目录名的话根本分不清删的是哪个。
#   所以产物落在两个互不相干的目录，卸载也互不影响：
#     dist/ADL/browser-extension/         ← Chromium（Edge/Chrome）
#     dist/ADL/browser-extension-safari/  ← Safari
#
# 源码只有一份，差异全在清单里：
#   packaging/safari/manifest.safari.json
#     - 去掉 downloads / downloads.ui  → Safari 没有这个命名空间
#     - 去掉 declarativeNetRequest     → 代码里 0 处使用，留着只是多要权限
#     - 去掉 nativeMessaging           → Safari 不支持，拉起 ADL 只能走 adl://
#   代码里对应的降级全在 background.js / content.js 里判 `chrome.downloads`
#   与 `chrome.runtime.connectNative` 存不存在，不靠构建期改代码。
set -euo pipefail

cd "$(dirname "$0")/.."
OUT_DIR="${1:-dist}"
SRC="browser-extension"
if [ ! -d "$SRC" ]; then
  echo "找不到 $SRC/" >&2
  exit 1
fi

VERSION="$(grep -m1 '"version"' "$SRC/manifest.json" | sed 's/.*: *"\([^"]*\)".*/\1/')"
if [ -z "$VERSION" ]; then
  echo "读不出 $SRC/manifest.json 里的版本号" >&2
  exit 1
fi
echo "扩展版本 $VERSION"

DEST="$OUT_DIR/ADL/browser-extension-safari"
rm -rf "$DEST"
mkdir -p "$DEST"

# 只拷 Safari 用得上的东西：脚本、图标、说明。源码里的 manifest.json 不拷，
# 用 Safari 专用的那份改名补上。
cp "$SRC/background.js" "$DEST/"
cp "$SRC/content.js" "$DEST/"
cp -R "$SRC/icons" "$DEST/icons"
if [ -f "$SRC/README.md" ]; then
  cp "$SRC/README.md" "$DEST/README.md"
fi
cp packaging/safari/manifest.safari.json "$DEST/manifest.json"

# 版本号以 browser-extension/manifest.json 为准，避免两份清单各改各的。
if command -v python3 >/dev/null 2>&1; then
  python3 - "$DEST/manifest.json" "$VERSION" <<'PY'
import json, sys
path, ver = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as f:
    m = json.load(f)
m["version"] = ver
with open(path, "w", encoding="utf-8") as f:
    json.dump(m, f, ensure_ascii=False, indent=2)
    f.write("\n")
PY
else
  # 没有 python3 就退回 sed（版本号只出现在一行里）。
  sed -i '' "s/\"version\": \"[^\"]*\"/\"version\": \"$VERSION\"/" "$DEST/manifest.json" 2>/dev/null || \
    sed -i "s/\"version\": \"[^\"]*\"/\"version\": \"$VERSION\"/" "$DEST/manifest.json"
fi

# 单独一个 zip，文件名前缀就跟 Chromium 版不同（adl-safari-bridge 而不是
# adl-browser-bridge），用户下载下来一眼能看出是给 Safari 的。
ZIP="$OUT_DIR/adl-safari-bridge-$VERSION.zip"
ZIP_ABS="$(cd "$(dirname "$ZIP")" && pwd)/$(basename "$ZIP")"
rm -f "$ZIP_ABS"
# 用绝对路径进子 shell：`../../..` 这种相对回退在 $OUT_DIR 不是默认值时会算错，
# 上一次就是这么把 zip 打到别处去的。
( cd "$DEST" && zip -q -r "$ZIP_ABS" . )

echo
echo "完成：$DEST/"
ls -l "$DEST"
echo
echo "完成：$ZIP"
ls -l "$ZIP_ABS"
echo
echo "怎么装（两条路）："
echo "  1) 免签名（Safari 18.4+）：Safari 设置 → 开发 → 勾「允许未签名扩展」"
echo "     → 「添加临时扩展…」选上面的目录。重启 Safari 后消失，每次要重加。"
echo "  2) 打成 .app（可长期用）："
echo "       xcrun safari-web-extension-converter '$DEST' --project-location ./safari-build"
echo "       xcodebuild -project ./safari-build/ADL*.xcodeproj -scheme ADL* build"
echo "     然后双击导出的 .app 装进 Safari 扩展列表。"
