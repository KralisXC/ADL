"""生成 macOS 的 .icns 图标。

图形与 `probe/make_icon.py`（Windows 的 .ico）同源：圆角方块 + 向下箭头，
配色也取自同一组常量。之所以另写一个脚本而不是复用那个，是因为 `.icns`
和 `.ico` 要的尺寸不一样：macOS 的 Retina 需要 512 和 1024，而 `.ico`
最大到 256 就够。

用法：python make_icns.py <输出 .icns 路径>
"""
import sys
from PIL import Image, ImageDraw

# 与 crates/adl-gui/src/main.rs 的 make_icon() 保持一致的配色
BG = (0x2E, 0x7D, 0x6B, 255)      # 主题 accent 深青绿
FG = (0xF2, 0xF7, 0xF6, 255)      # 近白（箭头）

# 1024/512 是 Retina 用的。macOS 自己会从这几个尺寸里挑，缺了会退化成
# 把 256 放大，Dock 里就是糊的。
SIZES = [16, 32, 64, 128, 256, 512, 1024]
SS = 4                            # 超采样倍数，缩小后边缘才不毛


def draw(size: int) -> Image.Image:
    n = size * SS
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)

    # 圆角方块。macOS 的图标习惯是"留一圈边距"，不像 Windows ico 那样铺满，
    # 所以这里缩到 92% 再居中 —— 铺满的图标在 Dock 里比别人的大一圈。
    pad = n * 0.04
    r = n * 0.22
    d.rounded_rectangle([pad, pad, n - 1 - pad, n - 1 - pad], radius=r, fill=BG)

    # 向下箭头：竖杆 + 三角头，比例与 ico 版一致（占高度的 62%，水平居中）
    cx = n / 2.0
    stem_w = n * 0.16
    stem_top = n * 0.245
    stem_bot = n * 0.50
    d.rectangle(
        [cx - stem_w / 2, stem_top, cx + stem_w / 2, stem_bot],
        fill=FG,
    )
    head_half = n * 0.245
    head_top = n * 0.455
    head_bot = n * 0.775
    d.polygon(
        [(cx - head_half, head_top), (cx + head_half, head_top), (cx, head_bot)],
        fill=FG,
    )

    return img.resize((size, size), Image.LANCZOS)


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: make_icns.py <out.icns>")
        return 2
    out = sys.argv[1]
    frames = [draw(s) for s in SIZES]
    # Pillow 的 ICNS 写入器自己会挑需要的尺寸并补齐 Retina 变体，
    # 主图给最大的那张。
    frames[-1].save(out, format="ICNS")
    print(f"saved {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
