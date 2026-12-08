import os
import sys
from PIL import Image

res_dir = sys.argv[1]
# The icon is made from the logo in your own copy of the game.
src = Image.open(sys.argv[2]).convert("RGBA")
w, h = src.size
px = src.load()
bg = px[0, 0]

def similar(c1, c2):
    return sum(abs(a - b) for a, b in zip(c1[:3], c2[:3])) < 35

min_x, min_y, max_x, max_y = w, h, 0, 0
for y in range(h):
    for x in range(w):
        if not similar(px[x, y], bg):
            if x < min_x: min_x = x
            if y < min_y: min_y = y
            if x > max_x: max_x = x
            if y > max_y: max_y = y

pad = 4
crop = src.crop((max(0, min_x - pad), max(0, min_y - pad), min(w, max_x + pad + 1), min(h, max_y + pad + 1)))
fg_crop = crop.copy()
fpx = fg_crop.load()
cw, ch = fg_crop.size
for y in range(ch):
    for x in range(cw):
        if similar(fpx[x, y], bg):
            fpx[x, y] = (0, 0, 0, 0)

bg_color = (10, 26, 54, 255)

legacy_sizes = {
    "mipmap-mdpi": 48,
    "mipmap-hdpi": 72,
    "mipmap-xhdpi": 96,
    "mipmap-xxhdpi": 144,
    "mipmap-xxxhdpi": 192,
}
adaptive_sizes = {
    "mipmap-mdpi": 108,
    "mipmap-hdpi": 162,
    "mipmap-xhdpi": 216,
    "mipmap-xxhdpi": 324,
    "mipmap-xxxhdpi": 432,
}

for folder, sz in legacy_sizes.items():
    os.makedirs(os.path.join(res_dir, folder), exist_ok=True)
    canvas = Image.new("RGBA", (sz, sz), bg_color)
    scale = min((sz * 0.90) / cw, (sz * 0.90) / ch)
    nw, nh = max(1, int(cw * scale)), max(1, int(ch * scale))
    emblem = fg_crop.resize((nw, nh), Image.Resampling.LANCZOS)
    canvas.paste(emblem, ((sz - nw) // 2, (sz - nh) // 2), emblem)
    canvas.save(os.path.join(res_dir, folder, "ic_launcher.png"), "PNG")

for folder, sz in adaptive_sizes.items():
    fg = Image.new("RGBA", (sz, sz), (0, 0, 0, 0))
    scale = min((sz * 0.64) / cw, (sz * 0.64) / ch)
    nw, nh = max(1, int(cw * scale)), max(1, int(ch * scale))
    emblem = fg_crop.resize((nw, nh), Image.Resampling.LANCZOS)
    fg.paste(emblem, ((sz - nw) // 2, (sz - nh) // 2), emblem)
    fg.save(os.path.join(res_dir, folder, "ic_launcher_foreground.png"), "PNG")

os.makedirs(os.path.join(res_dir, "values"), exist_ok=True)
os.makedirs(os.path.join(res_dir, "mipmap-anydpi-v26"), exist_ok=True)

with open(os.path.join(res_dir, "values", "ic_launcher_background.xml"), "w", encoding="utf-8") as f:
    f.write('<?xml version="1.0" encoding="utf-8"?>\n<resources>\n    <color name="ic_launcher_background">#0A1A36</color>\n</resources>\n')

with open(os.path.join(res_dir, "mipmap-anydpi-v26", "ic_launcher.xml"), "w", encoding="utf-8") as f:
    f.write('<?xml version="1.0" encoding="utf-8"?>\n<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android">\n    <background android:drawable="@color/ic_launcher_background"/>\n    <foreground android:drawable="@mipmap/ic_launcher_foreground"/>\n</adaptive-icon>\n')

print("Generated full-bleed adaptive + legacy Pirates! launcher icons")
