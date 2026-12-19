#!/usr/bin/env python3
"""生成 rust-task 的 Windows 图标（assets/icon.ico）。

设计：深炭圆角底 + 青柠色沙漏。
- 沙漏 = 定时/倒计时，是「调度器」最直接的图形语义；两片实心三角上下对顶，
  纯剪影、无细节，16px 下仍然认得出，比齿轮环更干净；
- 底色取面板 UI 同款近黑暖灰（#18181B），强调色用青柠 #A3E635，全图不含蓝色；
- 全程 4x 超采样后按块平均降采样，边缘自带抗锯齿，不依赖任何第三方库；
- 小尺寸（<=32）把沙漏的圆角外扩加粗一点，避免 16px 下三角边被采样吃掉。

用法：python tools/gen_icon.py
产物：assets/icon.ico（16/24/32/48/64/128/256）、assets/icon-256.png（预览）
"""

import math
import os
import struct
import zlib

SIZES = [16, 24, 32, 48, 64, 128, 256]
SS = 4  # 超采样倍数（每像素 SS x SS 个子采样）
BASE = 256.0  # 设计稿坐标基准

# ── 配色 ──────────────────────────────────────────────────────────
BG_INNER = (0.110, 0.110, 0.122)  # #1C1C1F
BG_OUTER = (0.071, 0.071, 0.078)  # #121214
SAND_TOP = (0.706, 0.925, 0.286)  # #B4EC4A
SAND_BOTTOM = (0.561, 0.800, 0.165)  # #8FCC2A

# ── 沙漏几何（256 基准，上下三角尖端相对） ─────────────────────────
TRI_UP = ((86.0, 71.0), (170.0, 71.0), (128.0, 132.0))
TRI_DOWN = ((86.0, 185.0), (170.0, 185.0), (128.0, 124.0))
ROUND_NORMAL = 6.0  # 圆角外扩（≈ 设计稿 stroke-width 12 的一半）
ROUND_SMALL = 7.5  # <=32px 时略加粗
SMALL_ZOOM = 1.08  # <=32px 时整体放大，抵掉细腰在低分辨率下的损耗
SAND_SPAN = (65.0, 191.0)  # 沙漏纵向范围，用于渐变取色


def clamp01(value):
    return 0.0 if value < 0.0 else (1.0 if value > 1.0 else value)


def lerp(a, b, t):
    return a + (b - a) * t


def mix(c1, c2, t):
    t = clamp01(t)
    return (lerp(c1[0], c2[0], t), lerp(c1[1], c2[1], t), lerp(c1[2], c2[2], t))


def sd_round_box(px, py, half, radius):
    """圆角矩形有向距离（中心在原点）。"""
    qx = abs(px) - (half - radius)
    qy = abs(py) - (half - radius)
    outside = math.hypot(max(qx, 0.0), max(qy, 0.0))
    inside = min(max(qx, qy), 0.0)
    return outside + inside - radius


def sd_segment(px, py, ax, ay, bx, by, radius):
    """胶囊（圆头线段）有向距离。"""
    pax, pay = px - ax, py - ay
    bax, bay = bx - ax, by - ay
    denom = bax * bax + bay * bay
    t = 0.0 if denom == 0 else clamp01((pax * bax + pay * bay) / denom)
    return math.hypot(pax - bax * t, pay - bay * t) - radius


def _side(ax, ay, bx, by, px, py):
    """点相对有向边 a->b 的叉积符号。"""
    return (bx - ax) * (py - ay) - (by - ay) * (px - ax)


def in_triangle(x, y, tri):
    (ax, ay), (bx, by), (cx, cy) = tri
    d1 = _side(ax, ay, bx, by, x, y)
    d2 = _side(bx, by, cx, cy, x, y)
    d3 = _side(cx, cy, ax, ay, x, y)
    return not ((d1 < 0 or d2 < 0 or d3 < 0) and (d1 > 0 or d2 > 0 or d3 > 0))


def in_hourglass(x, y, round_r):
    """三角形内部 ∪ 三条边的圆头胶囊 = 圆角实心三角（等价 SVG round join）。"""
    for tri in (TRI_UP, TRI_DOWN):
        if in_triangle(x, y, tri):
            return True
        for i in range(3):
            ax, ay = tri[i]
            bx, by = tri[(i + 1) % 3]
            if sd_segment(x, y, ax, ay, bx, by, round_r) <= 0:
                return True
    return False


