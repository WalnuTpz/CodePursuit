# Retry support across client versions

The mobile client waits far too long after a server asks it to retry.
Implement the existing contract in CONTRACT.md and support older servers.

Add the public function library.retry.schedule_retry_ms(now_seconds, delay_ms).
Preserve schedule_retry, including its parameter names and seconds semantics.
Update app.client.next_retry to use the new function for retry_after_ms.
Old servers send retry_after in seconds instead. If both fields are present,
retry_after_ms wins even when zero. Leave the input mapping unchanged.
A response always contains at least one of the fields. Neither needs rounding.

Only edit library/retry.py and app/client.py. Use Python's standard library.
Run python3 -B -m unittest -v test_retry.
