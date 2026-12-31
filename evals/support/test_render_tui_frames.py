"""Narrow regressions for the shared ANSI-frame renderer."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from PIL import Image

import render_tui_frames as renderer
from tui_screen import _new_tui_screen_reader


class RecordingDraw:
    def __init__(self) -> None:
        self.text_calls: list[dict[str, object]] = []
        self.line_calls: list[dict[str, object]] = []

    def rectangle(self, *_args: object, **_kwargs: object) -> None:
        pass

    def line(
        self,
        xy: object,
        *,
        fill: object,
        width: int = 0,
        **_kwargs: object,
    ) -> None:
        self.line_calls.append({"xy": xy, "fill": fill, "width": width})

    def text(
        self,
        xy: tuple[int, int],
        text: str,
        *,
        font: object,
        fill: object,
        anchor: str | None = None,
    ) -> None:
        self.text_calls.append(
            {"xy": xy, "text": text, "font": font, "fill": fill, "anchor": anchor}
        )


class FrameTextBaselineTests(unittest.TestCase):
    def test_regular_bold_and_wide_glyphs_use_one_shared_baseline(self) -> None:
        cells = tuple(
            SimpleNamespace(
                data=text,
                fg="default",
                bg="default",
                reverse=False,
                bold=bold,
                underscore=False,
                strikethrough=False,
            )
            for text, bold in (("m", False), ("U", True), ("中", False))
        )
        frame = renderer.Frame(
            index=0,
            end_offset=0,
            cells=(cells,),
            rows=("mU中",),
        )
        recording = RecordingDraw()
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "frame.png"
            with patch.object(renderer.ImageDraw, "Draw", return_value=recording):
                renderer._draw_frame(frame, output)

        calls = recording.text_calls
        self.assertEqual([call["text"] for call in calls], ["m", "U", "中"])
        self.assertEqual([call["font"].size for call in calls], [16, 16, 18])
        baseline_rows = {
            call["xy"][1]
            if call["anchor"] == "ls"
            else call["xy"][1] + call["font"].getmetrics()[0]
            for call in calls
        }
        self.assertEqual(len(baseline_rows), 1, f"effective baselines differ: {baseline_rows}")
        self.assertEqual([call["anchor"] for call in calls], ["ls", "ls", "ls"])
        self.assertEqual(len({call["xy"][1] for call in calls}), 1)

    def test_box_drawing_lines_join_across_rows_and_junctions(self) -> None:
        rows = (
            "┌─┬─┐",
            "│ │ │",
            "├─┼─┤",
            "│ │ │",
            "└─┴─┘",
        )
        cells = tuple(
            tuple(
                SimpleNamespace(
                    data=character,
                    fg="default",
                    bg="default",
                    reverse=False,
                    bold=False,
                    underscore=False,
                    strikethrough=False,
                )
                for character in row
            )
            for row in rows
        )
        frame = renderer.Frame(index=0, end_offset=0, cells=cells, rows=rows)
        recording = RecordingDraw()
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "box-frame.png"
            with patch.object(renderer.ImageDraw, "Draw", return_value=recording):
                renderer._draw_frame(frame, output)

        segments = {call["xy"] for call in recording.line_calls}
        self.assertIn(((5, 12), (5, 23)), segments)  # ┌ down
        self.assertIn(((5, 24), (5, 47)), segments)  # │ continues next row
        self.assertIn(((5, 48), (5, 71)), segments)  # ├ continues through a junction
        self.assertIn(((5, 72), (5, 95)), segments)
        self.assertIn(((5, 96), (5, 108)), segments)  # └ closes the bottom
        self.assertIn(((25, 12), (25, 23)), segments)  # ┬ down arm
        self.assertIn(((20, 60), (29, 60)), segments)  # ┼ horizontal arm
        self.assertIn(((25, 48), (25, 71)), segments)  # ┼ vertical arm
        self.assertIn(((25, 96), (25, 108)), segments)  # ┴ up arm
        self.assertTrue(all(call["width"] == 1 for call in recording.line_calls))
        self.assertFalse(
            any(call["text"] in {"─", "│", "┌", "┐", "└", "┘", "├", "┤", "┬", "┴", "┼"}
                for call in recording.text_calls)
        )


class FramePaletteTests(unittest.TestCase):
    def test_terminal_colors_are_rendered_in_the_selected_palette(self) -> None:
        # Lines have solid foreground pixels, making both colors observable in the PNG.
        terminal_output = (
            "─"  # default foreground and background
            "\x1b[31m─"  # ANSI foreground
            "\x1b[39;42m─"  # default foreground and ANSI background
            "\x1b[31;44m─"  # ANSI foreground and background
            "\x1b[0;7m─"  # reverse defaults
            "\x1b[0;31;7m─"  # reverse ANSI foreground and default background
            "\x1b[0;42;7m─"  # reverse default foreground and ANSI background
            "\x1b[0;31;44;7m─"  # reverse two ANSI colors
            "\x1b[0;94;103m─"  # bright ANSI foreground and background
            "\x1b[0;38;2;17;34;51;48;2;68;85;102m─"  # explicit RGB
            "\x1b[7m─"  # reverse explicit RGB
            "\x1b[0;38;2;205;0;0m─"  # RGB equal to pyte's indexed red
            "\x1b[0;38;5;1;48;5;4m─"  # crossterm indexed ANSI colors
            "\x1b[7m─"  # reverse indexed ANSI colors
            "\x1b[0;38;5;12;48;5;13m─"  # bright indexed ANSI colors
            "\x1b[0;38;5;16;48;5;255m─"  # extended indexed colors
            "\x1b[0;38;2;38;5;1;48;5;4m─"  # RGB containing an indexed-color pattern
            "\x1b[0;38;5;1;48;2;38;5;1m─"  # indexed color followed by RGB
            "\x1b[0;38;5;9;38;2;205;0;0;48;5;13;49m─"  # RGB and reset override slots
            "\x1b[0;95;105m─"  # standard SGR bright magenta in both slots
        ).encode("utf-8")
        screen, stream = _new_tui_screen_reader(columns=21, lines=1)
        stream.feed(terminal_output)
        frame = renderer._snapshot(screen, index=0, end_offset=len(terminal_output))

        # These are the colors of the fixed terminal palettes used for observation.
        palettes = {
            "dark": {
                "fg": (201, 205, 212), "bg": (25, 27, 32),
                "red": (220, 112, 112), "green": (143, 202, 137),
                "blue": (112, 164, 226), "bright_blue": (124, 175, 240),
                "bright_yellow": (230, 196, 125), "bright_magenta": (224, 159, 227),
            },
            "light": {
                "fg": (36, 41, 47), "bg": (255, 255, 255),
                "red": (207, 34, 46), "green": (17, 99, 41),
                "blue": (9, 105, 218), "bright_blue": (5, 80, 174),
                "bright_yellow": (154, 103, 0), "bright_magenta": (102, 57, 186),
            },
        }
        rgb_fg, rgb_bg = (17, 34, 51), (68, 85, 102)
        with tempfile.TemporaryDirectory() as directory:
            for option, colors in ((None, palettes["dark"]), *palettes.items()):
                with self.subTest(palette=option or "default"):
                    fg, bg = colors["fg"], colors["bg"]
                    red, green, blue = colors["red"], colors["green"], colors["blue"]
                    expected = (
                        (fg, bg),
                        (red, bg),
                        (fg, green),
                        (red, blue),
                        (bg, fg),
                        (bg, red),
                        (green, fg),
                        (blue, red),
                        (colors["bright_blue"], colors["bright_yellow"]),
                        (rgb_fg, rgb_bg),
                        (rgb_bg, rgb_fg),
                        ((205, 0, 0), bg),
                        (red, blue),
                        (blue, red),
                        (colors["bright_blue"], colors["bright_magenta"]),
                        ((0, 0, 0), (238, 238, 238)),
                        ((38, 5, 1), blue),
                        (red, (38, 5, 1)),
                        ((205, 0, 0), bg),
                        (colors["bright_magenta"], colors["bright_magenta"]),
                    )
                    output = Path(directory) / f"{option or 'default'}.png"
                    options = {} if option is None else {"palette": option}
                    renderer._draw_frame(frame, output, **options)
                    with Image.open(output) as image:
                        actual = tuple(
                            (image.getpixel((column * 10 + 5, 12)),
                             image.getpixel((column * 10 + 5, 1)))
                            for column in range(len(expected))
                        )
                    self.assertEqual(actual, expected)


if __name__ == "__main__":
    unittest.main()
