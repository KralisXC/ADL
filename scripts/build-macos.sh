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

# Safari 版单独一份目录（用户 m55869：「一定要分开了，不然到时候不好用需要
# 删除的时候比较快」）。两份同名目录会让用户在 Safari / Edge 里根本分不清
# 删的是哪个，所以这里刻意叫 `browser-extension-safari`。
#
# 差异全在清单上（去 downloads / downloads.ui / declarativeNetRequest /
# nativeMessaging），脚本一行不改 —— 降级逻辑在代码里判能力存不存在。
# 同样必须赶在 codesign 之前。
if [ -d browser-extension ] && [ -f packaging/safari/manifest.safari.json ]; then
  SAFARI_DIR="$APP/Contents/Resources/browser-extension-safari"
  rm -rf "$SAFARI_DIR"
  mkdir -p "$SAFARI_DIR"
  cp browser-extension/background.js "$SAFARI_DIR/"
  cp browser-extension/content.js "$SAFARI_DIR/"
  cp -R browser-extension/icons "$SAFARI_DIR/icons"
  cp packaging/safari/manifest.safari.json "$SAFARI_DIR/manifest.json"
  # 版本号跟 Chromium 版扩展保持一致（注意不是 app 的 $VERSION，两者不同步）。
  EXT_VERSION="$(grep -m1 '"version"' browser-extension/manifest.json | sed 's/.*: *"\([^"]*\)".*/\1/')"
  sed -i '' "s/\"version\": \"[^\"]*\"/\"version\": \"$EXT_VERSION\"/" "$SAFARI_DIR/manifest.json" 2>/dev/null || \
    sed -i "s/\"version\": \"[^\"]*\"/\"version\": \"$EXT_VERSION\"/" "$SAFARI_DIR/manifest.json"
else
  echo "警告：缺 packaging/safari/manifest.safari.json，包里不带 Safari 版扩展"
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

最省事：双击「安装 ADL.command」，它会自己把程序放进「应用程序」、
清掉系统的隔离标记（就是那个"无法验证开发者"的拦截），然后启动。

手动装也行：把左边的 ADL.app 拖到右边的「Applications」（应用程序）
文件夹。第一次打开时 macOS 会提示「无法验证开发者」，这是因为我没买
Apple 的开发者签名证书（一年 99 美元），不是程序有问题。三种办法选一个：

   · 在「应用程序」里右键点 ADL.app → 选「打开」→ 再点一次「打开」；
   · 或者打开「系统设置 → 隐私与安全性」，往下滚到底，
     点「仍要打开」；
   · 或者打开「终端」执行：
       xattr -dr com.apple.quarantine /Applications/ADL.app

   只要这样放行过一次，以后双击就能直接开。

数据（配置、任务列表、历史、插件）都在：
  ~/Library/Application Support/ADL/
换新版本时只要替换 ADL.app，这个目录不会被动。

卸载：把 ADL.app 拖到废纸篓，再删掉上面那个目录。
EOF

# 一键安装脚本。做成 `.command` 是因为 Finder 里双击它就交给「终端」执行，
# 而终端对用户来说是 macOS 上唯一不需要装东西、也不需要给权限解释的地方。
#
# 🔴 必须 `chmod +x`：从 dmg 里拷出来 / 通过 zip 传过一手的文件常常丢执行位，
# 双击时 Finder 会说"无法打开，因为它是不受信任的"或直接没反应。
#
# 脚本自己做了三件事：
#   1. 把 ADL.app 拷到 /Applications（`ditto` 保留签名与可执行位，`cp -R`
#      在较老的 macOS 上会丢扩展属性）。
#   2. `xattr -dr com.apple.quarantine` 清掉隔离标记 —— 用户 m53167 说的
#      "清理属性隔离那些的"就是这一步。
#   3. `open` 启动，然后自己退出并关掉终端窗口。
#
# 已经在运行的话先让它退出：我们替换的是运行中的 bundle，直接覆盖会留下
# 一个半新半旧的 app（macOS 允许删正在运行的可执行文件，但内存里的还是旧的，
# 用户看到的是"更新了但没变"）。
cat > "$STAGE/安装 ADL.command" <<'INSTALL_EOF'
#!/bin/bash
#
# ADL 下载器一键安装：拖到「应用程序」、清隔离标记、启动。
# 双击运行即可；不需要 root（/Applications 默认当前用户可写）。
set -u

SRC="$(cd "$(dirname "$0")" && pwd)/ADL.app"
DEST="/Applications/ADL.app"

echo "ADL 下载器 —— 安装"
echo

if [ ! -d "$SRC" ]; then
  echo "找不到 ADL.app。请把「安装 ADL.command」和 ADL.app 放在同一个文件夹里再运行。"
  echo
  read -n 1 -s -r -p "按任意键关闭…"
  exit 1
fi

# 已经在跑就先退掉（替换运行中的 bundle 会出现"更新了但界面没变"）。
if pgrep -f "/Applications/ADL.app/Contents/MacOS/adl-gui" >/dev/null 2>&1; then
  echo "检测到 ADL 正在运行，先退出它…"
  osascript -e 'quit app "ADL"' >/dev/null 2>&1 || \
    pkill -f "/Applications/ADL.app/Contents/MacOS/adl-gui" >/dev/null 2>&1 || true
  sleep 2
fi

if [ -d "$DEST" ]; then
  echo "覆盖已安装的版本…"
  rm -rf "$DEST"
fi

echo "复制到 /Applications …"
# ditto 而不是 cp -R：保留签名、扩展属性、符号链接。
if ! ditto "$SRC" "$DEST"; then
  echo
  echo "复制失败。可以试试手动把 ADL.app 拖到「应用程序」文件夹。"
  echo
  read -n 1 -s -r -p "按任意键关闭…"
  exit 1
fi

# 清隔离标记：这是"无法验证开发者"和"已损坏，无法打开"两句话的根源。
# 清掉之后 Gatekeeper 不再对这份 bundle 做首次运行检查。
echo "清理系统隔离标记…"
xattr -dr com.apple.quarantine "$DEST" 2>/dev/null || true

echo "启动 ADL…"
open "$DEST"

echo
echo "装好了。以后从「启动台」或「应用程序」里打开就行。"
echo "（这个终端窗口 3 秒后自动关闭）"
sleep 3
# 关掉自己所在的终端窗口。`osascript` 失败就留着，不影响安装结果。
osascript -e 'tell application "Terminal" to close (every window whose name contains "安装 ADL")' \
  >/dev/null 2>&1 &
exit 0
INSTALL_EOF

chmod +x "$STAGE/安装 ADL.command"

# UDZO = zlib 压缩，只读。下载体积比 zip 略大一点点，但双击就是安装窗口。
#
# 🔴 `-srcfolder` 必须指向"里面装着 .app 和 Applications 替身"的那一层，
# 指向 .app 本身的话，dmg 里就只有孤零零一个 app，没有「应用程序」可拖。
hdiutil create -volname "ADL $VERSION" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
rm -rf "$STAGE"

# ── 8. 安装向导 .pkg ──
#
# dmg 是"拖进去"，pkg 是"点下一步"。两种都留：dmg 适合习惯用 Finder 的人，
# pkg 适合只想双击装完的人（而且能顺手把隔离标记清掉，见 postinstall）。
#
# 两层结构是 pkgbuild / productbuild 的分工：
#   pkgbuild   打「组件包」 —— 只是把文件铺到某个位置，没有界面；
#   productbuild 打「产品包」 —— 套上 Distribution，才有欢迎页和完成页。
# 直接发组件包也行，但没有欢迎页、装完什么都不说，用户不知道东西装哪了。
PKG="$OUT_DIR/ADL-$VERSION-macos-$ARCH.pkg"
PKDIR="$OUT_DIR/_pkg"
rm -rf "$PKDIR" "$PKG"
mkdir -p "$PKDIR/root" "$PKDIR/packages"

# 载荷只有 .app 一个。
#
# 🔴 `--install-location` 是「载荷根目录铺在哪儿」，不是「东西装到哪儿」的
# 终点。载荷根里放的是 `ADL.app`，所以这里必须是 `/Applications` —— 写成
# `/` 会把程序装到 `/ADL.app`（系统盘根目录），Finder 里根本不在「应用程序」
# 里，用户以为没装上，卸载也找不到。
#
# `ditto` 而不是 `cp -R`：和上面打 zip 时同一个理由，cp 会丢扩展属性。
ditto "$APP" "$PKDIR/root/ADL.app"

# 🔴 postinstall 必须可执行：pkgbuild 会把脚本原样塞进包，Installer 直接 exec
# 它。权限位在 Windows 上 checkout 出来常常是 644，装的时候会静默不跑清理。
chmod +x packaging/macos/pkg/scripts/postinstall

pkgbuild \
  --root "$PKDIR/root" \
  --identifier "com.kralisxc.adl" \
  --version "$VERSION" \
  --install-location /Applications \
  --scripts packaging/macos/pkg/scripts \
  "$PKDIR/packages/adl-component.pkg"

# Distribution 里的版本号和组件包文件名都是占位，这里替换成真的。
sed -e "s/__VERSION__/$VERSION/g" \
    -e "s#__COMPONENT__#adl-component#g" \
    packaging/macos/pkg/distribution.xml > "$PKDIR/distribution.xml"

productbuild \
  --distribution "$PKDIR/distribution.xml" \
  --resources packaging/macos/pkg \
  --package-path "$PKDIR/packages" \
  "$PKG"

rm -rf "$PKDIR"

echo
echo "完成：$DMG"
ls -l "$DMG"
echo "完成：$PKG"
ls -l "$PKG"
echo "（另有一份 $ZIP —— 那是给自动更新用的，不要给用户下）"
echo
echo "校验（在 Mac 上）："
echo "  installer -pkg '$PKG' -target /     # 或直接双击"
echo "  如果提示「无法验证开发者」：右键 → 打开，或"
echo "  xattr -dr com.apple.quarantine /Applications/ADL.app"
