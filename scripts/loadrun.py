#!/usr/bin/env python3
# Copyright (c) 2027 Omnira CJSC. All rights reserved.
# Author: Tunjay Akbarli
# Date: January 1, 2027
"""Runs the two services of examples/services under load and injected faults.

    loadrun.py segment --ledger LEDGER --cache CACHE --seconds N --out DIR
    loadrun.py join DIR [DIR ...] --out FILE.md

A segment starts both services, drives them with ordinary requests and with
hostile ones (malformed and oversized requests, clients that stall or hang up
half way, bursts of connections, the process stopped for a moment), samples
memory, threads, file descriptors and latency, and checks with the load paused
that the ledger still holds the money it started with. A service that exits or
stops answering is counted and restarted. The report is DIR/segment.json; the
exit status is 1 if anything failed.

`join` combines the reports of many segments. No process in it lives longer
than one segment: it is evidence about crashes and memory growth over that
long, not a run of the total length.
"""

import argparse
import http.client
import json
import os
import random
import signal
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path

ACCOUNTS = 1024
OPENING = 1_000_000
LEDGER_PORT = 18080
CACHE_PORT = 18081


class Gate:
    """Lets the checker stop new requests and wait for those under way."""

    def __init__(self):
        self.condition = threading.Condition()
        self.closed = False
        self.inside = 0

    def __enter__(self):
        with self.condition:
            while self.closed:
                self.condition.wait()
            self.inside += 1

    def __exit__(self, *_):
        with self.condition:
            self.inside -= 1
            self.condition.notify_all()

    def close(self):
        with self.condition:
            self.closed = True
            while self.inside:
                self.condition.wait()

    def open(self):
        with self.condition:
            self.closed = False
            self.condition.notify_all()


class Totals:
    """Counts shared by the threads of one segment."""

    def __init__(self):
        self.lock = threading.Lock()
        self.latencies = {"ledger": [], "cache": []}
        self.requests = 0
        self.faults = {}
        self.client_errors = {}
        self.unexpected = {}

    def answered(self, service, seconds, status, expected, what):
        with self.lock:
            self.requests += 1
            self.latencies[service].append(seconds)
            if status not in expected:
                key = f"{service} {what} {status}"
                self.unexpected[key] = self.unexpected.get(key, 0) + 1

    def failed(self, service, error):
        with self.lock:
            key = f"{service} {type(error).__name__}"
            self.client_errors[key] = self.client_errors.get(key, 0) + 1

    def fault(self, name):
        with self.lock:
            self.faults[name] = self.faults.get(name, 0) + 1

    def take_latencies(self):
        with self.lock:
            taken, self.latencies = self.latencies, {"ledger": [], "cache": []}
        return taken


class Service:
    def __init__(self, name, binary, port, out):
        self.name = name
        self.binary = binary
        self.port = port
        self.log = out / f"{name}.log"
        self.process = None
        self.crashes = []
        self.hangs = 0

    def start(self):
        environment = dict(os.environ, LEDGER_PORT=str(LEDGER_PORT), CACHE_PORT=str(CACHE_PORT))
        with open(self.log, "ab") as log:
            self.process = subprocess.Popen(
                [self.binary], stdout=log, stderr=subprocess.STDOUT, env=environment
            )
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if self.healthy(2):
                return
            if self.process.poll() is not None:
                break
            time.sleep(0.1)
        raise RuntimeError(f"{self.name} did not start; see {self.log}")

    def healthy(self, timeout):
        try:
            status, _ = request(self.port, "GET", "/healthz", timeout=timeout)
        except (OSError, http.client.HTTPException):
            return False
        # The rate limiter answering is the service answering.
        return status in (200, 429)

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.kill()
            self.process.wait()

    def sample(self):
        """Resident memory in KiB, threads and open descriptors (Linux)."""
        root = Path("/proc") / str(self.process.pid)
        try:
            fields = dict(
                line.split(":", 1) for line in (root / "status").read_text().splitlines()
            )
            return {
                "rss_kib": int(fields["VmRSS"].split()[0]),
                "threads": int(fields["Threads"]),
                "fds": len(os.listdir(root / "fd")),
            }
        except (OSError, KeyError, ValueError):
            return None


def request(port, method, path, body=None, timeout=10):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        connection.request(method, path, body=body)
        response = connection.getresponse()
        return response.status, response.read()
    finally:
        connection.close()


