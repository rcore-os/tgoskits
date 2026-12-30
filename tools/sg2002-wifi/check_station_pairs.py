"""Check one AX210 paired-load phase in a single board serial log."""

import argparse
import re
from pathlib import Path


def require(condition, message):
    if not condition:
        raise ValueError(message)


def check_trace(rows, unique, require_trace):
    received = unavailable = 0
    checkpoints = []
    rows = iter(rows)
    line = next(rows, "")
    for sent in range(100, 501, 100):
        progress = re.fullmatch(rf"PAIR_PROGRESS sent={sent} unique=(\d+)", line)
        require(progress and received <= int(progress[1]) <= min(sent, unique),
                f"missing or inconsistent progress at {sent}")
        received = int(progress[1])
        checkpoints.append((sent, received))
        line = next(rows, "")
        prefix = f"PAIR_QUEUE sent={sent} "
        if line == prefix + "unavailable":
            require(not require_trace, f"queue unavailable at {sent}")
            unavailable += 1
            line = next(rows, "")
            continue

        # debugfs net_queue emits one row per poll group. Only last_irq_cpu
        # and last_poll_cpu may be absent on an interface-bound row.
        groups = set()
        while line.startswith(prefix):
            fields = line[len(prefix):].split()
            require(len(fields) == 16 and fields[2] == "wlan0" and
                    all(value.isdecimal() or (index in (12, 13) and value == "-")
                        for index, value in enumerate(fields) if index != 2),
                    f"invalid wlan0 queue at {sent}")
            group = tuple(fields[:2])
            require(group not in groups, f"duplicate queue at {sent}")
            groups.add(group)
            line = next(rows, "")
        require(groups, f"missing queue at {sent}")

    loss = re.fullmatch(r"PAIR_LOSS both=(\d+) one=(\d+)(?: missing=([0-9a-f]{125}))?", line)
    require(loss and next(rows, None) is None, "missing or misplaced pair loss")
    both, one = int(loss[1]), int(loss[2])
    require(both + one <= 250 and 2 * both + one == 500 - unique,
            "pair loss disagrees with final reply count")
    missing = None
    if loss[3] is not None:
        missing = f"{int(loss[3], 16):0500b}"
        require(missing.count("1") == 500 - unique and
                sum(missing[i:i + 2] == "11" for i in range(0, 500, 2)) == both,
                "loss map disagrees with pair counts")
        for sent, replies in checkpoints:
            require(replies <= missing[:sent].count("0"),
                    f"loss map contradicts progress at {sent}")
    return both, one, unique - received, unavailable, missing


def report_bursts(maps):
    if all(bits is None for bits in maps):
        return
    require(all(bits is not None for bits in maps), "partial loss maps")
    # A new round opens another socket. Do not join runs across that boundary.
    runs = [(number, match.start(), len(match[0]))
            for number, bits in enumerate(maps, 1) for match in re.finditer("1+", bits)]
    if not runs:
        print("PAIR_BURSTS runs=0 longest=0")
        return
    number, start, longest = max(runs, key=lambda run: run[2])
    print(f"PAIR_BURSTS runs={len(runs)} longest={longest} round={number} first_seq={start}")


