"""从四份 SVG 母版重建 Unbezel 品牌资源。仅离线导出时需要 Python。"""
from io import BytesIO
from pathlib import Path
from xml.etree import ElementTree

from PIL import Image
from resvg_py import svg_to_bytes

ROOT = Path(__file__).resolve().parent
BLUE, INK, WHITE = "#284EF5", "#14161C", "#FFFFFF"


def source(name):
    svg = ElementTree.parse(ROOT / "logo" / f"{name}.svg")
    return svg.find("{*}path").attrib["d"]


MARK = source("symbol")
REVERSE = source("symbol-white")
SMALL = source("symbol-small")
WORD = source("wordmark-black")


def save(name, data):
    path = ROOT / name
    path.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(data, str):
        path.write_text(data.rstrip() + "\n", encoding="utf-8", newline="\n")
    else:
        data.save(path, optimize=True)


def path(d, color, transform=""):
    attr = f' transform="{transform}"' if transform else ""
    return f'<path fill="{color}" fill-rule="evenodd"{attr} d="{d}"/>'


def svg(box, shape, title="Unbezel"):
    return f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{box}" role="img">\n  <title>{title}</title>\n  {shape}\n</svg>'


def render(art, width, opaque=False):
    # 超采样，尤其要保留小图标的指针和右侧开口。
    factor = 4 if width <= 512 else 2
    raw = svg_to_bytes(svg_string=art, width=width * factor, skip_system_fonts=True)
    image = Image.open(BytesIO(raw)).convert("RGB" if opaque else "RGBA")
    return image.resize((width, round(image.height / factor)), Image.Resampling.LANCZOS)


def logos():
    for suffix, fg, text in [("", BLUE, INK), ("-black", "#000000", "#000000"), ("-white", WHITE, WHITE)]:
        mark = REVERSE if suffix == "-white" else MARK
        symbol = svg("0 0 256 256", path(mark, fg))
        if suffix == "-black":
            save("logo/symbol-black.svg", symbol)
        else:
            save(f"logo/wordmark{suffix}.svg", svg("212 48 583 147", path(WORD, text)))
        horizontal = svg("0 0 795 256", path(mark, fg, "translate(14 35) scale(.67)") + "\n  " + path(WORD, text))
        stacked = svg("0 0 600 528", path(mark, fg, "translate(108 6) scale(1.5)") +
                      "\n  " + path(WORD, text, "translate(-203.5 333)"))
        for name, art in [("horizontal", horizontal), ("stacked", stacked)]:
            save(f"logo/{name}{suffix}.svg", art)
        for name, art, width in [("symbol", symbol, 1024), ("horizontal", horizontal, 1590), ("stacked", stacked, 1200)]:
            save(f"png/{name}{suffix}.png", render(art, width))


def tile(radius=0, scale=.695, small=False):
    pad = (1 - scale) * 128
    bg = f'<rect width="256" height="256" rx="{radius}" fill="white"/>'
    return svg("0 0 256 256", bg + path(SMALL if small else MARK, BLUE,
               f"translate({pad:g} {pad:g}) scale({scale:g})"))


def ico(name, sizes):
    images = [render(tile(56, .83 if n <= 32 else .695, n <= 24), n) for n in sizes]
    images[-1].save(ROOT / name, sizes=[img.size for img in images], append_images=images[:-1])