def ledger_request(rng):
    roll = rng.random()
    if roll < 0.6:
        source, target = rng.randrange(ACCOUNTS), rng.randrange(ACCOUNTS)
        amount = rng.choice([1, 5, 100, 10_000, 5_000_000])
        # A small key space, so that retries of a key happen.
        key = f"k{rng.randrange(200_000)}"
        path = f"/transfer?from={source}&to={target}&amount={amount}&key={key}"
        return "POST", path, None, (200, 409, 429), "transfer"
    if roll < 0.9:
        return "GET", f"/balance?account={rng.randrange(ACCOUNTS)}", None, (200, 429), "balance"
    if roll < 0.95:
        return "GET", "/total", None, (200, 429), "total"
    if roll < 0.97:
        return "GET", "/metrics", None, (200, 429), "metrics"
    return "GET", rng.choice(["/nope", "/balance?account=-1"]), None, (400, 404, 429), "bad"


def cache_request(rng):
    roll = rng.random()
    # Far more keys than the store holds, so that it evicts.
    key = f"key-{rng.randrange(50_000)}"
    if roll < 0.35:
        return "PUT", f"/kv/{key}", "v" * rng.choice([1, 100, 4000, 30_000]), (204,), "put"
    if roll < 0.7:
        return "GET", f"/kv/{key}", None, (200, 404), "get"
    if roll < 0.78:
        return "DELETE", f"/kv/{key}", None, (204, 404), "delete"
    if roll < 0.97:
        return "GET", f"/compute/{rng.randrange(20_000)}", None, (200, 503), "compute"
    if roll < 0.99:
        return "GET", "/metrics", None, (200,), "metrics"
    return "PATCH", f"/kv/{key}", None, (405,), "bad"


def client(service, make, totals, gate, stop, seed):
    rng = random.Random(seed)
    connection = None
    while not stop.is_set():
        method, path, body, expected, what = make(rng)
        with gate:
            started = time.monotonic()
            try:
                if connection is None:
                    connection = http.client.HTTPConnection("127.0.0.1", service.port, timeout=15)
                connection.request(method, path, body=body)
                response = connection.getresponse()
                response.read()
                totals.answered(
                    service.name, time.monotonic() - started, response.status, expected, what
                )
                if response.will_close:
                    connection.close()
                    connection = None
            except (OSError, http.client.HTTPException) as error:
                totals.failed(service.name, error)
                if connection is not None:
                    connection.close()
                connection = None
        time.sleep(rng.random() * 0.004)


def hostile(services, totals, gate, stop, seed):
    """One fault at a time, against either service."""
    rng = random.Random(seed)

    def connect(service):
        return socket.create_connection(("127.0.0.1", service.port), timeout=10)

    def garbage(service):
        with connect(service) as s:
            s.sendall(bytes(rng.randrange(256) for _ in range(rng.randrange(1, 4000))) + b"\r\n\r\n")
            s.recv(4096)

    def bad_request_line(service):
        with connect(service) as s:
            s.sendall(rng.choice([b"GET\r\n\r\n", b"GET / HTTP/9.9\r\n\r\n", b" / HTTP/1.1\r\n\r\n"]))
            s.recv(4096)

    def huge_header(service):
        with connect(service) as s:
            s.sendall(b"GET / HTTP/1.1\r\nX: " + b"a" * 100_000 + b"\r\n\r\n")
            s.recv(4096)

    def oversized_body(service):
        with connect(service) as s:
            s.sendall(b"PUT /kv/big HTTP/1.1\r\nHost: x\r\nContent-Length: 10000000\r\n\r\n")
            s.recv(4096)

    def hang_up_mid_body(service):
        with connect(service) as s:
            s.sendall(b"PUT /kv/cut HTTP/1.1\r\nHost: x\r\nContent-Length: 1000\r\n\r\nhalf")

    def slow_client(service):
        with connect(service) as s:
            s.sendall(b"GET /healthz HT")
            stop.wait(7)
            try:
                s.sendall(b"TP/1.1\r\n\r\n")
                s.recv(4096)
            except OSError:
                pass  # the server gave up on the request, as it should

    def reset(service):
        s = connect(service)
        s.sendall(b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n")
        # Closing with a zero linger sends a reset while the reply is written.
        s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, b"\x01\x00\x00\x00\x00\x00\x00\x00")
        s.close()

    def burst(service):
        opened = []
        try:
            for _ in range(200):
                opened.append(connect(service))
            stop.wait(1)
        finally:
            for s in opened:
                s.close()

    def stalled_process(service):
        os.kill(service.process.pid, signal.SIGSTOP)
        try:
            time.sleep(1)
        finally:
            os.kill(service.process.pid, signal.SIGCONT)

    faults = [
        garbage,
        bad_request_line,
        huge_header,
        oversized_body,
        hang_up_mid_body,
        slow_client,
        reset,
        burst,
        stalled_process,
    ]
    while not stop.wait(rng.uniform(0.5, 3)):
        fault = rng.choice(faults)
        service = rng.choice(services)
        with gate:
            try:
                fault(service)
            except (OSError, ProcessLookupError):
                pass  # whether the service survived is the monitor's to say
        totals.fault(fault.__name__)


