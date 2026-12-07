#!/usr/bin/env python3
"""Measure durable write-to-observer latency with connected, waiting agents.

Build with cargo build --release --locked -p hivemind --bins, then run
python3 scripts/bench-watch.py. Each case uses a fresh temporary store.
Set TMPDIR to benchmark the target data filesystem. Each write uses the
default fsync policy. TOKIO_WORKER_THREADS defaults to four in this harness.
HTTP uses an OAuth client token and a loopback HTTP/1.1 keep-alive connection
per agent. The synthetic clients share an IP and credential, so the benchmark
disables the HTTP request-rate limit. Output is JSON lines.

Use --cold-cli --transport unix for one new CLI writer per write plus a new
socket and a new CLI reader catching up from that write's offset. The daemon
and filesystem caches stay warm.
"""

import argparse
from contextlib import ExitStack, closing, contextmanager
import http.client
import json
import math
import os
from pathlib import Path
import platform
import random
import secrets
import selectors
import shutil
import socket
import subprocess
import tempfile
import time
from urllib.parse import urlencode

SCOPE = "project:repo-0"
WAIT_MS = 15000


class UnixClient:
    def __init__(self, store):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(25)
        self.sock.connect(str(store / "run" / "hivemindd.sock"))
        self.reader = self.sock.makefile("rb")
        self.seq = 0

    def send(self, method, params):
        self.seq += 1
        frame = {"id": self.seq, "method": method, "params": params}
        self.sock.sendall(json.dumps(frame).encode() + b"\n")

    def receive(self):
        reply = json.loads(self.reader.readline())
        if reply["id"] != self.seq or not reply["ok"]:
            raise RuntimeError(reply)
        return reply["result"]

    def fileno(self):
        return self.sock.fileno()

    def close(self):
        self.reader.close()
        self.sock.close()


class HttpClient:
    def __init__(self, port, token, tenant="default"):
        self.conn = http.client.HTTPConnection("127.0.0.1", port, timeout=25)
        self.base = f"/v1/tenants/{tenant}/"
        self.headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}

    def send(self, method, params):
        if method == "watch_changes":
            query = {k: v for k, v in params.items() if k != "filter"}
            query["scope"], = params["filter"]["scopes"]
            query["kind"], = params["filter"]["kinds"]
            self.conn.request("GET", self.base + "watch?" + urlencode(query), headers=self.headers)
        elif method == "hello":
            self.conn.request("GET", self.base + "hello", headers=self.headers)
        else:
            body = json.dumps({"method": method, "params": params})
            self.conn.request("POST", self.base + "rpc", body, self.headers)

    def receive(self):
        response = self.conn.getresponse()
        body = response.read()
        if response.status != 200:
            raise RuntimeError(f"HTTP {response.status}: {body.decode()}")
        return json.loads(body)

    def fileno(self):
        return self.conn.sock.fileno()

    def close(self):
        self.conn.close()


class CliWriter:
    def __init__(self, binary_dir, store):
        self.command = [binary_dir / "hivemind", "--dir", store, "--json"]
        self.process = None

    def send(self, method, params):
        assert method == "remember"
        command = [*self.command, "remember", params["statement"], "--scope", params["scope"]]
        self.process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def fileno(self):
        return self.process.stdout.fileno()

    def receive(self):
        out, err = self.process.communicate(timeout=25)
        if self.process.returncode:
            raise RuntimeError(err.decode())
        return json.loads(out)

    def watch_once(self, offset, store_id):
        command = [*self.command, "watch", "--once", "--wait-ms", "0", "--limit", "1",
                   "--from", str(offset), "--store-id", store_id, "--scope", SCOPE, "--kind", "fact"]
        result = subprocess.run(command, capture_output=True, check=True, timeout=25)
        return json.loads(result.stdout)

    def close(self):
        if self.process is not None and self.process.poll() is None:
            self.process.kill()
            self.process.communicate()


