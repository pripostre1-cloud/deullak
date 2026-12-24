"""들락 아이콘 만들기: deullak-icon.png(512×512 RGBA 원본) → deullak.ico(16~256px)와 icon64.rgba(메인 창용).
외부 라이브러리 없이 (PNG 읽기·쓰기를 직접). 사용: py -3.15 make_icon.py"""
import os
import struct
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]


def read_png(path):
    """8비트 RGBA, 인터레이스 없는 PNG만 → (너비, 높이, [행 bytes])"""
    with open(path, "rb") as f:
        d = f.read()
    assert d[:8] == b"\x89PNG\r\n\x1a\n", "PNG가 아님"
    i, idat = 8, b""
    while i < len(d):
        n = struct.unpack(">I", d[i:i + 4])[0]
        t = d[i + 4:i + 8]
        body = d[i + 8:i + 8 + n]
        if t == b"IHDR":
            w, h, depth, ctype, _, _, inter = struct.unpack(">IIBBBBB", body)
            assert depth == 8 and ctype == 6 and inter == 0, "8비트 RGBA PNG만 됩니다"
        elif t == b"IDAT":
            idat += body
        i += 12 + n
    raw = zlib.decompress(idat)
    bpp, stride = 4, w * 4
    rows, prev = [], bytearray(stride)
    for y in range(h):
        f = raw[y * (stride + 1)]
        line = bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for x in range(stride):
            a = line[x - bpp] if x >= bpp else 0
            b = prev[x]
            c = prev[x - bpp] if x >= bpp else 0
            if f == 1:
                line[x] = (line[x] + a) & 255
            elif f == 2:
                line[x] = (line[x] + b) & 255
            elif f == 3:
                line[x] = (line[x] + (a + b) // 2) & 255
            elif f == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[x] = (line[x] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        rows.append(bytes(line))
        prev = line
    return w, h, rows


def shrink(w, rows, n):
    """면적 평균으로 n×n으로 줄이기 (알파를 고려해 색이 번지지 않게)"""
    out = []
    s = w / n
    for oy in range(n):
        y0, y1 = int(oy * s), max(int(oy * s) + 1, int((oy + 1) * s))
        row = bytearray()
        for ox in range(n):
            x0, x1 = int(ox * s), max(int(ox * s) + 1, int((ox + 1) * s))
            r = g = b = a = cnt = 0
            for y in range(y0, y1):
                line = rows[y]
                for x in range(x0, x1):
                    p = line[x * 4:x * 4 + 4]
                    r += p[0] * p[3]
                    g += p[1] * p[3]
                    b += p[2] * p[3]
                    a += p[3]
                    cnt += 1
            if a:
                row += bytes((r // a, g // a, b // a, a // cnt))
            else:
                row += bytes(4)
        out.append(bytes(row))
    return out


def png(n, rows):
    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)

    raw = b"".join(b"\x00" + r for r in rows)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b""))


def write(name, data):
    with open(os.path.join(HERE, name), "wb") as f:
        f.write(data)


def main():
    w, h, rows = read_png(os.path.join(HERE, "deullak-icon.png"))
    assert w == h, "정사각형이어야 합니다"
    images = []
    for n in SIZES:
        small = shrink(w, rows, n)
        images.append(png(n, small))
        if n == 64:
            write("icon64.rgba", b"".join(small))
    out = struct.pack("<HHH", 0, 1, len(SIZES))
    off = 6 + 16 * len(SIZES)
    for n, data in zip(SIZES, images):
        out += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(data), off)
        off += len(data)
    out += b"".join(images)
    write("deullak.ico", out)
    print("deullak.ico", len(out), "bytes, icon64.rgba", 64 * 64 * 4, "bytes")


main()
