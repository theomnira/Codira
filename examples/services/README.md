<!--
Copyright (c) 2027 Omnira CJSC. All rights reserved.
Author: Tunjay Akbarli
Date: January 1, 2027
-->

# Two long-running services

| service | what it does | shared between its tasks |
|---|---|---|
| `ledger` | moves money between 1,024 accounts over HTTP, once per request key | atomic balances, a bounded cache of answers, a per-key single flight, a rate limiter, metrics |
| `cache` | a key-value store and a slow, sometimes failing computation | two bounded LRU caches with expiry, a single flight, a circuit breaker, metrics |

Build one and run it (`LEDGER_PORT` and `CACHE_PORT` choose the ports):

```bash
codira build --exe --manifest-path examples/services/ledger/codira.toml -o ledger
```

```bash
./ledger
```

## Under load and faults

`scripts/loadrun.py` drives both with ordinary and hostile requests, samples
memory and latency, restarts one that dies, and checks with the load paused
that the ledger holds the money it started with (Linux):

```bash
python3 scripts/loadrun.py segment --ledger ledger --cache cache --seconds 300 --out report/segment-01
```

The `Load relay` workflow runs segments one after another on hosted runners,
which stop a job after six hours, and joins their reports. No process in it
lives longer than a segment, so it is not a run of the total length.
