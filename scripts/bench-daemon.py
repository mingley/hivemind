#!/usr/bin/env python3
"""Measure lookups over one persistent connection to a running hivemindd.

Start the daemon on an rss_harness --seed-log fixture, then run
python3 scripts/bench-daemon.py STORE. Output is one JSON record per operation.
"""

import argparse
import hashlib
import itertools
import json
import socket
from datetime import datetime, timezone
from pathlib import Path
from time import perf_counter_ns


def sample_offsets(end):
    """Use the same stratified offsets as the Rust bench --lookup-store mode."""
    count = min(end, 200)
    state = 0xA0761D6478BD642F
    mask = 2**64 - 1
    for i in range(count):
        start = i * end // count
        stop = (i + 1) * end // count
        state ^= state >> 12
        state ^= (state << 25) & mask
        state ^= state >> 27
        value = (state * 0x2545F4914F6CDD1D) & mask
        yield start + value % (stop - start)


def benchmark(call):
    end = call("hello", {})["next_offset"]
    probes = []
    for offset in sample_offsets(end):
        rows = call("changes_since", {"from": offset, "limit": 1})["events"]
        body = rows[0]["event"]["body"]
        if body["type"] == "claim_asserted" and body["data"].get("about"):
            words = " ".join(body["data"]["statement"].split()[:3])
            probes.append((body["claim"], body["data"]["about"][0], words))
    if not probes:
        raise ValueError("fixture needs assertions with an entity")

    lookups = [
        ("entity_compact", "recall", [{"query": "", "about": [e], "expand_top": 0} for _, e, _ in probes]),
        ("entity_expanded", "recall", [{"query": "", "about": [e]} for _, e, _ in probes]),
        ("text_entity_expanded", "recall", [{"query": words, "about": [e]} for _, e, words in probes]),
        ("show_prefix", "show", [{"id": claim[:len("clm_") + 24]} for claim, _, _ in probes]),
        ("show_full", "show", [{"id": claim} for claim, _, _ in probes]),
    ]
    measure(call, lookups)


def benchmark_browse(call):
    """Compare time ordering and relevance over the same rss_harness claims."""
    projects = [{"scopes": [f"project:repo-{i}"]} for i in range(20)]
    measure(call, [
        ("timeline_global", "recall", [{"timeline": True}] * 20),
        ("timeline_project", "recall", [dict(p, timeline=True) for p in projects]),
        ("timeline_context", "recall", [dict(p, timeline=True, ctx=[["os", "linux"]]) for p in projects]),
        ("timeline_text", "recall", [{"timeline": True, "query": "build fails"}] * 20),
        ("ranked_global", "recall", [{}] * 20),
        ("ranked_text", "recall", [{"query": "build fails"}] * 20),
    ])


def benchmark_recent(call):
    """Exercise latest-first reads and narrow time windows on a fixed fixture."""
    end = call("hello", {})["next_offset"]
    if not end:
        raise ValueError("recent benchmark needs a nonempty store")
    page = call("changes_since", {"from": max(0, end - 1000), "limit": 1})
    millis = page["events"][0]["event"]["recorded_at"]
    since = datetime.fromtimestamp(millis / 1000, timezone.utc).isoformat(timespec="milliseconds")
    since = since.replace("+00:00", "Z")
    projects = [{"scopes": [f"project:repo-{i}"], "latest": True} for i in range(20)] * 5
    measure(call, [
        ("latest_global", "recall", [{"latest": True}] * len(projects)),
        ("latest_project", "recall", projects),
        ("latest_recent", "recall", [{"latest": True, "since": since}] * len(projects)),
        ("latest_project_recent", "recall", [dict(p, since=since) for p in projects]),
        ("timeline_recent", "recall", [{"timeline": True, "since": since}] * len(projects)),
        ("timeline_global", "recall", [{"timeline": True}] * len(projects)),
        ("timeline_context", "recall", [
            {"scopes": p["scopes"], "timeline": True, "ctx": [["os", "linux"]]} for p in projects
        ]),
    ])


def measure(call, lookups):
    for label, method, requests in lookups:
        times = []
        matches = []
        digest = hashlib.sha256()
        for params in requests:
            start = perf_counter_ns()
            result = call(method, params)
            times.append(perf_counter_ns() - start)
            if method == "recall":
                matches.append(result["matched"])
                # Daemon ranking uses wall time. The engine benchmark fixes
                # time and checks scores too. Both check the returned order.
                for card in result["cards"]:
                    del card["score"]
            digest.update(json.dumps(result, sort_keys=True, separators=(",", ":")).encode())
            digest.update(b"\n")
        times.sort()
        record = {"case": label, "samples": len(times), "digest": digest.hexdigest()}
        for pct in (50, 95, 99):
            record[f"p{pct}_ns"] = times[round((len(times) - 1) * pct / 100)]
        if matches:
            record["mean_matches"] = sum(matches) / len(matches)
        print(json.dumps(record), flush=True)


def benchmark_feed(call):
    """Drain a fixed rss_harness fixture and compare complete pages across builds."""
    end = call("hello", {})["next_offset"]
    if not end:
        raise ValueError("feed benchmark needs a nonempty store")
    for method in ("changes_since", "watch_changes"):
        for scope in ("project:repo-0", "project:absent"):
            params = {"limit": 100, "filter": {"scopes": [scope], "kinds": ["fact"]}}
            cursor = pages = matches = elapsed = 0
            digest = hashlib.sha256()
            while cursor < end:
                params["from"] = cursor
                start = perf_counter_ns()
                page = call(method, params)
                elapsed += perf_counter_ns() - start
                if not cursor < page["next_offset"] <= end:
                    raise ValueError("cursor stalled or fixture changed during measurement")
                cursor = page["next_offset"]
                pages += 1
                matches += len(page["events"])
                digest.update(json.dumps(page, sort_keys=True, separators=(",", ":")).encode())
                digest.update(b"\n")
            print(json.dumps({"case": method, "scope": scope, "scanned": cursor, "pages": pages,
                              "matches": matches, "elapsed_ns": elapsed, "digest": digest.hexdigest()}),
                  flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("store", type=Path, help="synthetic fixture served by hivemindd")
    cases = parser.add_mutually_exclusive_group()
    cases.add_argument("--feed", action="store_true", help="measure filtered change feed catch-up")
    cases.add_argument("--browse", action="store_true", help="measure timeline and ranked recall")
    cases.add_argument("--recent", action="store_true", help="measure latest and bounded time windows")
    args = parser.parse_args()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(10)
        sock.connect(str(args.store / "run" / "hivemindd.sock"))
        with sock.makefile("rb") as reader:
            sequence = itertools.count(1)

            def call(method, params):
                request = {"id": next(sequence), "method": method, "params": params}
                sock.sendall(json.dumps(request, separators=(",", ":")).encode() + b"\n")
                reply = json.loads(reader.readline())
                if not reply["ok"] or reply["id"] != request["id"]:
                    raise RuntimeError(reply)
                return reply["result"]

            if args.feed:
                benchmark_feed(call)
            elif args.browse:
                benchmark_browse(call)
            elif args.recent:
                benchmark_recent(call)
            else:
                benchmark(call)


if __name__ == "__main__":
    main()
