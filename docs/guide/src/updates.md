# Live updates and certificates

The [rate limiter](why-codira.md) has two implementations with the same range contract. From the checkout root, ask the tool to compare them.

```sh
codira update prove examples/updates/rate_limiter/v1 examples/updates/rate_limiter/v2 -o upd/
codira update check upd/update.cert.json
```

Inspect the exit status of both commands. The prover can write a certificate containing rejected obligations, so the presence of a file alone tells you little. The checker re-evaluates the evidence.

A host must opt into `UpdatePolicy::RequireCertificate` to enforce the gate. Read the [certificate format and limitations](https://github.com/theomnira/Codira/blob/2612/docs/specs/update-certificates.md) before using this early feature.
