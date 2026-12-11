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
