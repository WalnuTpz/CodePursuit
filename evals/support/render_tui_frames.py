"""Capture terminal cell frames and render them as PNG for visual review."""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from typing import Any

from PIL import Image, ImageDraw, ImageFont
from wcwidth import wcwidth

DEFAULT_FG = (201, 205, 212)
DEFAULT_BG = (25, 27, 32)

ANSI_COLORS = {
    "black": (24, 26, 31),
    "red": (220, 112, 112),
    "green": (143, 202, 137),
    "brown": (220, 186, 113),
    "blue": (112, 164, 226),
    "magenta": (201, 137, 205),
    "cyan": (101, 214, 220),
    "white": (229, 231, 235),
    "brightblack": (106, 113, 126),
    "brightred": (242, 139, 139),
    "brightgreen": (168, 230, 160),
    "brightbrown": (230, 196, 125),
    "brightblue": (124, 175, 240),
    "brightmagenta": (224, 159, 227),
    "brightcyan": (143, 233, 237),
    "brightwhite": (255, 255, 255),
}

# Fixed terminal palettes used when reviewing captured frames.
PALETTES = {
    "dark": (DEFAULT_FG, DEFAULT_BG, ANSI_COLORS),
    "light": (
        (36, 41, 47),
        (255, 255, 255),
        {
            "black": (36, 41, 47),
            "red": (207, 34, 46),
            "green": (17, 99, 41),
            "brown": (125, 78, 0),
            "blue": (9, 105, 218),
            "magenta": (130, 80, 223),
            "cyan": (27, 124, 131),
            "white": (209, 217, 224),
            "brightblack": (87, 96, 106),
            "brightred": (164, 14, 38),
            "brightgreen": (26, 127, 55),
            "brightbrown": (154, 103, 0),
            "brightblue": (5, 80, 174),
            "brightmagenta": (102, 57, 186),
            "brightcyan": (4, 104, 118),
            "brightwhite": (246, 248, 250),
        },
    ),
}

DEFAULT_FONT_PATHS = (
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
    "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
)

# Draw common single-line box glyphs with strokes that reach cell edges.
BOX_DRAWING_CONNECTIONS = {
    "─": (True, True, False, False),
    "│": (False, False, True, True),
    "┌": (False, True, False, True),
    "┐": (True, False, False, True),
    "└": (False, True, True, False),
    "┘": (True, False, True, False),
    "├": (False, True, True, True),
    "┤": (True, False, True, True),
    "┬": (True, True, False, True),
    "┴": (True, True, True, False),
    "┼": (True, True, True, True),
}


@dataclass(frozen=True)
class Frame:
    """An immutable terminal cell snapshot."""

    index: int
    end_offset: int
    cells: tuple[tuple[Any, ...], ...]
    rows: tuple[str, ...]


def _font(path: str, size: int) -> ImageFont.FreeTypeFont:
    return ImageFont.truetype(path, size)


def _centered_baseline_offset(
    fonts: tuple[ImageFont.FreeTypeFont, ...], cell_height: int
) -> int:
    ascent = max(font.getmetrics()[0] for font in fonts)
    descent = max(font.getmetrics()[1] for font in fonts)
    return (cell_height + ascent - descent) // 2


def _draw_box_drawing(
    draw: Any,
    character: str,
    x: int,
    y: int,
    cell_width: int,
    cell_height: int,
    fill: tuple[int, int, int],
    stroke_width: int,
) -> bool:
    connections = BOX_DRAWING_CONNECTIONS.get(character)
    if connections is None:
        return False
    left, right, up, down = connections
    center_x = x + cell_width // 2
    center_y = y + cell_height // 2
    if left or right:
        draw.line(
            (
                (x if left else center_x, center_y),
                (x + cell_width - 1 if right else center_x, center_y),
            ),
            fill=fill,
            width=stroke_width,
        )
    if up or down:
        draw.line(
            (
                (center_x, y if up else center_y),
                (center_x, y + cell_height - 1 if down else center_y),
            ),
            fill=fill,
            width=stroke_width,
        )
    return True


