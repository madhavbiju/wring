"""Rebuilds assets/{logo.png,logo-on-light.png,icon.png,icon-macos.png,icon.icns,icon.ico} from assets/icon-source.webp.
Needs Pillow + numpy; icon.icns needs macOS (iconutil). Run: python3 scripts/build-icon.py"""
import numpy as np, subprocess, os, shutil, tempfile
from PIL import Image, ImageDraw
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "assets")
src = Image.open(f"{OUT}/icon-source.webp").convert("RGB")
# Crop to the mark (measured on the 1254px source), with a few px of margin.
a = np.asarray(src).astype(np.float32)[464-6:752+7, 324-6:929+7]
bg = np.array([12, 12, 12], np.float32)
m = a.max(2)
alpha = np.clip((m - 16) / (200 - 16), 0, 1)
safe = np.maximum(alpha, 1e-3)[..., None]
rgb = np.clip((a - bg * (1 - alpha[..., None])) / safe, 0, 255)
# Recolor the source's orange to the app accent. Pixels are orange/white blends, so shift
# each by its orange share (saturation relative to pure orange) to keep anti-aliased edges.
SRC_ORANGE = np.array([239, 109, 31], np.float32)
ACCENT = np.array([0xF2, 0x6B, 0x3A], np.float32)  # keep in sync with apply_theme() in src/ui.rs
share = np.clip((rgb.max(2) - rgb.min(2)) / (SRC_ORANGE.max() - SRC_ORANGE.min()), 0, 1)[..., None]
rgb = np.clip(rgb + share * (ACCENT - SRC_ORANGE), 0, 255)
logo = Image.fromarray(np.dstack([rgb, alpha * 255]).astype(np.uint8))
logo.save(f"{OUT}/logo.png")
# Light-theme variant: white film strip becomes near-black, the orange stays.
sat = rgb.max(2) - rgb.min(2)
dark = np.where((sat < 60)[..., None], np.array([20, 20, 22], np.float32), rgb)
Image.fromarray(np.dstack([dark, alpha * 255]).astype(np.uint8)).save(f"{OUT}/logo-on-light.png")
print("logo", logo.size)

TILE = (12, 12, 14, 255)
def icon(size, tile, radius, mark_w):
    S = 4  # supersample for smooth corners
    c = Image.new("RGBA", (size * S, size * S), (0, 0, 0, 0))
    off = (size - tile) // 2
    ImageDraw.Draw(c).rounded_rectangle([off * S, off * S, (off + tile) * S - 1, (off + tile) * S - 1], radius * S, fill=TILE)
    c = c.resize((size, size), Image.LANCZOS)
    mk = logo.resize((mark_w, round(logo.height * mark_w / logo.width)), Image.LANCZOS)
    c.alpha_composite(mk, ((size - mk.width) // 2, (size - mk.height) // 2))
    return c

# macOS: Apple's grid puts an 824px tile on a 1024 canvas.
mac = icon(1024, 824, 185, round(824 * 0.58))
mac.save(f"{OUT}/icon-macos.png")
# Windows/Linux: tile fills the canvas.
full = icon(1024, 1024, 200, round(1024 * 0.58))
full.save(f"{OUT}/icon.png")

iconset = os.path.join(tempfile.mkdtemp(), "Wring.iconset"); os.mkdir(iconset)
for s in [16, 32, 128, 256, 512]:
    mac.resize((s, s), Image.LANCZOS).save(f"{iconset}/icon_{s}x{s}.png")
    mac.resize((s * 2, s * 2), Image.LANCZOS).save(f"{iconset}/icon_{s}x{s}@2x.png")
subprocess.run(["iconutil", "-c", "icns", iconset, "-o", f"{OUT}/icon.icns"], check=True)
full.save(f"{OUT}/icon.ico", sizes=[(16,16),(24,24),(32,32),(48,48),(64,64),(128,128),(256,256)])
print(os.listdir(OUT))