def check_total(ledger):
    """The sum of the balances, with no transfer under way."""
    for _ in range(20):
        status, body = request(ledger.port, "GET", "/total")
        if status == 200:
            return int(body) == ACCOUNTS * OPENING, int(body)
        time.sleep(0.2)
    return False, None


def percentiles(values):
    if not values:
        return None
    ordered = sorted(values)
    pick = lambda q: round(ordered[min(len(ordered) - 1, int(q * len(ordered)))] * 1000, 3)
    return {"count": len(ordered), "p50_ms": pick(0.5), "p99_ms": pick(0.99), "max_ms": pick(1.0)}


def slope_per_hour(samples):
    """Least-squares growth of resident memory, in KiB an hour."""
    if len(samples) < 2:
        return None
    xs = [t for t, _ in samples]
    ys = [v for _, v in samples]
    mx, my = sum(xs) / len(xs), sum(ys) / len(ys)
    spread = sum((x - mx) ** 2 for x in xs)
    if spread == 0:
        return None
    return round(sum((x - mx) * (y - my) for x, y in samples) / spread * 3600, 1)


def segment(args):
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    services = [
        Service("ledger", str(Path(args.ledger).resolve()), LEDGER_PORT, out),
        Service("cache", str(Path(args.cache).resolve()), CACHE_PORT, out),
    ]
    totals, gate, stop = Totals(), Gate(), threading.Event()
    samples, windows, invariant_failures = [], [], []
    invariant_checks = 0
    for service in services:
        service.start()
    threads = []
    for n in range(args.clients):
        for service, make in zip(services, (ledger_request, cache_request)):
            threads.append(
                threading.Thread(target=client, args=(service, make, totals, gate, stop, args.seed + len(threads)))
            )
    threads.append(threading.Thread(target=hostile, args=(services, totals, gate, stop, args.seed + 1000)))
    for thread in threads:
        thread.daemon = True
        thread.start()

    began = time.monotonic()
    next_check = began + args.check_every
    try:
        while time.monotonic() - began < args.seconds:
            time.sleep(min(args.sample_every, max(0.1, args.seconds - (time.monotonic() - began))))
            elapsed = round(time.monotonic() - began, 1)
            for service in services:
                code = service.process.poll()
                if code is None and not service.healthy(20):
                    # Once more: a burst may have been in the way.
                    if not service.healthy(20):
                        service.hangs += 1
                        service.stop()
                        code = "hung"
                if code is not None:
                    if code != "hung":
                        service.crashes.append({"at_s": elapsed, "exit": code})
                    service.start()
                sample = service.sample()
                if sample:
                    samples.append(dict(sample, service=service.name, at_s=elapsed))
            windows.append(
                {"at_s": elapsed}
                | {name: percentiles(v) for name, v in totals.take_latencies().items()}
            )
            if time.monotonic() >= next_check or time.monotonic() - began >= args.seconds:
                next_check += args.check_every
                gate.close()
                try:
                    held, total = check_total(services[0])
                    invariant_checks += 1
                    if not held:
                        invariant_failures.append({"at_s": elapsed, "total": total})
                finally:
                    gate.open()
    finally:
        stop.set()
        gate.open()
        for thread in threads:
            thread.join(timeout=30)
        for service in services:
            service.stop()

    report = {
        "seconds": round(time.monotonic() - began, 1),
        "requests": totals.requests,
        "faults_injected": totals.faults,
        "client_errors": totals.client_errors,
        "unexpected_statuses": totals.unexpected,
        "invariant_checks": invariant_checks,
        "invariant_failures": invariant_failures,
        "services": {},
        "windows": windows,
        "samples": samples,
    }
    # Leave out the first tenth: the heap is still growing to its working size.
    warm = report["seconds"] / 10
    for service in services:
        mine = [s for s in samples if s["service"] == service.name]
        report["services"][service.name] = {
            "crashes": service.crashes,
            "hangs": service.hangs,
            "max_rss_kib": max((s["rss_kib"] for s in mine), default=None),
            "last_rss_kib": mine[-1]["rss_kib"] if mine else None,
            "rss_growth_kib_per_hour": slope_per_hour(
                [(s["at_s"], s["rss_kib"]) for s in mine if s["at_s"] >= warm]
            ),
            "max_threads": max((s["threads"] for s in mine), default=None),
            "max_fds": max((s["fds"] for s in mine), default=None),
        }
    (out / "segment.json").write_text(json.dumps(report, indent=1))
    failed = bool(report["invariant_failures"] or report["unexpected_statuses"]) or any(
        s["crashes"] or s["hangs"] for s in report["services"].values()
    )
    print(json.dumps({k: report[k] for k in report if k not in ("windows", "samples")}, indent=1))
    return 1 if failed else 0


