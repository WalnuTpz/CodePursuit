def schedule_retry(now_seconds, delay_seconds):
    return now_seconds + delay_seconds


def schedule_retry_ms(now_seconds, delay_ms):
    return schedule_retry(now_seconds, delay_ms / 1000)
