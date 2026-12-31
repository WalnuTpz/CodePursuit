"""Terminal cell reader for offline and live TUI acceptance captures."""

from __future__ import annotations

import pyte
from wcwidth import wcswidth


def _screen_buffer_text(screen: pyte.Screen) -> str:
    """Read cells without indexing into the erased half of a wide glyph."""

    rows: list[str] = []
    for y in range(screen.lines):
        row: list[str] = []
        x = 0
        while x < screen.columns:
            value = screen.buffer[y][x].data
            row.append(value or " ")
            x += max(1, wcswidth(value))
        rows.append("".join(row))
    return "\n".join(rows)


def _new_tui_screen_reader(columns: int, lines: int) -> tuple[pyte.Screen, pyte.ByteStream]:
    """Create a pyte parser that preserves ANSI slots and alternate screens."""

    class AlternateScreen(pyte.Screen):
        _state_keys = {"_main_screen_state", "_using_alternate_screen"}

        def __init__(self, screen_columns: int, screen_lines: int) -> None:
            super().__init__(screen_columns, screen_lines)
            self._main_screen_state: dict[str, object] | None = None
            self._using_alternate_screen = False

        def _capture_screen_state(self) -> dict[str, object]:
            return {
                key: value
                for key, value in self.__dict__.items()
                if key not in self._state_keys
            }

        def _load_screen_state(self, state: dict[str, object]) -> None:
            for key in tuple(self.__dict__):
                if key not in self._state_keys:
                    del self.__dict__[key]
            self.__dict__.update(state)

        def select_graphic_rendition(self, *attrs: int, **kwargs: object) -> None:
            if kwargs:
                super().select_graphic_rendition(*attrs, **kwargs)
                return

            # Convert the first 16 indexed colors to equivalent named SGR codes
            # before pyte resolves indexed colors to RGB.
            normalized: list[int] = []
            i = 0
            while i < len(attrs):
                code = attrs[i]
                if code in (38, 48) and i + 1 < len(attrs):
                    mode = attrs[i + 1]
                    if mode == 5 and i + 2 < len(attrs) and 0 <= attrs[i + 2] < 16:
                        slot = attrs[i + 2]
                        base = 30 if code == 38 else 40
                        if slot >= 8:
                            base += 60
                        normalized.append(base + slot % 8)
                        i += 3
                        continue
                    # An RGB component may itself look like an SGR code.
                    length = 5 if mode == 2 else 3 if mode == 5 else 2
                    normalized.extend(attrs[i : i + length])
                    i += length
                else:
                    normalized.append(code)
                    i += 1
            super().select_graphic_rendition(*normalized)
            # pyte 0.8.2 misspells the direct SGR 105 background name.
            if self.cursor.attrs.bg == "bfightmagenta":
                self.cursor.attrs = self.cursor.attrs._replace(bg="brightmagenta")

        def set_mode(self, *modes: int, **kwargs: object) -> None:
            if kwargs.get("private") and 1049 in modes and not self._using_alternate_screen:
                self._main_screen_state = self._capture_screen_state()
                blank = pyte.Screen(self.columns, self.lines)
                self._load_screen_state(blank.__dict__)
                self._using_alternate_screen = True
            super().set_mode(*modes, **kwargs)

        def reset_mode(self, *modes: int, **kwargs: object) -> None:
            super().reset_mode(*modes, **kwargs)
            if kwargs.get("private") and 1049 in modes and self._using_alternate_screen:
                main_state = self._main_screen_state
                if main_state is None:
                    raise RuntimeError("alternate screen has no saved main screen")
                self._load_screen_state(main_state)
                self._main_screen_state = None
                self._using_alternate_screen = False

    screen = AlternateScreen(columns, lines)
    return screen, pyte.ByteStream(screen)
