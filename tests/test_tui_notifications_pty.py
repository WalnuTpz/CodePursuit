import errno
import importlib.util
import os
from pathlib import Path
import pty
import select
import sys
import unittest
from unittest.mock import patch


SUPPORT = Path(__file__).parent / "support"
spec = importlib.util.spec_from_file_location("tui_notifications_pty", SUPPORT / "tui_notifications_pty.py")
n19 = importlib.util.module_from_spec(spec)
with patch.object(sys, "path", [str(SUPPORT), *sys.path]):
    spec.loader.exec_module(n19)


class Worker:
    def __init__(self, status):
        self.status = status

    def poll(self):
        return self.status


class TuiScreenTests(unittest.TestCase):
    def test_wide_text_shifted_one_column_survives_incremental_update(self):
        screen = n19.TuiScreen(30, 1)
        output = bytearray("\x1b[?1049h\x1b[1;5H请核对中文".encode())
        screen.update(output, 30, 1)
        output.extend("\x1b[1;5H账\x1b[1;7H单\x1b[1;9H1已\x1b[1;12H核\x1b[1;14H对".encode())
        screen.update(output, 30, 1)
        previous = len(output)
        output.extend(b"\x1b[1;9H0")
        screen.update(output, 30, 1)
        self.assertEqual(screen.text(), "    账单0已核对")
        self.assertTrue(screen.contains("账单0已核对", after=previous))
        self.assertFalse(screen.contains("已核对", after=previous))


class NotificationPtyWaitTests(unittest.TestCase):
    def pty_output(self, data):
        master, slave = pty.openpty()
        self.addCleanup(os.close, master)
        try:
            n19.resize(master, 84, 24)
            self.assertEqual(len(data), os.write(slave, data))
        finally:
            os.close(slave)
        return master

    def test_drains_already_exited_worker_until_complete_result(self):
        # One actual PTY buffer contains the active alternate screen, followed
        # by its exit sequence and the Rust worker's final test result. A PTY
        # read may return a prefix even though further bytes are already ready.
        payload = (b"\x1b[?1049h" + b"A" * 180 + b"\x1b[?1049l\r\n"
                   b"test result: ok. 1 passed\r\n")
        master = self.pty_output(payload)
        output = bytearray()
        screen = n19.TuiScreen(84, 24)
        read = os.read
        reads = []

        def short_read(fd, size):
            result = read(fd, min(size, 64))
            reads.append(result)
            return result

        with patch.object(n19.os, "read", side_effect=short_read):
            cursor = n19.wait_for(master, Worker(0), output, screen, "test result: ok", timeout=1)

        self.assertGreater(len(reads), 1)
        self.assertEqual(cursor, len(output))
        self.assertIn(b"test result: ok", output)
        self.assertFalse(screen.active)

    def test_exited_worker_without_result_fails_on_pty_eio(self):
        master = self.pty_output(b"\x1b[?1049hno result")
        actual_select = select.select
        timeouts = []

        def record_select(readers, writers, errors, timeout):
            timeouts.append(timeout)
            return actual_select(readers, writers, errors, timeout)

        with patch.object(n19.select, "select", side_effect=record_select):
            with self.assertRaisesRegex(AssertionError, "worker exited=0.*PTY EIO"):
                n19.wait_for(master, Worker(0), bytearray(), n19.TuiScreen(84, 24),
                             "test result: ok", timeout=1)
        self.assertTrue(timeouts)
        self.assertTrue(all(timeout == 0 for timeout in timeouts))

    def test_drains_bytes_written_between_empty_select_and_exit(self):
        master, slave = pty.openpty()
        self.addCleanup(os.close, master)
        worker = Worker(None)
        actual_select = select.select
        payload = b"\x1b[?1049hactive\x1b[?1049l\r\ntest result: ok\r\n"
        first = True
        try:
            n19.resize(master, 84, 24)

            def exit_after_empty_select(readers, writers, errors, timeout):
                nonlocal first, slave
                if first:
                    first = False
                    ready = actual_select(readers, writers, errors, 0)
                    self.assertFalse(ready[0])
                    self.assertEqual(len(payload), os.write(slave, payload))
                    os.close(slave)
                    slave = None
                    worker.status = 0
                    return ready
                return actual_select(readers, writers, errors, timeout)

            output = bytearray()
            with patch.object(n19.select, "select", side_effect=exit_after_empty_select):
                cursor = n19.wait_for(master, worker, output, n19.TuiScreen(84, 24),
                                      "test result: ok", timeout=1)
            self.assertEqual(cursor, len(output))
            self.assertIn(b"test result: ok", output)
        finally:
            if slave is not None:
                os.close(slave)

    def test_exited_worker_with_open_idle_pty_fails_without_waiting(self):
        master, slave = pty.openpty()
        self.addCleanup(os.close, master)
        self.addCleanup(os.close, slave)
        n19.resize(master, 84, 24)
        actual_select = select.select
        timeouts = []

        def record_select(readers, writers, errors, timeout):
            timeouts.append(timeout)
            return actual_select(readers, writers, errors, timeout)

        with patch.object(n19.select, "select", side_effect=record_select):
            with self.assertRaisesRegex(AssertionError, "worker exited=0.*no readable bytes"):
                n19.wait_for(master, Worker(0), bytearray(), n19.TuiScreen(84, 24),
                             "test result: ok", timeout=1)
        self.assertEqual(timeouts, [0])

    def test_pty_eof_fails_even_if_worker_is_still_running(self):
        with (patch.object(n19.select, "select", return_value=([7], [], [])) as poll,
              patch.object(n19.os, "read", return_value=b""),
              patch.object(n19.termios, "tcgetwinsize", return_value=(24, 84))):
            with self.assertRaisesRegex(AssertionError, "worker exited=None.*PTY EOF"):
                n19.wait_for(7, Worker(None), bytearray(), n19.TuiScreen(84, 24),
                             "test result: ok", timeout=1)
        self.assertEqual(poll.call_count, 1)

    def test_unexpected_read_error_is_preserved(self):
        error = OSError(errno.EBADF, "bad PTY descriptor")
        with (patch.object(n19.select, "select", return_value=([7], [], [])),
              patch.object(n19.os, "read", side_effect=error)):
            with self.assertRaises(OSError) as raised:
                n19.wait_for(7, Worker(0), bytearray(), n19.TuiScreen(84, 24),
                             "test result: ok", timeout=1)
        self.assertIs(raised.exception, error)

    def test_total_timeout_is_not_reset(self):
        now = [0.0]

        def advance(_readers, _writers, _errors, timeout):
            now[0] += timeout
            return [], [], []

        with (patch.object(n19.time, "monotonic", side_effect=lambda: now[0]),
              patch.object(n19.select, "select", side_effect=advance),
              patch.object(n19.termios, "tcgetwinsize", return_value=(24, 84))):
            with self.assertRaisesRegex(AssertionError, "worker exited=None.*timed out"):
                n19.wait_for(7, Worker(None), bytearray(), n19.TuiScreen(84, 24),
                             "test result: ok", timeout=0.25)
        self.assertAlmostEqual(now[0], 0.25)


if __name__ == "__main__":
    unittest.main()
