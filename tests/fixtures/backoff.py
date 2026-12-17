def retry_delay(attempt: int) -> int:
    """Return the delay in seconds for a zero-based retry attempt."""
    return min(60, 2 ** attempt)
