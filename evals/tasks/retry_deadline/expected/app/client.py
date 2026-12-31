from library.retry import schedule_retry, schedule_retry_ms


def next_retry(now_seconds, response):
    if "retry_after_ms" in response:
        return schedule_retry_ms(now_seconds, response["retry_after_ms"])
    return schedule_retry(now_seconds, response["retry_after"])
