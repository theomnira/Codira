# Enums and pattern matching

A request can succeed with a balance or fail with a delay. An enum lets each outcome carry the value that makes sense for it.

```codira
enum Decision {
    Allow(i32)
    Retry(i32)
}

func report(d: Decision) {
    match d {
        Decision.Allow(left) -> println("Tokens left: ", left)
        Decision.Retry(seconds) -> println("Wait: ", seconds)
    }
}

public func main() { report(Decision.Retry(3)) }
```

The pattern binds `seconds` only in the retry branch. Try `Decision.Allow(2)` to see how the same function handles the other outcome.
