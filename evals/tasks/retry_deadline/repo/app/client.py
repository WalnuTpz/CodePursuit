from library.retry import schedule_retry


def next_retry(now_seconds, response):
    return schedule_retry(now_seconds, response["retry_after_ms"])
