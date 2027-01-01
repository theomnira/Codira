# Writing tests

Create `tests/quota.code` beside the package's `src` directory. A test can be a public function with no arguments returning a Boolean.

```codira
@test
public func exact_balance_is_enough() -> bool {
    let tokens: i32 = 5
    let cost: i32 = 5
    tokens >= cost
}
```

Run `codira test` from the package directory. Use `codira test exact_balance` to select the case by name. Replace `>=` with `>` to see why the boundary matters. In a real package, call your public quota function so the test exercises the implementation.

When a contract fails, `codira check` can also generate a case under `tests/generated/`. Keep a separate handwritten test for behavior you want to preserve after the generated counterexample disappears.
