"""Track Tachyon AP poll exchanges on the fake's HTTPS boundary."""

from collections import Counter, defaultdict
from itertools import pairwise
from math import ceil


class Polls:
    """Classify logins by the first GET and finish health polls at the peer reply."""

    def __init__(self):
        self.logins = {}
        self.active = {}
        self.completed = []

    def start(self, ip, token, at, *, backup):
        session = (ip, token)
        began = self.logins.pop(session, at)
        if not backup:
            self.active.setdefault(session, began)

    def finish(self, ip, token, at):
        began = self.active.pop((ip, token), None)
        if began is not None:
            self.completed.append((ip, began, at))

    def report(self, start, end, ips, limit_s, *, post_window_deadline=None):
        completions = defaultdict(list)
        first_after_window = {}
        edges = []
        for ip, began, finished in self.completed:
            if start <= finished < end:
                completions[ip].append(finished)
            elif post_window_deadline is not None and end <= finished < post_window_deadline:
                first_after_window[ip] = min(finished, first_after_window.get(ip, finished))
            if began < end and finished > start:
                edges.extend(((max(began, start), 1, ip), (min(finished, end), -1, ip)))
        for (ip, _), began in self.active.items():
            if began < end:
                edges.append((max(began, start), 1, ip))

        active = Counter()
        peak = 0
        for _, change, ip in sorted(edges):
            active[ip] += change
            if active[ip] == 0:
                del active[ip]
            peak = max(peak, len(active))

        intervals = [
            later - earlier for times in completions.values()
            for earlier, later in pairwise(sorted(times))
        ]
        intervals.extend(
            finished - max(completions[ip])
            for ip, finished in first_after_window.items()
            if ip in completions
        )
        intervals.sort()
        return {
            "health_completions": sum(map(len, completions.values())),
            "health_devices": len(completions),
            "health_interval_devices": sum(len(times) >= 2 for times in completions.values()),
            "health_intervals": len(intervals),
            "overdue_health_devices": sum(
                end - max(completions.get(ip, (start,))) > limit_s for ip in ips
            ),
            "p95_health_s": intervals[ceil(0.95 * len(intervals)) - 1] if intervals else None,
            "peak_health_polls": peak,
        }


def check_poll_limit(peak, limit):
    assert 0 < peak <= limit, f"Observed {peak} concurrent device health polls. Limit is {limit}."