def _snapshot(screen: Any, index: int, end_offset: int) -> Frame:
    cells = tuple(
        tuple(screen.buffer[row][column] for column in range(screen.columns))
        for row in range(screen.lines)
    )
    rows = tuple("".join(cell.data or " " for cell in row) for row in cells)
    return Frame(index=index, end_offset=end_offset, cells=cells, rows=rows)


def _rgb(
    value: str,
    *,
    default: tuple[int, int, int],
    ansi_colors: dict[str, tuple[int, int, int]],
) -> tuple[int, int, int]:
    if value == "default":
        return default
    name = value.lower()
    if name in ansi_colors:
        return ansi_colors[name]
    if len(name) == 6:
        try:
            return tuple(int(name[offset : offset + 2], 16) for offset in (0, 2, 4))
        except ValueError as error:
            raise ValueError(f"invalid pyte color {value!r}") from error
    raise ValueError(f"unsupported pyte color {value!r}")


def _draw_frame(
    frame: Frame,
    output: Path,
    *,
    palette: str = "dark",
    cell_width: int = 10,
    cell_height: int = 24,
    font_paths: tuple[str, str, str] = DEFAULT_FONT_PATHS,
    font_sizes: tuple[int, int, int] = (16, 16, 18),
) -> None:
    """Draw one captured frame using the selected terminal palette and metrics."""

    default_fg, default_bg, ansi_colors = PALETTES[palette]
    frame_rows = len(frame.cells)
    frame_columns = len(frame.cells[0]) if frame_rows else 0
    image = Image.new("RGB", (frame_columns * cell_width, frame_rows * cell_height), default_bg)
    draw = ImageDraw.Draw(image)
    regular, bold, wide_fallback = (
        _font(path, size) for path, size in zip(font_paths, font_sizes, strict=True)
    )
    baseline_offset = _centered_baseline_offset(
        (regular, bold, wide_fallback), cell_height
    )

    for row_index, row in enumerate(frame.cells):
        y = row_index * cell_height
        for column_index, cell in enumerate(row):
            x = column_index * cell_width
            foreground = _rgb(cell.fg, default=default_fg, ansi_colors=ansi_colors)
            background = _rgb(cell.bg, default=default_bg, ansi_colors=ansi_colors)
            if cell.reverse:
                foreground, background = background, foreground
            draw.rectangle((x, y, x + cell_width - 1, y + cell_height - 1), fill=background)

    for row_index, row in enumerate(frame.cells):
        y = row_index * cell_height
        for column_index, cell in enumerate(row):
            text = cell.data
            if not text:
                # pyte represents the trailing half of a wide cell with an
                # empty Char.  Its background was already painted above.
                continue
            width = max(1, wcwidth(text[0]))
            x = column_index * cell_width
            foreground = _rgb(cell.fg, default=default_fg, ansi_colors=ansi_colors)
            background = _rgb(cell.bg, default=default_bg, ansi_colors=ansi_colors)
            if cell.reverse:
                foreground, background = background, foreground
            if not _draw_box_drawing(
                draw,
                text,
                x,
                y,
                width * cell_width,
                cell_height,
                foreground,
                2 if cell.bold else 1,
            ):
                font = wide_fallback if width == 2 else bold if cell.bold else regular
                draw.text(
                    (x, y + baseline_offset),
                    text,
                    font=font,
                    fill=foreground,
                    anchor="ls",
                )
            if cell.underscore:
                draw.line((x, y + cell_height - 3, x + width * cell_width - 1, y + cell_height - 3), fill=foreground)
            if cell.strikethrough:
                draw.line((x, y + cell_height // 2, x + width * cell_width - 1, y + cell_height // 2), fill=foreground)

    output.parent.mkdir(parents=True, exist_ok=True)
    image.save(output)


def _dump_cells(frame: Frame, output: Path) -> None:
    output.write_text("\n".join(frame.rows) + "\n", encoding="utf-8")