def call(client, method, params):
    client.send(method, params)
    return client.receive()


def watch_params(cursor, store_id, wait_ms=0, limit=1):
    return {"from": cursor, "store_id": store_id, "wait_ms": wait_ms, "limit": limit,
            "filter": {"scopes": [SCOPE], "kinds": ["fact"]}}


def claim(statement, scope=SCOPE, kind="fact"):
    return {"statement": statement, "scope": scope, "kind": kind}


def check_reconnect(connect, writer, store_id):
    # Save a reader's cursor, disconnect, then page through missed updates.
    with closing(connect()) as reader:
        cursor = call(reader, "hello", {})["next_offset"]
    expected = []
    for i, (scope, kind) in enumerate([(SCOPE, "fact"), ("project:other", "fact"),
                                        (SCOPE, "fact"), (SCOPE, "decision"), (SCOPE, "fact")]):
        receipt = call(writer, "remember", claim(f"Catch-up receipt {i}", scope, kind))
        if scope == SCOPE and kind == "fact":
            expected.append((receipt["offset"], receipt["event"]))
    end = call(writer, "hello", {})["next_offset"]
    seen = []
    with closing(connect()) as reader:
        while cursor < end:
            page = call(reader, "watch_changes", watch_params(cursor, store_id))
            assert page["store_id"] == store_id and page["head_offset"] == end
            assert cursor < page["next_offset"] <= end and len(page["events"]) <= 1, page
            seen.extend((row["offset"], row["event"]["id"]) for row in page["events"])
            cursor = page["next_offset"]
    assert seen == expected, (seen, expected)


def proc_stats(pid):
    proc = Path("/proc") / str(pid)
    if not (proc / "stat").is_file():
        return None
    # proc(5) fields after the comm in parentheses start at field 3.
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    status = dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines())
    return (int(fields[11]) + int(fields[12]), int(status["VmRSS"].split()[0]), int(status["Threads"]))


def percentile_ms(values):
    ordered = sorted(values)
    return {f"p{pct}": round(ordered[math.ceil(len(ordered) * pct / 100) - 1] / 1e6, 3)
            for pct in (50, 95, 99)}


def idle_usage(pid, baseline, seconds):
    before = proc_stats(pid)
    start = time.monotonic()
    time.sleep(seconds)
    after = proc_stats(pid)
    elapsed = time.monotonic() - start
    if after is None:
        return {}
    cpu = (after[0] - before[0]) / os.sysconf("SC_CLK_TCK")
    return {
        "seconds": round(elapsed, 2), "cpu_one_core_pct": round(100 * cpu / elapsed, 2),
        "rss_mib": round(after[1] / 1024, 2),
        "rss_delta_mib": round((after[1] - baseline[1]) / 1024, 2),
        "threads": after[2], "threads_delta": after[2] - baseline[2],
        "threads_at_idle_start": before[2],
    }


def write_and_receive(writer, poll, update):
    start = time.perf_counter_ns()
    writer.send("remember", update)
    poll.register(writer, selectors.EVENT_READ)
    observed = []
    while poll.get_map():
        ready = poll.select(25)
        if not ready:
            raise TimeoutError("durable receipt or subscriber missing")
        for key, _ in ready:
            client = key.fileobj
            result = client.receive()
            elapsed = time.perf_counter_ns() - start
            poll.unregister(key.fd)
            if client is writer:
                receipt, receipt_ns = result, elapsed
            else:
                observed.append((result, elapsed))
    return receipt, receipt_ns, observed


def check_page(page, cursor, store_id, receipt):
    assert page["store_id"] == store_id and page["next_offset"] == page["head_offset"] == cursor + 1
    row, = page["events"]
    assert (row["offset"], row["event"]["id"]) == (cursor, receipt["event"])


