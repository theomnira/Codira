# Memory and allocation

To understand a workload, run the same package with a fixed input and inspect the collector statistics at exit.

```sh
codira run --runtime-stats
codira run --heap-limit 512MiB --runtime-stats
```

The limit applies to the managed heap. The process also needs memory for code, stacks and native libraries. Compare the collector's figures with the operating system's process measurements when investigating a memory spike.

For a function that must avoid allocation, declare `@noalloc`. The compiler checks calls made by that function too. A helper that creates a managed string can break the promise even when the caller contains no obvious allocation.
