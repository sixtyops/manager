"""Bound operations in the POSIX bench runner."""

from contextlib import contextmanager
from math import inf
import signal
from time import monotonic


class DeadlineExceeded(TimeoutError):
    pass


class _Alarm(BaseException):
    pass


@contextmanager
def bounded(seconds, *, limit=inf):
    now = monotonic()
    deadline = min(now + seconds, limit)
    if deadline <= now:
        raise DeadlineExceeded()
    remaining, interval = signal.getitimer(signal.ITIMER_REAL)
    if interval:
        raise RuntimeError("The bench runner requires a one-shot timer")
    outer_deadline = now + remaining if remaining else inf
    if outer_deadline <= deadline:
        yield outer_deadline
        if monotonic() >= outer_deadline:
            raise DeadlineExceeded()
        return

    def expire(*_):
        raise _Alarm()

    previous = signal.signal(signal.SIGALRM, expire)
    try:
        signal.setitimer(signal.ITIMER_REAL, max(1e-6, deadline - monotonic()))
        yield deadline
        if monotonic() >= deadline:
            raise DeadlineExceeded()
    except _Alarm:
        raise DeadlineExceeded() from None
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
        if remaining:
            signal.setitimer(signal.ITIMER_REAL, max(1e-6, outer_deadline - monotonic()))