def measure(connect, writer, store_id, count, rounds, pid, idle_seconds, cli):
    cursor = call(writer, "hello", {})["next_offset"]
    baseline = proc_stats(pid)
    # Vary cold client arrival times to avoid synchronizing to a listener's
    # polling interval. The same seed is used for every release. These sleeps
    # happen outside the measurements.
    arrivals = random.Random(7103)
    delivery_times, slowest_times, receipt_times, after_receipt = [], [], [], []
    hello_times, catchup_times, cli_read_times = [], [], []
    with ExitStack() as stack:
        readers = [stack.enter_context(closing(connect())) for _ in range(count)]
        for reader in readers:
            assert call(reader, "hello", {})["store_id"] == store_id
        # The first write warms all subscribers and server workers before measuring idle cost.
        for i in range(rounds + 1):
            with selectors.DefaultSelector() as poll:
                for reader in readers:
                    reader.send("watch_changes", watch_params(cursor, store_id, WAIT_MS))
                    poll.register(reader, selectors.EVENT_READ)
                # Requests are on established connections. Allow time to park before writing.
                ready = poll.select(0.02 + (arrivals.uniform(0, 0.05) if cli else 0))
                if ready:
                    raise RuntimeError(f"watch returned before write: {ready[0][0].fileobj.receive()}")
                if i == 1:
                    idle = idle_usage(pid, baseline, idle_seconds)
                receipt, receipt_ns, observed = write_and_receive(
                    cli or writer, poll, claim(f"Record build {i} on Linux after updating the linker")
                )
            assert receipt["offset"] == cursor and len(observed) == count
            for page, _ in observed:
                check_page(page, cursor, store_id, receipt)
            if i:
                times = [elapsed for _, elapsed in observed]
                delivery_times.extend(times)
                slowest_times.append(max(times))
                receipt_times.append(receipt_ns)
                # Negative values mean the observer decoded its event before the writer decoded its receipt.
                after_receipt.extend(elapsed - receipt_ns for elapsed in times)
                if cli:
                    time.sleep(arrivals.uniform(0, 0.05))
                    start = time.perf_counter_ns()
                    with closing(connect()) as fresh:
                        assert call(fresh, "hello", {})["store_id"] == store_id
                        hello_times.append(time.perf_counter_ns() - start)
                        page = call(fresh, "watch_changes", watch_params(cursor, store_id))
                        catchup_times.append(time.perf_counter_ns() - start)
                    check_page(page, cursor, store_id, receipt)
                    time.sleep(arrivals.uniform(0, 0.05))
                    start = time.perf_counter_ns()
                    page = cli.watch_once(cursor, store_id)
                    cli_read_times.append(time.perf_counter_ns() - start)
                    check_page(page, cursor, store_id, receipt)
            cursor += 1
        end = proc_stats(pid)
        if end is not None:
            idle["threads_after_writes"] = end[2]
    result = {
        "subscribers": count, "writes": rounds, "verified_deliveries": len(delivery_times),
        "write_receipt_ms": percentile_ms(receipt_times), "observer_ms": percentile_ms(delivery_times),
        "last_observer_ms": percentile_ms(slowest_times),
        "observer_minus_receipt_ms": percentile_ms(after_receipt), "idle_server": idle,
    }
    if cli:
        result.update(cold_socket_hello_ms=percentile_ms(hello_times),
                      cold_socket_catchup_ms=percentile_ms(catchup_times),
                      cold_cli_catchup_ms=percentile_ms(cli_read_times))
    return result


