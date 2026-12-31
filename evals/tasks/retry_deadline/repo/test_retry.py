import unittest

from app.client import next_retry
from library.retry import schedule_retry, schedule_retry_ms


class RetryTests(unittest.TestCase):
    def test_library(self):
        self.assertEqual(schedule_retry(10, 2), 12)
        self.assertEqual(schedule_retry_ms(10, 250), 10.25)

    def test_client(self):
        self.assertEqual(next_retry(10, {"retry_after_ms": 0}), 10)
        self.assertEqual(next_retry(10, {"retry_after": 2}), 12)