def sample(x, y, simple):
    """返回 (r, g, b)，不在图标内返回 None。坐标已是 0..256 设计稿空间。"""
    dx, dy = x - 128.0, y - 128.0

    # 底板：圆角方形 + 左上到右下的深色渐变
    if sd_round_box(dx, dy, 120.0, 58.0) > 0:
        return None
    background = mix(BG_INNER, BG_OUTER, (x + y) / (2 * BASE))

    # 沙漏：先做包围盒剔除，省掉绝大多数采样点的三角形判定
    if 72.0 <= x <= 184.0 and 60.0 <= y <= 196.0:
        # 小尺寸把沙漏按中心轻微放大，并用一段粗胶囊垫住腰身，
        # 否则 16px 下腰部只剩半个像素，会糊成「工」字形。
        gx, gy = x, y
        if simple:
            gx = 128.0 + (x - 128.0) / SMALL_ZOOM
            gy = 128.0 + (y - 128.0) / SMALL_ZOOM
        hit = in_hourglass(gx, gy, ROUND_SMALL if simple else ROUND_NORMAL)
        if not hit and simple:
            hit = sd_segment(gx, gy, 128.0, 122.0, 128.0, 134.0, 9.0) <= 0
        if hit:
            t = (gy - SAND_SPAN[0]) / (SAND_SPAN[1] - SAND_SPAN[0])
            return mix(SAND_TOP, SAND_BOTTOM, t)

    return background


def render(size):
    """按目标尺寸渲染 RGBA（4x 超采样 + 块平均）。"""
    scale = size * SS / BASE
    samples = size * SS
    simple = size <= 32

    # 先画超采样画布
    buffer = bytearray(samples * samples * 4)
    index = 0
    for sy in range(samples):
        y = (sy + 0.5) / scale
        for sx in range(samples):
            x = (sx + 0.5) / scale
            color = sample(x, y, simple)
            if color is not None:
                buffer[index] = int(clamp01(color[0]) * 255 + 0.5)
                buffer[index + 1] = int(clamp01(color[1]) * 255 + 0.5)
                buffer[index + 2] = int(clamp01(color[2]) * 255 + 0.5)
                buffer[index + 3] = 255
            index += 4

    # 降采样：SS x SS 块取平均（alpha 加权，避免边缘发黑）
    out = bytearray(size * size * 4)
    block = samples // size
    for oy in range(size):
        for ox in range(size):
            r = g = b = a = 0
            for by in range(block):
                base = ((oy * block + by) * samples + ox * block) * 4
                for bx in range(block):
                    i = base + bx * 4
                    alpha = buffer[i + 3]
                    r += buffer[i] * alpha
                    g += buffer[i + 1] * alpha
                    b += buffer[i + 2] * alpha
                    a += alpha
            o = (oy * size + ox) * 4
            if a == 0:
                continue
            out[o] = min(255, round(r / a))
            out[o + 1] = min(255, round(g / a))
            out[o + 2] = min(255, round(b / a))
            out[o + 3] = min(255, round(a / (block * block)))
    return out


def png_bytes(width, height, rgba):
    def chunk(tag, data):
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    raw = b"".join(
        b"\x00" + bytes(rgba[y * width * 4 : (y + 1) * width * 4]) for y in range(height)
    )
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )


def dib_bytes(size, rgba):
    """32bpp BMP（ICO 内嵌格式，无文件头，高度翻倍，附全零 AND mask）。"""
    header = struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, 0, 0, 0, 0, 0)
    rows = []
    for y in range(size - 1, -1, -1):
        row = bytearray()
        for x in range(size):
            i = (y * size + x) * 4
            row += bytes((rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]))
        rows.append(bytes(row))
    mask_stride = ((size + 31) // 32) * 4
    return header + b"".join(rows) + b"\x00" * (mask_stride * size)


def main():
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    assets = os.path.join(root, "assets")
    os.makedirs(assets, exist_ok=True)

    blobs = []
    for size in SIZES:
        rgba = render(size)
        # 大尺寸用 PNG 压缩（Vista+ 支持），小尺寸用 DIB 兼容性最好
        blobs.append((size, png_bytes(size, size, rgba) if size >= 128 else dib_bytes(size, rgba)))
        if size == 256:
            with open(os.path.join(assets, "icon-256.png"), "wb") as handle:
                handle.write(png_bytes(size, size, rgba))

    offset = 6 + 16 * len(blobs)
    entries = b""
    payload = b""
    for size, blob in blobs:
        dimension = 0 if size == 256 else size
        entries += struct.pack(
            "<BBBBHHII", dimension, dimension, 0, 0, 1, 32, len(blob), offset
        )
        offset += len(blob)
        payload += blob

    ico = struct.pack("<HHH", 0, 1, len(blobs)) + entries + payload
    path = os.path.join(assets, "icon.ico")
    with open(path, "wb") as handle:
        handle.write(ico)
    print(f"wrote {path} ({len(ico)} bytes, {len(blobs)} sizes)")


if __name__ == "__main__":
    main()
