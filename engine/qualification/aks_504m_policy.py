"""Frozen measurement policy for the 504M-row Work AKS comparison."""

SCALE_504M_QUERY_IDS = frozenset({
    "count_star", "sum_1col", "surface_chat_sum", "one_day", "sum_by_surface",
    "sum_by_country", "sum_by_pair", "Y02", "F03", "C03", "count_distinct_user_id",
})

SCALE_504M_POLICY = {
    "worker_count": 2,
    # Five independent engine activations yield five activation-first samples
    # and twenty steady-state latency observations for each query and engine.
    "warmups": 1,
    "repetitions_per_round": 4,
    "rounds": 5,
    # One full-corpus pass per round gives five independent throughput rounds.
    "throughput_repeats": 1,
    "concurrency": 4,
    "target_ratio": 1.0,
}
