# Unbezel · Leap

品牌图形及其平台副本单独授权。使用前请阅读[素材许可](BRAND-LICENSE.txt)与[品牌政策](../../TRADEMARK.md)。生成脚本仍适用[项目许可](../../LICENSE)。

[打开离线预览](index.html) · [横排标志](logo/horizontal.svg) · [图形标志](logo/symbol.svg) · [GitHub 封面](social/github.png)

![Unbezel](social/github.png)

U 的右上角是一枚正在跨过屏幕边缘的指针。保留指针下方的留白，避免把两部分连起来。

## 选用标志

| 场景 | 推荐文件 | 用法 |
| --- | --- | --- |
| 首页、README、文档 | [横排](logo/horizontal.svg) · [反白](logo/horizontal-white.svg) | 建议宽度至少 112 px |
| 启动页、方形版面 | [竖排](logo/stacked.svg) · [反白](logo/stacked-white.svg) | 建议宽度至少 96 px |
| 已有品牌上下文 | [图形](logo/symbol.svg) · [字标](logo/wordmark.svg) | 正文拼写为 Unbezel，代码和命令沿用 unbezel |
| 16–20 px 托盘 | [小尺寸版](logo/symbol-small.svg) | 右侧开口更宽。优先使用 tray 目录的对应尺寸 |
| 演示文稿和不支持 SVG 的场合 | [透明 PNG](png/) | 横排 1590 × 512，竖排 1200 × 1056，图形 1024 × 1024 |
| 头像和分享 | [头像](social/avatar.png) · [GitHub](social/github.png) · [Open Graph](social/open-graph.png) | 分别为 1024 × 1024、1280 × 640、1200 × 630 |

- 标准色为钴蓝 `#284EF5`（40, 78, 245）、墨黑 `#14161C`（20, 22, 28）和白色 `#FFFFFF`。浅底用标准版，深底或钴蓝底用 `-white`，单色印刷用 `-black`。
- 标志四周至少留出一个 U 左竖笔画的宽度。独立字标按大写 U 的笔画计算。等比缩放，不旋转、拉伸、描边或替换字标字体。字标已转为路径。
- 小图标须在实际像素尺寸检查。模板图标使用透明背景，应用启动图标使用白底蓝标。

## 平台资源

| 平台 | 入口 | 说明 |
| --- | --- | --- |
| Windows | [unbezel.ico](desktop/unbezel.ico) | 内含 16、20、24、32、40、48、64、128、256 px |
| macOS | [unbezel.icns](desktop/unbezel.icns) | 16、32、128、256、512 pt 各含 1× 和 2×。菜单栏用 [Template](tray/UnbezelTemplate.png) 和 [Template@2x](tray/UnbezelTemplate@2x.png)，启用模板渲染 |
| Linux | [SVG](desktop/unbezel.svg) · [PNG](desktop/) | 提供 32、48、128、256、512 px。托盘黑白图形见 [tray](tray/) |
| iOS | [AppIcon](mobile/AppIcon-1024.png) | 无透明通道的 1024 px 方图，交给系统裁切 |
| Android | [res](mobile/android/res/) · [商店图](mobile/android/play-store.png) | 合并到应用资源目录，用 `@mipmap/unbezel`。含 API 26+ 自适应图标及五档传统图标 |
| Web | [网站图标](web/favicon.svg) · [清单](web/site.webmanifest) | 将 web 目录内容放在同一层，保持清单中的图片相对路径。已有清单时仅合并 icons 字段 |

网站示例假设资源部署到 `/brand/`。

```html
<link rel="icon" href="/brand/favicon.ico" sizes="16x16 32x32 48x48">
<link rel="icon" href="/brand/favicon.svg" type="image/svg+xml">
<link rel="apple-touch-icon" href="/brand/apple-touch-icon.png">
<link rel="manifest" href="/brand/site.webmanifest">
```

## 重新导出

资源可直接使用。仅在更改母版后需要 Python 3.10+ 和以下依赖。在本目录的独立 Python 环境中运行。

```sh
python -m pip install Pillow==12.3.0 resvg-py==0.5.0
python build.py
```

[build.py](build.py) 读取以下四份 SVG 的首条路径，保留其原有坐标系。重新导出会覆盖派生图片及 Android 资源，不修改母版、说明、HTML 或 Web 清单。品牌色调整时同时检查脚本、母版、预览页和清单。

- [标准图形](logo/symbol.svg)
- [反白图形](logo/symbol-white.svg)
- [小尺寸图形](logo/symbol-small.svg)
- [字标轮廓](logo/wordmark-black.svg)
