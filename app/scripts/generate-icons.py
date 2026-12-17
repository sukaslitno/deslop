"""Generate bundled icons from the supplied artwork (requires Pillow and pnpm)."""

import math
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile

from PIL import Image, ImageChops, ImageDraw, ImageFilter


CANVAS_SIZE = 1024
MACOS_BOX_SIZE = 824  # Apple macOS HIG icon grid (824x824 inside 1024x1024)
CORNER_RADIUS_RATIO = 0.225  # 185.4px at 824px (Big Sur-Sequoia HIG; fits inside Tahoe mask)
DRIVE_WIDTH_RATIO = 624 / 824  # ~75.7% of the squircle width

BG_TOP_RGB = (17, 22, 27)  # #11161B
BG_BOTTOM_RGB = (6, 8, 11)  # #06080B
GLOW_RGB = (104, 208, 237)  # #68D0ED (matches source artwork LEDs)
GLOW_ALPHA = 0.08
GLOW_RADIUS_RATIO = 0.48
GLOW_CENTER_Y_RATIO = 0.52

RIM_STROKE_PX = 1.5  # At 824px; keeps edge crisp on dark UIs without clashing with Tahoe glass
RIM_TOP_ALPHA = 0.12
RIM_BOTTOM_ALPHA = 0.04

# Legacy @1x 16x16 and 32x32 ICNS chunks trigger macOS 26 Tahoe's white squircle
# plate at @1x small sizes; omitting them makes IconServices downscale ic11/ic12 PNGs.
STRIPPED_ICNS_TAGS = frozenset({b"is32", b"s8mk", b"il32", b"l8mk", b"ic04", b"ic05"})
TRACKED_ICONS = ("32x32.png", "128x128.png", "128x128@2x.png", "icon.icns", "icon.ico")
MACOS_ICON_FILES = ("32x32.png", "128x128.png", "128x128@2x.png", "icon.icns")


def extract_drive(source_path: Path) -> Image.Image:
    """Extract the drive from an opaque black canvas with clean 1px anti-aliasing."""
    artwork = Image.open(source_path).convert("RGBA")
    if artwork.getpixel((0, 0)) != (0, 0, 0, 255):
        bounds = artwork.getchannel("A").getbbox()
        if bounds is None:
            raise ValueError("The source icon is empty")
        return artwork.crop(bounds)

    # Remove only pure black connected to the outside corner; keep enclosed dark parts.
    filled = artwork.copy()
    ImageDraw.floodfill(filled, (0, 0), (0, 0, 0, 0), thresh=0)
    bounds = filled.getchannel("A").getbbox()
    if bounds is None:
        raise ValueError("The source icon is empty")

    x0, y0, x1, y1 = bounds
    crop = filled.crop(
        (max(0, x0 - 2), max(0, y0 - 2), min(artwork.width, x1 + 2), min(artwork.height, y1 + 2))
    )
    width, height = crop.size
    alpha = crop.getchannel("A")
    eroded = alpha.filter(ImageFilter.MinFilter(3))
    border = ImageChops.subtract(alpha, eroded)

    # Un-premultiply the 1px outer perimeter against the brightest adjacent interior pixel
    # so slanted anti-aliased edges blend smoothly over any dark plate without jaggies.
    r, g, b, _ = crop.split()
    peak = ImageChops.lighter(ImageChops.lighter(r, g), b)
    nbr_peak = ImageChops.multiply(peak, eroded).filter(ImageFilter.MaxFilter(3)).tobytes()
    nbr_r = ImageChops.multiply(r, eroded).filter(ImageFilter.MaxFilter(3)).tobytes()
    nbr_g = ImageChops.multiply(g, eroded).filter(ImageFilter.MaxFilter(3)).tobytes()
    nbr_b = ImageChops.multiply(b, eroded).filter(ImageFilter.MaxFilter(3)).tobytes()
    peak_bytes = peak.tobytes()
    border_bytes = border.tobytes()
    pixels = bytearray(crop.tobytes())

    for idx, is_border in enumerate(border_bytes):
        if is_border:
            local_max = nbr_peak[idx]
            val = peak_bytes[idx]
            if local_max > val:
                offset = idx * 4
                pixels[offset] = nbr_r[idx]
                pixels[offset + 1] = nbr_g[idx]
                pixels[offset + 2] = nbr_b[idx]
                pixels[offset + 3] = round(255 * val / local_max)

    cleaned = Image.frombytes("RGBA", (width, height), bytes(pixels))
    tight = cleaned.getchannel("A").getbbox()
    if tight is None:
        raise ValueError("The source icon is empty")
    return cleaned.crop(tight)


