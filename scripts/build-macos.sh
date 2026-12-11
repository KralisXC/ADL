#!/usr/bin/env bash
# 把 cargo 产物组装成能双击运行的 ADL.app，并打成 zip。
#
#   ./scripts/build-macos.sh [输出目录，默认 dist]
#
# 需要在 macOS 上跑（要 ditto / sips / codesign）。CI 里由 release.yml 调用，
# 本机（Windows）没法交叉编译，所以这个脚本只能在 mac 上验证。
#
# 为什么是 .app 而不是裸二进制：macOS 上双击、Dock、LaunchServices 认的
# 都是 bundle；裸可执行文件从 Finder 里打开时没有图标、不能拖到 Dock，
# 也没法登记 `adl://` 协议（那要靠 Info.plist 的 CFBundleURLTypes）。
set -euo pipefail

cd "$(dirname "$0")/.."
OUT_DIR="${1:-dist}"
APP="$OUT_DIR/ADL.app"

VERSION="$(grep -m1 '^version' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')"
echo "版本 $VERSION"

# ── 1. 先按正确的 target 编 ──
# 不指定 target 的话，Intel 机器上跑出来的是 x86_64，Apple Silicon 得靠
# Rosetta 转 —— 用户要的是 M 芯片原生。
ARCH="$(uname -m)"
if [ "$ARCH" = "arm64" ]; then
  TARGET="aarch64-apple-darwin"
else
  TARGET="x86_64-apple-darwin"
fi
echo "目标架构 $TARGET"

# release profile 已在 Cargo.toml 里定好（opt-level="z", lto="fat",
# panic="abort", strip=true），这里不要覆盖。
cargo build --release --target "$TARGET" -p adl-gui
cargo build --release --target "$TARGET" -p adl-app

BIN_DIR="target/$TARGET/release"

# ── 2. 搭 bundle 的骨架 ──
# Contents/MacOS 放可执行文件，Contents/Resources 放图标。
# 目录名必须叫 Contents，大小写敏感，写错 Finder 会当成普通文件夹。
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

cp "$BIN_DIR/adl-gui" "$APP/Contents/MacOS/adl-gui"
cp "$BIN_DIR/adl" "$APP/Contents/MacOS/adl"
chmod +x "$APP/Contents/MacOS/adl-gui" "$APP/Contents/MacOS/adl"

# 图标：仓库里已经提交了生成好的 .icns（packaging/macos/adl.icns），
# 优先用它；没有就现生成一份（要 Pillow）。
if [ -f packaging/macos/adl.icns ]; then
  cp packaging/macos/adl.icns "$APP/Contents/Resources/adl.icns"
else
  echo "仓库里没有 adl.icns，尝试用 Pillow 生成"
  python3 packaging/macos/make_icns.py "$APP/Contents/Resources/adl.icns"
fi

# ── 3. Info.plist ──
# 模板里版本号是 __VERSION__ 占位，这里替换成真的。
sed "s/__VERSION__/$VERSION/g" packaging/macos/Info.plist > "$APP/Contents/Info.plist"
# 顺手校验一下：plist 语法错的话 LaunchServices 会静默忽略整个应用，
# 用户看到的是"双击没反应"。
plutil -lint "$APP/Contents/Info.plist"

# ── 4. 插件目录 ──
# 🔴 故意**不**放 `Contents/MacOS/plugins`（不去碰应用包）。macOS 上
# `plugins_root()` 走的是 `~/Library/Application Support/ADL/plugins`
# （见 crates/adl-gui/src/plugins.rs），原因有两个：
#   1. 往包内写文件会让 `codesign` 记录的签名摘要失效，下次启动可能被
#      Gatekeeper 拒掉；
#   2. 用户换一份新的 .app 覆盖旧的时候，包里的 plugins/ 会跟着没了。
# 这里只在包里放一个说明文件，告诉用户插件实际装在哪。
cat > "$APP/Contents/MacOS/ADL-README.txt" <<'EOF'
ADL 下载器

数据（配置、任务列表、历史、插件）放在：
  ~/Library/Application Support/ADL/

插件目录：
  ~/Library/Application Support/ADL/plugins/

卸载：把 ADL.app 拖到废纸篓，再删掉上面那个目录即可。
EOF

cp LICENSE "$APP/Contents/MacOS/LICENSE" 2>/dev/null || true

# ── 5. 临时签名 ──
# 没有这个，Apple Silicon 上连"右键打开"都可能被拒：arm64 要求所有可执行
# 代码至少有 ad-hoc 签名。这里用 `-` （即 ad-hoc），不解决 Gatekeeper 的
# "无法验证开发者"，但能让程序真的跑起来。
codesign --force --deep --sign - "$APP" || echo "警告：ad-hoc 签名失败（程序可能仍能跑）"

# ── 6. 打包 ──
# 用 ditto 而不是 zip：ditto 会保留符号链接、扩展属性和可执行位，
# `zip -r` 丢可执行位，解出来双击是"权限不够"。
ZIP="$OUT_DIR/ADL-$VERSION-macos-$ARCH.zip"
rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"

echo
echo "完成：$ZIP"
ls -l "$ZIP"
echo
echo "校验（在 Mac 上）："
echo "  unzip -q '$ZIP' -d /Applications"
echo "  如果提示「无法验证开发者」：右键 ADL.app → 打开，或"
echo "  xattr -dr com.apple.quarantine /Applications/ADL.app"