def check(lines, rounds, aggregate, min_mcs7=0, require_trace=False, *, confirmed_pings=0):
    results = []
    trace = []
    traces = []
    failed_rounds = []
    board_failed = False
    markers = summaries = 0
    counters = None
    disconnected = False
    for raw in lines:
        line = re.sub(r"\x1b\[[0-9;]*m", "", raw).strip()
        if "PAIR_IO_ERROR" in line:
            error = re.search(r"PAIR_IO_ERROR op=[a-z_]+ sent=\d+ unique=\d+ errno=\d+", line)
            raise ValueError(f"round {markers}: {error[0] if error else 'PAIR_IO_ERROR'}")
        if line.startswith(("PAIR_ABORT", "PAIR_ECHO_FAILED", "SE_TEST_FAILED", "PARALLEL_PING_FAILED")):
            board_failed = True
        if line.startswith("PAIR_ROUND "):
            markers += 1
            require(line == f"PAIR_ROUND {markers}" and markers == len(results) + 1,
                    "missing or reordered pair round")
        elif line.startswith(("PAIR_PROGRESS", "PAIR_QUEUE", "PAIR_LOSS")):
            require(markers == len(results) + 1 and not summaries and counters is None,
                    "trace outside pair round")
            trace.append(line)
        elif line.startswith("PAIR_ECHO "):
            require(counters is None and not summaries, "unexpected second load phase")
            match = re.fullmatch(r"PAIR_ECHO sent=500 unique=(\d+) duplicate=0 invalid=0", line)
            require(match and int(match[1]) <= 500,
                    f"round {len(results) + 1} failed integrity checks")
            results.append(int(match[1]))
            if trace:
                try:
                    traces.append(check_trace(trace, results[-1], require_trace))
                except ValueError as error:
                    raise ValueError(f"round {len(results)}: {error}") from error
                trace.clear()
            if results[-1] < 496:
                failed_rounds.append(len(results))
        elif line.startswith("PAIR_SUMMARY "):
            summaries += 1
            require(line == f"PAIR_SUMMARY rounds={rounds} failed={len(failed_rounds)}"
                    and len(results) == rounds and not counters, "invalid pair summary")
        elif "AX210 station counters:" in line and not disconnected:
            require(len(results) == rounds and counters is None, "unexpected station reset")
            match = re.search(r"AX210 station counters: StationStats \{ (.+) \}$", line)
            require(match, "incomplete station counters")
            fields = re.split(r", (?=[a-z][a-z0-9_]*: )", match[1])
            counters = dict(field.split(": ", 1) for field in fields)
            require(len(counters) == len(fields), "duplicate counter")
        elif line == "DISCONNECT_VERIFIED":
            require(counters is not None, "missing first station counters")
            disconnected = True

    require(disconnected and len(results) == rounds, "incomplete paired load")
    if traces or require_trace:
        require(len(traces) == rounds, "missing trace for one or more rounds")
        both, one, late, unavailable, maps = zip(*traces)
        print(f"PAIR_TRACE both={sum(both)} one={sum(one)} late={sum(late)} unavailable={sum(unavailable)}")
        report_bursts(maps)
    # Single-round logs before the loop was introduced have neither marker.
    require((markers == rounds and summaries == 1) or (rounds == 1 and not markers and not summaries),
            "missing round markers or summary")
    require(counters.get("wmm") == "true", "WMM inactive")
    for key in ("qos_queue", "ht20_mcs", "tx_ba_window"):
        require(re.fullmatch(r"Some\([1-9]\d*\)", counters.get(key, "")), f"missing {key}")

    def count(key):
        value = counters.get(key, "")
        require(value.isdecimal(), f"invalid {key}")
        return int(value)

    require(count("tx_pending") == count("tx_amsdu_pending") == 0, "pending TX slots")
    sent = count("tx_amsdu")
    success = count("tx_amsdu_success")
    limits = count("tx_amsdu_retry_limit")
    require(success + limits == sent, "unaccounted aggregate completions")
    require(success > 0 if aggregate else sent == 0, "unexpected A-MSDU usage")
    total = count("tx_success")
    exhausted = count("tx_retry_limit")
    require(success <= total and limits <= exhausted, "inconsistent aggregate subsets")
    # The queue is drained. Each descriptor carries one request at most,
    # except for a two-frame A-MSDU. Include failed attempts in this bound.
    capacity = total + exhausted + count("tx_other") + sent
    # Count confirmed gateway replies from this association only. Missing
    # pings may have been dropped before the device received a descriptor.
    required = rounds * 500 + confirmed_pings
    require(capacity >= required, f"too few TX completions for paired load: {capacity} < {required}")
    def ht_counts(key):
        value = counters.get(key, "")
        require(re.fullmatch(r"\[\d+(?:, \d+){7}\]", value), f"invalid {key}")
        values = [int(n) for n in value[1:-1].split(", ")]
        mask = int(counters["ht20_mcs"][5:-1])
        require(mask <= 255 and all(not n or mask & (1 << i) for i, n in enumerate(values)),
                "unnegotiated HT20 rate")
        return values

    detailed = "tx_ht20_success" in counters or "tx_ht20_retry_limit" in counters
    clean = ht_counts("tx_ht20_clean") if detailed or "tx_ht20_clean" in counters else None
    if detailed:
        delivered = ht_counts("tx_ht20_success")
        failed = ht_counts("tx_ht20_retry_limit")
        require(sum(delivered) <= total and all(c <= n for c, n in zip(clean, delivered)),
                "inconsistent HT20 successes")
        require(sum(failed) + count("tx_probe_retry_limit") <= exhausted,
                "inconsistent HT20 retry limits")
        ratios = [f"mcs{i}={f}/{s + f}" for i, (s, f) in enumerate(zip(delivered, failed)) if s + f]
        print("HT20_LIMITS", *ratios)
    if clean is None:
        require(not min_mcs7 and rounds == 1, "missing HT20 counters")
        ht_report = "ht20_clean=unavailable"
    else:
        require(0 < sum(clean) <= total, "inconsistent or empty HT20 counters")
        require(clean[7] >= min_mcs7, "insufficient MCS7 confirmations")
        ht_report = f"ht20_clean={sum(clean)}/{total} mcs7_clean={clean[7]}"
    if any("high_pri" in key for key in counters):
        hinted = count("tx_high_pri")
        hinted_limits = count("tx_high_pri_retry_limit")
        paired = count("tx_amsdu_high_pri")
        paired_limits = count("tx_amsdu_high_pri_retry_limit")
        singles = capacity - 2 * sent
        singles_limits = exhausted - limits
        for name, submissions, failures, priority, priority_failures in (
            ("aggregate", sent, limits, paired, paired_limits),
            ("single", singles, singles_limits, hinted - paired, hinted_limits - paired_limits),
        ):
            normal = submissions - priority
            normal_failures = failures - priority_failures
            require(0 <= priority_failures <= priority and 0 <= normal_failures <= normal,
                    f"inconsistent {name} priority counters")
            print(f"TX_LIMITS {name} hinted={priority_failures}/{priority} "
                  f"normal={normal_failures}/{normal}")
    require(not failed_rounds, f"below 496 replies in rounds {failed_rounds}")
    require(not board_failed, "board reported a test failure")
    print(f"PAIR_CHECK rounds={rounds} unique={sum(results)}/{500 * rounds} "
          f"worst={min(results)}/500 amsdu_success={success}/{sent} retry_limit={limits} {ht_report}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("single", "aggregate"))
    parser.add_argument("rounds", type=int)
    parser.add_argument("log", type=Path)
    parser.add_argument("--require-trace", action="store_true",
                        help="require all five wlan0 queue snapshots in every round")
    parser.add_argument("--min-mcs7", type=int, default=0,
                        help="minimum non-probe MCS7 successes without retry indications")
    args = parser.parse_args()
    if args.min_mcs7 < 0:
        parser.error("expected a nonnegative MCS7 minimum")
    if not 1 <= args.rounds <= 120:
        parser.error("expected 1 to 120 rounds")
    try:
        with args.log.open(errors="replace") as stream:
            check(stream, args.rounds, args.mode == "aggregate", args.min_mcs7, args.require_trace)
    except ValueError as error:
        raise SystemExit(f"PAIR_CHECK_FAILED {error}") from None