def join(args):
    reports = []
    for directory in args.directories:
        for path in sorted(Path(directory).rglob("segment.json")):
            reports.append((path.parent.name, json.loads(path.read_text())))
    if not reports:
        print("no segment reports found", file=sys.stderr)
        return 1
    total = sum(r["seconds"] for _, r in reports)
    longest = max(r["seconds"] for _, r in reports)

    def span(seconds):
        return f"{seconds / 3600:.1f} hours" if seconds >= 3600 else f"{seconds / 60:.1f} minutes"

    lines = [
        "# Load relay",
        "",
        f"{len(reports)} segment(s), {span(total)} in all. **The longest any process lived was "
        f"{span(longest)}.** A fault that takes longer than that to show would be missed, and "
        "this is not one unbroken run of the total length.",
        "",
        "| segment | minutes | requests | faults | crashes | hangs | money lost | unexpected statuses |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for name, r in reports:
        services = r["services"].values()
        lines.append(
            f"| {name} | {r['seconds'] / 60:.1f} | {r['requests']} | "
            f"{sum(r['faults_injected'].values())} | {sum(len(s['crashes']) for s in services)} | "
            f"{sum(s['hangs'] for s in services)} | "
            f"{len(r['invariant_failures'])} of {r['invariant_checks']} checks | "
            f"{sum(r['unexpected_statuses'].values())} |"
        )
    lines += [
        "",
        "| segment | service | max RSS MiB | RSS growth MiB/hour | max threads | max fds | p99 ms (median window) |",
        "|---|---|---|---|---|---|---|",
    ]
    for name, r in reports:
        for service, s in r["services"].items():
            p99 = sorted(w[service]["p99_ms"] for w in r["windows"] if w.get(service))
            growth = s["rss_growth_kib_per_hour"]
            lines.append(
                f"| {name} | {service} | {(s['max_rss_kib'] or 0) / 1024:.1f} | "
                f"{'n/a' if growth is None else f'{growth / 1024:.1f}'} | {s['max_threads']} | "
                f"{s['max_fds']} | {p99[len(p99) // 2] if p99 else 'n/a'} |"
            )
    text = "\n".join(lines) + "\n"
    Path(args.out).write_text(text)
    print(text)
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    one = commands.add_parser("segment")
    one.add_argument("--ledger", required=True)
    one.add_argument("--cache", required=True)
    one.add_argument("--seconds", type=int, required=True)
    one.add_argument("--out", required=True)
    one.add_argument("--clients", type=int, default=6, help="clients a service")
    one.add_argument("--sample-every", type=float, default=10)
    one.add_argument("--check-every", type=float, default=300)
    one.add_argument("--seed", type=int, default=1)
    one.set_defaults(run=segment)
    many = commands.add_parser("join")
    many.add_argument("directories", nargs="+")
    many.add_argument("--out", required=True)
    many.set_defaults(run=join)
    args = parser.parse_args()
    sys.exit(args.run(args))


if __name__ == "__main__":
    main()
