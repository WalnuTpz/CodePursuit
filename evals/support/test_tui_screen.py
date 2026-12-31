"""Screen-reader regressions for cells, colors, and alternate-screen capture."""

from __future__ import annotations

import unittest

from tui_screen import _new_tui_screen_reader, _screen_buffer_text


class TuiScreenTests(unittest.TestCase):
    def test_all_ansi_indexed_foregrounds_and_backgrounds_keep_their_slots(self) -> None:
        names = (
            "black", "red", "green", "brown", "blue", "magenta", "cyan", "white",
            "brightblack", "brightred", "brightgreen", "brightbrown", "brightblue",
            "brightmagenta", "brightcyan", "brightwhite",
        )
        screen, reader = _new_tui_screen_reader(17, 1)
        for index in range(16):
            reader.feed(f"\x1b[38;5;{index};48;5;{index}mX".encode())

        actual = tuple((screen.buffer[0][index].fg, screen.buffer[0][index].bg)
                       for index in range(16))
        self.assertEqual(actual, tuple((name, name) for name in names))

    def test_wide_glyph_skips_its_erased_cell(self) -> None:
        screen, reader = _new_tui_screen_reader(8, 2)
        reader.feed("甲B".encode())
        self.assertEqual(_screen_buffer_text(screen).splitlines()[0], "甲B     ")

    def test_split_alternate_screen_sequence_restores_main_buffer(self) -> None:
        screen, reader = _new_tui_screen_reader(12, 2)
        reader.feed(b"main")
        main = _screen_buffer_text(screen)
        reader.feed(b"\x1b[?")
        reader.feed(b"1049")
        self.assertEqual(_screen_buffer_text(screen), main)
        reader.feed(b"h")
        self.assertEqual(_screen_buffer_text(screen), " " * 12 + "\n" + " " * 12)
        reader.feed(b"alt")
        self.assertTrue(_screen_buffer_text(screen).startswith("alt"))
        reader.feed(b"\x1b[?1049l")
        self.assertEqual(_screen_buffer_text(screen), main)


if __name__ == "__main__":
    unittest.main()
