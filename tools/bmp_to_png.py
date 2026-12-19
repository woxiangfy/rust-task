"""把面板渲染出的 BMP 转成 PNG，供 README 引用。

面板本身用 GDI 渲染（`cargo test --lib preview_panel -- --ignored` 会导出
`target/tmp/panel-*.bmp`），而 BMP 体积大、仓库里不适合放，所以这里用标准库
`zlib` 重新编码成 PNG——不需要 Pillow。
"""

from __future__ import annotations

import struct
import sys
import zlib
from pathlib import Path


def read_bmp(path: Path) -> tuple[int, int, bytes]:
    """读 32 位无压缩 BMP，返回 (宽, 高, RGBA 像素)。"""
    data = path.read_bytes()
    if data[:2] != b"BM":
        raise ValueError(f"{path} 不是 BMP")

    pixel_offset = struct.unpack_from("<I", data, 10)[0]
    width, height = struct.unpack_from("<ii", data, 18)
    bits = struct.unpack_from("<H", data, 28)[0]
    if bits != 32:
        raise ValueError(f"只支持 32 位 BMP，当前 {bits}")

    bottom_up = height > 0
    height = abs(height)
    stride = width * 4

    rows = []
    for row in range(height):
        offset = pixel_offset + row * stride
        line = bytearray(data[offset : offset + stride])
        # BMP 里是 BGRA，PNG 要 RGBA
        line[0::4], line[2::4] = line[2::4], line[0::4]
        rows.append(bytes(line))
    if bottom_up:
        rows.reverse()

    return width, height, b"".join(rows)


def write_png(path: Path, width: int, height: int, rgba: bytes) -> None:
    # GDI 画到 32 位 DIB 时不写 alpha（恒为 0），直接按 RGBA 存会得到一张全透明图，
    # 所以这里丢掉 alpha，输出不带透明通道的 RGB。
    rgb = bytearray(width * height * 3)
    rgb[0::3] = rgba[0::4]
    rgb[1::3] = rgba[1::4]
    rgb[2::3] = rgba[2::4]
    stride = width * 3
    # 每行前面加一个 filter 字节（0 = None）
    raw = b"".join(b"\x00" + bytes(rgb[y * stride : (y + 1) * stride]) for y in range(height))

    def chunk(kind: bytes, payload: bytes) -> bytes:
        body = kind + payload
        return struct.pack(">I", len(payload)) + body + struct.pack(">I", zlib.crc32(body))

    png = b"\x89PNG\r\n\x1a\n"
    # 颜色类型 2 = RGB（无 alpha）
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(raw, 9))
    png += chunk(b"IEND", b"")
    path.write_bytes(png)


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print("用法: python tools/bmp_to_png.py <输入.bmp> <输出.png>")
        return 2

    source, target = Path(argv[1]), Path(argv[2])
    width, height, rgba = read_bmp(source)
    target.parent.mkdir(parents=True, exist_ok=True)
    write_png(target, width, height, rgba)
    print(f"{source} -> {target} ({width}x{height}, {target.stat().st_size} 字节)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
