"""Draws the ClearView app icon (assets/icon.png, 1024x1024) and derives the
macOS .icns and Windows .ico from it.  Run: python3 assets/make_icon.py"""
import os, subprocess, shutil, math
from PIL import Image, ImageDraw, ImageFilter

S = 2048  # draw at 2x, downsample for smooth edges
HERE = os.path.dirname(os.path.abspath(__file__))

def lerp(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(len(a)))

def squircle_mask(size, inset, radius):
    m = Image.new("L", (size, size), 0)
    ImageDraw.Draw(m).rounded_rectangle([inset, inset, size - inset, size - inset], radius=radius, fill=255)
    return m

# Background: diagonal gradient, deep indigo -> teal.
bg = Image.new("RGBA", (S, S))
top, bottom = (24, 32, 92, 255), (14, 150, 170, 255)
px = bg.load()
for y in range(S):
    for x in range(S):
        t = min(1.0, max(0.0, (x * 0.35 + y * 0.65) / S))
        px[x, y] = lerp(top, bottom, t)

# macOS icon grid: 824/1024 content with ~185/1024 corner radius.
inset, radius = int(S * 100 / 1024), int(S * 185 / 1024)
icon = Image.new("RGBA", (S, S), (0, 0, 0, 0))
shadow = Image.new("RGBA", (S, S), (0, 0, 0, 0))
ImageDraw.Draw(shadow).rounded_rectangle([inset, inset + 24, S - inset, S - inset + 24], radius=radius, fill=(0, 0, 0, 110))
shadow = shadow.filter(ImageFilter.GaussianBlur(30))
icon.alpha_composite(shadow)
icon.paste(bg, (0, 0), squircle_mask(S, inset, radius))

cx, cy, r = S // 2, S // 2 + 10, int(S * 0.27)
d = ImageDraw.Draw(icon)

# Lens: left half dull (before), right half bright (after).
lens = Image.new("RGBA", (S, S), (0, 0, 0, 0))
ld = ImageDraw.Draw(lens)
ld.ellipse([cx - r, cy - r, cx + r, cy + r], fill=(255, 255, 255, 255))
left = Image.new("RGBA", (S, S), (0, 0, 0, 0))
ImageDraw.Draw(left).rectangle([0, 0, cx, S], fill=(255, 255, 255, 255))
dull = Image.new("RGBA", (S, S), (92, 104, 128, 255))
bright = Image.new("RGBA", (S, S))
bp = bright.load()
for y in range(cy - r, cy + r + 1):
    for x in range(cx, cx + r + 1):
        t = (y - (cy - r)) / (2 * r)
        bp[x, y] = lerp((255, 214, 92, 255), (255, 110, 120, 255), t)
inner = Image.new("RGBA", (S, S), (0, 0, 0, 0))
inner.paste(bright, (0, 0), lens)
inner.paste(dull, (0, 0), Image.composite(lens, Image.new("RGBA", (S, S)), left.split()[3]))
icon.alpha_composite(inner)

# Play triangle on top, half grey / half white.
tw = int(r * 0.95)
tri = [(cx - tw * 0.38, cy - tw * 0.55), (cx - tw * 0.38, cy + tw * 0.55), (cx + tw * 0.62, cy)]
tri_img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
ImageDraw.Draw(tri_img).polygon(tri, fill=(255, 255, 255, 255))
tl = Image.new("RGBA", (S, S), (0, 0, 0, 0))
tl.paste(Image.new("RGBA", (S, S), (190, 196, 210, 255)), (0, 0), Image.composite(tri_img, Image.new("RGBA", (S, S)), left.split()[3]))
right_mask = Image.eval(left.split()[3], lambda v: 255 - v)
tl.paste(Image.new("RGBA", (S, S), (255, 255, 255, 255)), (0, 0), Image.composite(tri_img, Image.new("RGBA", (S, S)), right_mask))
icon.alpha_composite(tl)

# Divider + lens ring.
d.line([(cx, cy - r + 6), (cx, cy + r - 6)], fill=(255, 255, 255, 235), width=14)
ring = int(S * 0.028)
d.ellipse([cx - r - ring // 2, cy - r - ring // 2, cx + r + ring // 2, cy + r + ring // 2], outline=(255, 255, 255, 255), width=ring)

# Sparkle (clarity) top right of the lens.
sx, sy, sr = cx + int(r * 0.98), cy - int(r * 0.98), int(S * 0.075)
pts = []
for i in range(8):
    a = math.pi / 4 * i - math.pi / 2
    rr = sr if i % 2 == 0 else sr * 0.28
    pts.append((sx + rr * math.cos(a), sy + rr * math.sin(a)))
d.polygon(pts, fill=(255, 255, 255, 255))

out = icon.resize((1024, 1024), Image.LANCZOS)
out.save(os.path.join(HERE, "icon.png"))

# Windows .ico
out.save(os.path.join(HERE, "icon.ico"), sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])

# macOS .icns
iconset = os.path.join(HERE, "icon.iconset")
shutil.rmtree(iconset, ignore_errors=True)
os.makedirs(iconset)
for sz in [16, 32, 128, 256, 512]:
    out.resize((sz, sz), Image.LANCZOS).save(os.path.join(iconset, f"icon_{sz}x{sz}.png"))
    out.resize((sz * 2, sz * 2), Image.LANCZOS).save(os.path.join(iconset, f"icon_{sz}x{sz}@2x.png"))
if shutil.which("iconutil"):
    subprocess.run(["iconutil", "-c", "icns", iconset, "-o", os.path.join(HERE, "icon.icns")], check=True)
shutil.rmtree(iconset)
print("wrote icon.png, icon.ico, icon.icns")