def desktop():
    art = tile(58)
    save("desktop/unbezel.svg", art)
    for n in (32, 48, 128, 256, 512):
        save(f"desktop/unbezel-{n}.png", render(tile(56, .83) if n == 32 else art, n))
    ico("desktop/unbezel.ico", (16, 20, 24, 32, 40, 48, 64, 128, 256))
    # macOS 画布预留外沿，避免在 Dock 中显得过大。
    # Pillow 的默认 ICNS 导出会跳过 16 和 32 px 的 1x 图层。
    def chunk(tag, data):
        return tag + (len(data) + 8).to_bytes(4, "big") + data

    layers = []
    for tag, n in [(b"icp4", 16), (b"ic11", 32), (b"icp5", 32), (b"ic12", 64),
                   (b"ic07", 128), (b"ic13", 256), (b"ic08", 256), (b"ic14", 512),
                   (b"ic09", 512), (b"ic10", 1024)]:
        mac = tile(58, .83, True) if n <= 32 else art
        mac = mac.replace('viewBox="0 0 256 256"', 'viewBox="-32 -32 320 320"')
        buf = BytesIO()
        render(mac, n).save(buf, format="PNG")
        layers.append(chunk(tag, buf.getvalue()))
    (ROOT / "desktop/unbezel.icns").write_bytes(chunk(b"icns", b"".join(layers)))
    for n in (16, 20, 24, 32, 48):
        for shade, color in (("black", "#000000"), ("white", WHITE)):
            cut = SMALL if n <= 20 else (REVERSE if color == WHITE else MARK)
            save(f"tray/{shade}-{n}.png", render(svg("0 0 256 256", path(cut, color)), n))
    for suffix, n in (("", 18), ("@2x", 36)):
        save(f"tray/UnbezelTemplate{suffix}.png", render(svg("0 0 256 256", path(SMALL, "#000000")), n))


def web_and_mobile():
    save("web/favicon.svg", tile(56, .83, True))
    ico("web/favicon.ico", (16, 32, 48))
    save("web/apple-touch-icon.png", render(tile(), 180, True))
    for n in (192, 512):
        save(f"web/icon-{n}.png", render(tile(), n, True))
    save("web/maskable-512.png", render(tile(scale=.60), 512, True))
    save("mobile/AppIcon-1024.png", render(tile(), 1024, True))
    save("mobile/android/play-store.png", render(tile(), 512, True))
    # 前景图形完整落在 108 dp 画布中央的安全圆内。
    base = "mobile/android/res"
    save(f"{base}/drawable/unbezel_foreground.xml", f"""<vector xmlns:android="http://schemas.android.com/apk/res/android"
    android:width="108dp" android:height="108dp"
    android:viewportWidth="512" android:viewportHeight="512">
    <group android:translateX="128" android:translateY="128">
        <path android:fillColor="{BLUE}" android:pathData="{MARK}"/>
    </group>
</vector>""")
    save(f"{base}/mipmap-anydpi-v26/unbezel.xml", """<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android">
    <background android:drawable="@android:color/white"/>
    <foreground android:drawable="@drawable/unbezel_foreground"/>
</adaptive-icon>""")
    for density, n in zip(("mdpi", "hdpi", "xhdpi", "xxhdpi", "xxxhdpi"), (48, 72, 96, 144, 192)):
        save(f"{base}/mipmap-{density}/unbezel.png", render(tile(58), n))


def social():
    save("social/avatar.png", render(tile(scale=.64), 1024, True))
    for name, w, h in (("github", 1280, 640), ("open-graph", 1200, 630)):
        # 沿用评审稿两侧的流线，居中裁切后保留完整组合标。
        lines = "".join(f'M{-198+i*4.7:g} 370C{174+i*1.833:g} 280 {-92+i*2.444:g} 86 {88+i*4.7:g} -40'
                        for i in range(44))
        art = f'<rect width="{w}" height="{h}" fill="{BLUE}"/>'
        art += f'<g transform="scale({w/800} {h/340})" fill="none" stroke="white" stroke-width=".75" stroke-opacity=".26">'
        art += f'<path d="{lines}"/><path transform="rotate(180 400 170)" d="{lines}"/></g>'
        art += f'<g transform="translate({w/2} {h/2}) scale({w*.0007}) translate(-402 -121)">'
        art += path(REVERSE, WHITE, "translate(14 35) scale(.67)") + path(WORD, WHITE) + "</g>"
        save(f"social/{name}.png", render(svg(f"0 0 {w} {h}", art), w, True))


if __name__ == "__main__":
    logos()
    desktop()
    web_and_mobile()
    social()