def _cubic_bezier(p0: tuple[float, float], p1: tuple[float, float], p2: tuple[float, float], p3: tuple[float, float], steps: int = 40) -> list[tuple[float, float]]:
    points: list[tuple[float, float]] = []
    for i in range(steps + 1):
        t = i / steps
        mt = 1.0 - t
        points.append(
            (
                mt**3 * p0[0] + 3 * mt**2 * t * p1[0] + 3 * mt * t**2 * p2[0] + t**3 * p3[0],
                mt**3 * p0[1] + 3 * mt**2 * t * p1[1] + 3 * mt * t**2 * p2[1] + t**3 * p3[1],
            )
        )
    return points


def continuous_rrect_mask(size: int, box_size: float, radius: float, supersample: int = 4) -> Image.Image:
    """Render an Apple continuous-corner rounded rectangle mask via supersampled BOX filtering."""
    scaled_size = size * supersample
    origin = (size - box_size) / 2.0 * supersample
    span = box_size * supersample - 1.0
    k = radius * supersample

    # Standard Apple continuous corner cubic Bezier segments (top-left quadrant).
    c1 = _cubic_bezier(
        (0.0, 1.52866483 * k),
        (0.0, 1.08849323 * k),
        (0.0, 0.86840689 * k),
        (0.06699342 * k, 0.63149399 * k),
    )
    c2 = _cubic_bezier(
        (0.06699342 * k, 0.63149399 * k),
        (0.16906013 * k, 0.37282392 * k),
        (0.37282392 * k, 0.16906013 * k),
        (0.63149399 * k, 0.06699342 * k),
    )
    c3 = _cubic_bezier(
        (0.63149399 * k, 0.06699342 * k),
        (0.86840689 * k, 0.0),
        (1.08849323 * k, 0.0),
        (1.52866483 * k, 0.0),
    )
    tl = c1 + c2[1:] + c3[1:]
    polygon = (
        [(origin + u, origin + v) for u, v in tl]
        + [(origin + span - v, origin + u) for u, v in tl]
        + [(origin + span - u, origin + span - v) for u, v in tl]
        + [(origin + v, origin + span - u) for u, v in tl]
    )
    mask = Image.new("L", (scaled_size, scaled_size), 0)
    ImageDraw.Draw(mask).polygon(polygon, fill=255)
    return mask.resize((size, size), Image.Resampling.BOX)


def render_background(size: int, box_size: float) -> Image.Image:
    """Create the dark vertical gradient with a subtle ambient cyan glow behind the drive."""
    inset = (size - box_size) / 2.0
    strip = bytearray(size * 3)
    for y in range(size):
        t = max(0.0, min(1.0, (y - inset) / max(1.0, box_size - 1.0)))
        offset = y * 3
        strip[offset] = round(BG_TOP_RGB[0] * (1.0 - t) + BG_BOTTOM_RGB[0] * t)
        strip[offset + 1] = round(BG_TOP_RGB[1] * (1.0 - t) + BG_BOTTOM_RGB[1] * t)
        strip[offset + 2] = round(BG_TOP_RGB[2] * (1.0 - t) + BG_BOTTOM_RGB[2] * t)
    bg = Image.frombytes("RGB", (1, size), bytes(strip)).resize((size, size), Image.Resampling.BILINEAR).convert("RGBA")

    grid = 256
    glow_radius = GLOW_RADIUS_RATIO * (box_size / size)
    glow_cy = (inset + box_size * GLOW_CENTER_Y_RATIO) / size
    inv_r2 = 2.2 / (glow_radius * glow_radius)
    glow_bytes = bytearray(grid * grid)
    for y in range(grid):
        ny = y / (grid - 1) - glow_cy
        ny2 = ny * ny
        row = y * grid
        for x in range(grid):
            nx = x / (grid - 1) - 0.5
            glow_bytes[row + x] = round(255 * math.exp(-(nx * nx + ny2) * inv_r2) * GLOW_ALPHA)
    glow_mask = Image.frombytes("L", (grid, grid), bytes(glow_bytes)).resize((size, size), Image.Resampling.BICUBIC)
    glow = Image.new("RGBA", (size, size), GLOW_RGB + (0,))
    glow.putalpha(glow_mask)
    bg.alpha_composite(glow)
    return bg


