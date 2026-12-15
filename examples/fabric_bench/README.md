# Task benchmarks

Codira's `group`/`scope` scheduler, and values crossing between tasks,
against Rust (rayon, crossbeam-channel, tokio) and Go (goroutines,
channels), each workload printing a check value the others must match:

| workload | what it measures |
|---|---|
| `spawn_join_100k` | 100,000 tasks that return their index, joined, summed |
| `fan_out_map_1m` | a map over 1,000,000 items in 64 tasks, fanned back into one array |
| `pipeline_1m` | 1,000,000 values from a producer task to a consumer over a channel of capacity 64 |
| `compute_64x4m` | 64 CPU-bound tasks (4M xorshift steps each): the parallel speedup |
| `strings_pipeline_1m` | 1,000,000 `String`s from a producer task to a consumer over a channel of capacity 64 (Rust: crossbeam; also `strings_pipeline_1m_tokio`, tokio's `mpsc`) |
| `fan_in_arrays_64x16k` | 64 tasks that each return an array of 16,384 values, folded in order |
| `par_map_objects_1m_x10` | 1,000,000 frozen objects built once, mapped 10 times in 64 tasks given slices of them |
| `build_objects_1m` | building those objects alone |
| `object_pipeline_200k` | 200,000 objects with `var` fields moved from a source through two stages that each write one and move it on |
| `move_arrays_64x16k` | 64 arrays of 16,384 values, each built by the spawner and moved to the task that sums it |

```
python3 examples/fabric_bench/bench.py --codira <release codira> --work <scratch dir>
```

builds everything under `--work`, runs the programs alternately with 1 and 4
workers (`CODIRA_TASK_WORKERS`, `RAYON_NUM_THREADS`, `GOMAXPROCS`), and
prints the medians; before each timed call the Codira host and the Go
program collect, so no workload pays for another's garbage (a workload
only one program has, the tokio variant, shows `--` for the others). The results are in `agents/USING_CODIRA.md`
("Structured concurrency": "What crosses between tasks" and "Measured").
