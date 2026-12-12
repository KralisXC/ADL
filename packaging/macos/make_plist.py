"""写出 macOS 的 Info.plist（避免手写 XML 被工具的转义弄坏）。

用法：python make_plist.py <输出 Info.plist 路径> [版本号]
"""
import sys


def main() -> int:
    if len(sys.argv) not in (2, 3):
        print("usage: make_plist.py <out Info.plist> [version]")
        return 2
    out = sys.argv[1]
    version = sys.argv[2] if len(sys.argv) == 3 else "__VERSION__"

    # 用列表拼而不是三引号大块文本：缩进和换行都由自己控制，
    # 生成出来的 plist 与模板逐字节一致，diff 时看得清。
    lines = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
        '"http://www.apple.com/DTDs/PropertyList-1.0.dtd">',
        '<plist version="1.0">',
        '<dict>',
        "\t<key>CFBundleName</key>",
        "\t<string>ADL</string>",
        "\t<key>CFBundleDisplayName</key>",
        "\t<string>ADL 下载器</string>",
        "",
        "\t<!-- 必须与包里的可执行文件名一致；打包脚本把 adl-gui 拷进 MacOS/ 时保持同名。 -->",
        "\t<key>CFBundleExecutable</key>",
        "\t<string>adl-gui</string>",
        "\t<!-- 界面是中文，但包里没有 .lproj 本地化资源：直接声明 zh_CN，",
        "\t     声明成 en 的话 Finder 里右键菜单会变英文。 -->",
        "\t<key>CFBundleDevelopmentRegion</key>",
        "\t<string>zh_CN</string>",
        "",
        "\t<key>CFBundleIdentifier</key>",
        "\t<string>com.kralisxc.adl</string>",
        "\t<key>CFBundleInfoDictionaryVersion</key>",
        "\t<string>6.0</string>",
        "\t<key>CFBundlePackageType</key>",
        "\t<string>APPL</string>",
        "\t<key>CFBundleSignature</key>",
        "\t<string>????</string>",
        "",
        "\t<!-- 版本号由打包脚本按 Cargo.toml 替换。CFBundleVersion 是构建号，",
        "\t     只认数字和点，不能带 -beta 这类后缀。 -->",
        "\t<key>CFBundleShortVersionString</key>",
        f"\t<string>{version}</string>",
        "\t<key>CFBundleVersion</key>",
        f"\t<string>{version}</string>",
        "",
        "\t<key>CFBundleIconFile</key>",
        "\t<string>adl.icns</string>",
        "",
        "\t<!-- eframe/egui 走 Metal，要高分屏。Apple Silicon 的机器出厂就不低于",
        "\t     Big Sur，所以最低版本卡在 11.0。 -->",
        "\t<key>NSHighResolutionCapable</key>",
        "\t<true/>",
        "\t<key>LSMinimumSystemVersion</key>",
        "\t<string>11.0</string>",
        "\t<key>LSApplicationCategoryType</key>",
        "\t<string>public.app-category.utilities</string>",
        "",
        "\t<!-- 浏览器扩展靠这个协议把 ADL 拉起来：Windows 那侧写注册表，",
        "\t     macOS 写在 Info.plist 里，LaunchServices 会自动登记。 -->",
        "\t<key>CFBundleURLTypes</key>",
        "\t<array>",
        "\t\t<dict>",
        "\t\t\t<key>CFBundleURLName</key>",
        "\t\t\t<string>com.kralisxc.adl.url</string>",
        "\t\t\t<key>CFBundleURLSchemes</key>",
        "\t\t\t<array>",
        "\t\t\t\t<string>adl</string>",
        "\t\t\t</array>",
        "\t\t</dict>",
        "\t</array>",
        "",
        "\t<key>NSHumanReadableCopyright</key>",
        "\t<string>MIT License · KralisXC</string>",
        "",
        # 隐私权限说明（TCC）。macOS 14 起，访问受保护资源却没有对应说明串的
        # 应用会被系统**直接终止**，而且用户看不见任何提示 —— 表现就是"点了
        # 按钮闪一下程序就没了"。这里必须与 packaging/macos/Info.plist 保持
        # 完全一致（那份是模板，这份是备用生成器）。
        "\t<!-- 选目录面板 / 在访达里定位文件都要给 Finder 发 Apple Event。 -->",
        "\t<key>NSAppleEventsUsageDescription</key>",
        "\t<string>选择保存目录、或者在访达里显示下载好的文件时，需要请系统面板代为打开。</string>",
        "",
        "\t<key>NSDownloadsFolderUsageDescription</key>",
        "\t<string>下载的文件默认保存到「下载」文件夹。</string>",
        "\t<key>NSDocumentsFolderUsageDescription</key>",
        "\t<string>你可以把下载目录设成「文稿」文件夹里的位置。</string>",
        "\t<key>NSDesktopFolderUsageDescription</key>",
        "\t<string>你可以把下载目录设成「桌面」。</string>",
        "\t<key>NSRemovableVolumesUsageDescription</key>",
        "\t<string>你可以把下载目录设到 U 盘或移动硬盘上。</string>",
        "\t<key>NSNetworkVolumesUsageDescription</key>",
        "\t<string>你可以把下载目录设到网络共享位置。</string>",
        "",
        "\t<key>NSPrincipalClass</key>",
        "\t<string>NSApplication</string>",
        "\t<!-- 界面配色是我们自己画的，不要被系统强制成深色。 -->",
        "\t<key>NSRequiresAquaSystemAppearance</key>",
        "\t<false/>",
        "</dict>",
        "</plist>",
        "",
    ]
    with open(out, "w", encoding="utf-8", newline="\n") as f:
        f.write("\n".join(lines))
    print(f"saved {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
