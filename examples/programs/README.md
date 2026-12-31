# Twenty realistic programs

Each file is a module of its own with a `main` that returns 0 when its checks
pass. `cargo test -p codira --test programs` builds and runs all of them.

They were written to find what the language makes awkward or impossible; the
results are in [docs/language-gaps.md](../../docs/language-gaps.md).

To run one by hand, copy it to `src/mod.code` of a new package
(`codira new name`), then `codira build` and
`codira start target/mod.codiralib`.

| Program | What it does |
|---|---|
| `access_control` | role permissions with an audit trail |
| `bank_contracts` | withdrawal and fee rules proven at compile time |
| `circuit_breaker` | stop calling a failing service, then probe it |
| `config_loader` | parse settings and report every bad line |
| `elevator` | serve floors in travel order |
| `fan_out` | ask several suppliers at once, with a deadline |
| `frame_parser` | decode a binary frame without panicking |
| `inventory` | all-or-nothing stock reservation |
| `job_scheduler` | priorities and retries with backoff |
| `log_pipeline` | stages joined by channels |
| `lru_cache` | a generic bounded cache |
| `order_matching` | a limit order book |
| `payments_ledger` | idempotent double-entry transfers |
| `pub_sub` | deliver to as many subscriber tasks as asked |
| `rate_limiter` | token buckets |
| `request_router` | route a request and build the response |
| `retry_backoff` | retries under a deadline, with a test clock |
| `sales_report` | group, sum and rank |
| `thermostat` | hysteresis, cooldown and a latched fault |
| `units_motion` | stopping distance with checked units |