def render_icon(drive: Image.Image, box_size: int) -> Image.Image:
    """Composite the drive onto a masked dark continuous-corner squircle plate."""
    plate = render_background(CANVAS_SIZE, box_size)
    drive_width = round(box_size * DRIVE_WIDTH_RATIO)
    drive_height = round(drive.height * drive_width / drive.width)
    scaled_drive = drive.resize((drive_width, drive_height), Image.Resampling.LANCZOS)
    plate.alpha_composite(
        scaled_drive,
        ((CANVAS_SIZE - drive_width) // 2, (CANVAS_SIZE - drive_height) // 2),
    )

    radius = box_size * CORNER_RADIUS_RATIO
    outer_mask = continuous_rrect_mask(CANVAS_SIZE, box_size, radius)
    canvas = Image.new("RGBA", (CANVAS_SIZE, CANVAS_SIZE), (0, 0, 0, 0))
    canvas.paste(plate, (0, 0), outer_mask)

    stroke = RIM_STROKE_PX * (box_size / MACOS_BOX_SIZE)
    inner_box = box_size - 2.0 * stroke
    inner_mask = continuous_rrect_mask(CANVAS_SIZE, inner_box, inner_box * CORNER_RADIUS_RATIO)
    ring = ImageChops.subtract(outer_mask, inner_mask)
    inset = (CANVAS_SIZE - box_size) / 2.0
    fade = bytearray(CANVAS_SIZE)
    for y in range(CANVAS_SIZE):
        t = max(0.0, min(1.0, (y - inset) / max(1.0, box_size - 1.0)))
        fade[y] = round(255 * (RIM_TOP_ALPHA * (1.0 - t) + RIM_BOTTOM_ALPHA * t))
    fade_img = Image.frombytes("L", (1, CANVAS_SIZE), bytes(fade)).resize(
        (CANVAS_SIZE, CANVAS_SIZE), Image.Resampling.BILINEAR
    )
    rim = Image.new("RGBA", (CANVAS_SIZE, CANVAS_SIZE), (255, 255, 255, 0))
    rim.putalpha(ImageChops.multiply(ring, fade_img))
    canvas.alpha_composite(rim)
    return canvas


def strip_legacy_small_icns_chunks(icns_path: Path) -> None:
    """Remove legacy @1x 16x16/32x32 chunks and sort remaining PNG chunks deterministically."""
    data = icns_path.read_bytes()
    if data[:4] != b"icns":
        raise ValueError(f"Unexpected ICNS header in {icns_path}")
    kept: list[tuple[bytes, bytes]] = []
    offset = 8
    while offset < len(data):
        if offset + 8 > len(data):
            raise ValueError(f"Truncated ICNS chunk header at offset {offset}")
        tag = data[offset : offset + 4]
        chunk_size = struct.unpack(">I", data[offset + 4 : offset + 8])[0]
        if chunk_size < 8 or offset + chunk_size > len(data):
            raise ValueError(f"Invalid ICNS chunk size {chunk_size} at offset {offset}")
        if tag not in STRIPPED_ICNS_TAGS:
            kept.append((tag, data[offset : offset + chunk_size]))
        offset += chunk_size
    kept.sort(key=lambda item: item[0])
    body = b"".join(chunk for _, chunk in kept)
    icns_path.write_bytes(b"icns" + struct.pack(">I", 8 + len(body)) + body)


def main() -> None:
    app = Path(__file__).resolve().parents[1]
    source = app.parent / "deslop icon.png"
    icons_dir = app / "src-tauri/icons"
    master_path = app / "app-icon.png"

    drive = extract_drive(source)
    macos_icon = render_icon(drive, MACOS_BOX_SIZE)
    macos_icon.save(master_path, optimize=True)

    # Full-bleed continuous squircle fills Windows taskbar icons and browser favicons
    # cleanly without macOS's outer 100px drop-shadow margin.
    compact_icon = render_icon(drive, CANVAS_SIZE)

    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        macos_out = tmp_path / "macos"
        compact_master = tmp_path / "compact-icon.png"
        compact_out = tmp_path / "compact"
        macos_out.mkdir()
        compact_out.mkdir()
        compact_icon.save(compact_master, optimize=True)

        subprocess.run(["pnpm", "tauri", "icon", str(master_path), "-o", str(macos_out)], cwd=app, check=True)
        subprocess.run(["pnpm", "tauri", "icon", str(compact_master), "-o", str(compact_out)], cwd=app, check=True)

        strip_legacy_small_icns_chunks(macos_out / "icon.icns")

        icons_dir.mkdir(parents=True, exist_ok=True)
        for name in MACOS_ICON_FILES:
            shutil.copyfile(macos_out / name, icons_dir / name)
        shutil.copyfile(compact_out / "icon.ico", icons_dir / "icon.ico")
        shutil.copyfile(compact_out / "128x128.png", app / "public/favicon.png")

    for entry in icons_dir.iterdir():
        if entry.name not in TRACKED_ICONS:
            if entry.is_dir():
                shutil.rmtree(entry)
            else:
                entry.unlink()

    print("Updated app-icon.png, native bundle icons, and favicon.png")


if __name__ == "__main__":
    main()
