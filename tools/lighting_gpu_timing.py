"""Shared timing primitives for native lighting captures."""
import math


RTGI_STAGES = {"rtgi_blas", "rtgi_tlas", "rtgi_trace", "rtgi_trace_transfer",
          "rtgi_receipt_transfer", "rtgi_retire", "rtgi_atlas_init"}


def merge_ordered_intervals(intervals):
    """Merge half-open GPU intervals already ordered by their beginning tick."""
    start = end = None
    for begin, finish in intervals:
        if start is None or begin > end:
            if start is not None:
                yield start, end
            start, end = begin, finish
        else:
            end = max(end, finish)
    if start is not None:
        yield start, end


def union_ticks(intervals):
    """Count ticks covered by validated intervals on one GPU queue clock."""
    return sum(end - begin for begin, end in merge_ordered_intervals(sorted(intervals)))


def quantiles(values):
    ordered = sorted(values)
    return {f"p{q}": round(ordered[math.ceil(len(ordered) * q / 100) - 1], 5) for q in (50, 95, 99)}


def summarize_cost(database):
    # One temporary on-disk sample table keeps exact percentiles without retaining
    # every frame and stage in Python memory on long runs.
    database.execute("CREATE INDEX ordered_cost ON cost(stage, elapsed)")
    result = {}
    for stage, n in database.execute("SELECT stage, count(*) FROM cost GROUP BY stage"):
        def percentile(fraction):
            index = math.ceil(n * fraction) - 1
            return database.execute(
                "SELECT elapsed FROM cost WHERE stage = ? ORDER BY elapsed LIMIT 1 OFFSET ?",
                (stage, index)).fetchone()[0]
        result[stage] = dict(rows=n, p50_ms=percentile(.50), p95_ms=percentile(.95),
                             p99_ms=percentile(.99), max_ms=percentile(1))
    return result
