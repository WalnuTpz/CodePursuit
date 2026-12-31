The response field retry_after_ms is a nonnegative number of milliseconds.
schedule_retry(now_seconds, delay_seconds) accepts seconds and returns an absolute time in seconds.
next_retry(now_seconds, response) must return that absolute time without rounding.
