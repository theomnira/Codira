# Contracts and counterexamples

A bucket holds at most 100 tokens. Express the permitted input and the promised output separately.

```codira
func refill(tokens: i32) -> i32
    requires 0 <= tokens && tokens < 100
    ensures result <= 100
{
    tokens + 1
}

public func main() { println(refill(99)) }
```

The caller satisfies the precondition. The function returns 100. Change `+ 1` to `+ 2` and 99 becomes a counterexample. Run `codira check` to see the failing obligation. Restore the original code before continuing.

The upper bound leaves other behavior unspecified. See [Why Codira?](why-codira.md) for a calculation that satisfies a range contract despite producing the wrong balance.
