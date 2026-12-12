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

# 浏览器扩展（解压版）：放进 Contents/Resources，给「开发者模式 → 加载解压缩
# 的扩展」用。放在资源目录而不是 MacOS/ 是 mac 的惯例；程序用
# `platform::extension_dir()` 去找它（用户 m51768 在 Mac 上点「打开扩展目录」
# 报"开发版没带"，就是因为当初只往 exe 同级铺、包里压根没有）。
#
# 🔴 必须在 codesign 之前拷：签名要覆盖整个包，签完再往包里写会让摘要失效。
if [ -d browser-extension ]; then
  cp -R browser-extension "$APP/Contents/Resources/browser-extension"
  # 解压版扩展用不上商店包里的 .zip
  rm -f "$APP/Contents/Resources/browser-extension"/*.zip 2>/dev/null || true
else
  echo "警告：仓库里没有 browser-extension/，包里不带扩展"
fi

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

# ── 7. 安装用的 .dmg（用户 m51768：「需要在 mac 有一个安装到访达的过程」）──
#
# 为什么要有 dmg：zip 解出来是 `ADL.app/` 摊在下载目录里，用户得自己拖到
# 「应用程序」——很多人不知道要拖，就在下载目录里双击运行，于是 Gatekeeper
# 的隔离属性留在包上、`adl://` 也登记不全（LaunchServices 只认 Applications
# 那几个标准位置）。dmg 打开后是一个干净的窗口：左边 ADL.app、右边
# 「应用程序」文件夹的替身，拖过去就装好了。
#
# 不需要 Apple 开发者账号 —— 但没签名公证的包首次打开仍会被拦一次，
# 所以窗口里附一份「首次打开」说明。
DMG="$OUT_DIR/ADL-$VERSION-macos-$ARCH.dmg"
STAGE="$OUT_DIR/_dmg"
rm -rf "$STAGE" "$DMG"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/ADL.app"
# 指向 /Applications 的软链接：用户在 Finder 里把 app 拖上去即可。
ln -s /Applications "$STAGE/Applications"

cat > "$STAGE/首次打开请看这里.txt" <<'EOF'
ADL 下载器 —— 安装方法

1. 把左边的 ADL.app 拖到右边的「Applications」（应用程序）文件夹。
2. 第一次打开时 macOS 会提示「无法验证开发者」，这是因为我没买
   Apple 的开发者签名证书（一年 99 美元），不是程序有问题。三种办法选一个：

   · 在「应用程序」里右键点 ADL.app → 选「打开」→ 再点一次「打开」；
   · 或者打开「系统设置 → 隐私与安全性」，往下滚到底，
     点「仍要打开」；
   · 或者打开「终端」执行：
       xattr -dr com.apple.quarantine /Applications/ADL.app

   只要这样放行过一次，以后双击就能直接开。

3. 数据（配置、任务列表、历史、插件）都在：
     ~/Library/Application Support/ADL/
   换新版本时只要替换 ADL.app，这个目录不会被动。

4. 卸载：把 ADL.app 拖到废纸篓，再删掉上面那个目录。
EOF

# UDZO = zlib 压缩，只读。下载体积比 zip 略大一点点，但双击就是安装窗口。
#
# 🔴 `-srcfolder` 必须指向"里面装着 .app 和 Applications 替身"的那一层，
# 指向 .app 本身的话，dmg 里就只有孤零零一个 app，没有「应用程序」可拖。
hdiutil create -volname "ADL $VERSION" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
rm -rf "$STAGE"

echo
echo "完成：$ZIP"
ls -l "$ZIP"
echo "完成：$DMG"
ls -l "$DMG"
echo
echo "校验（在 Mac 上）："
echo "  unzip -q '$ZIP' -d /Applications"
echo "  如果提示「无法验证开发者」：右键 ADL.app → 打开，或"
echo "  xattr -dr com.apple.quarantine /Applications/ADL.app"