@contextmanager
def server(transport, binary_dir, directory, seed):
    env = {k: v for k, v in os.environ.items() if not k.startswith("HIVEMIND_")}
    env.setdefault("TOKIO_WORKER_THREADS", "4")
    if seed:
        store = directory / "tenants" / "default" if transport == "http" else directory
        store.mkdir(parents=True, exist_ok=True)
        shutil.copy2(seed / "MANIFEST", store)
        for name in ("log", "blobs"):
            shutil.copytree(seed / name, store / name)
        env["HIVEMIND_MAX_CLAIMS"] = "1000000"
    if transport == "http":
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        secret = secrets.token_hex(32)
        env.update(HIVEMIND_TOKEN=secrets.token_hex(32), HIVEMIND_OAUTH_CLIENT_SECRET=secret,
                   HIVEMIND_SIGNING_KEY=secrets.token_hex(32))
        args = [binary_dir / "hivemind", "serve", "--root", directory, "--listen", f"127.0.0.1:{port}",
                "--no-grpc", "--rpc-rate-per-minute", "0"]
    else:
        args = [binary_dir / "hivemindd", "--dir", directory, "--idle-timeout", "0"]
    child = subprocess.Popen(args, env=env, stdout=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + (120 if seed else 15)
        while True:
            try:
                if transport == "http":
                    with closing(http.client.HTTPConnection("127.0.0.1", port, timeout=5)) as auth:
                        form = urlencode({"grant_type": "client_credentials", "client_id": "hivemind-cli",
                                          "client_secret": secret})
                        headers = {"Content-Type": "application/x-www-form-urlencoded"}
                        auth.request("POST", "/oauth/token", form, headers)
                        token = json.loads(auth.getresponse().read())["access_token"]
                    def connect():
                        return HttpClient(port, token)
                else:
                    def connect():
                        return UnixClient(directory)
                with closing(connect()) as client:
                    hello = call(client, "hello", {})
                break
            except (ConnectionRefusedError, FileNotFoundError):
                if child.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError(f"{transport} server failed to start")
                time.sleep(0.025)
        if transport == "http":
            with closing(HttpClient(port, token, tenant="private")) as foreign:
                foreign.send("watch_changes", watch_params(0, hello["store_id"]))
                response = foreign.conn.getresponse()
                response.read()
                assert response.status == 403, response.status
        yield connect, hello["store_id"], child.pid
    finally:
        child.terminate()
        try:
            child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/release"))
    parser.add_argument("--seed-store", type=Path,
                        help="copy an offline rss_harness fixture and raise the test cap to 1M claims")
    parser.add_argument("--transport", choices=("both", "unix", "http"), default="both")
    parser.add_argument("--cold-cli", action="store_true",
                        help="launch a CLI process for every write and measure fresh readers (Unix only)")
    parser.add_argument("--subscribers", type=int, nargs="+", default=[1, 8, 64])
    parser.add_argument("--rounds", type=int, default=100)
    parser.add_argument("--idle-seconds", type=float, default=2)
    args = parser.parse_args()
    if min(args.subscribers) < 1 or args.rounds < 1 or not 0 < args.idle_seconds <= 10:
        parser.error("positive subscriber/round counts and idle-seconds in (0, 10] required")
    if args.cold_cli and args.transport != "unix":
        parser.error("--cold-cli requires --transport unix")
    for transport in (("unix", "http") if args.transport == "both" else (args.transport,)):
        for count in args.subscribers:
            with (
                tempfile.TemporaryDirectory(prefix="hm-watch-") as path,
                server(transport, args.bin_dir, Path(path), args.seed_store) as (connect, store_id, pid),
                closing(connect()) as writer,
                ExitStack() as stack,
            ):
                initial = call(writer, "stats", {})["claims"]
                check_reconnect(connect, writer, store_id)
                cli = stack.enter_context(closing(CliWriter(args.bin_dir, path))) if args.cold_cli else None
                result = measure(connect, writer, store_id, count, args.rounds, pid, args.idle_seconds, cli)
                record = {"transport": transport, "system": platform.system(), "initial_claims": initial,
                          "writer": "fresh_cli" if cli else "connected_rpc", **result}
                if transport == "http":
                    record["http_tokio_workers"] = int(os.getenv("TOKIO_WORKER_THREADS", "4"))
                print(json.dumps(record), flush=True)


if __name__ == "__main__":
    main()
