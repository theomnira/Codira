# Branches and loops

Suppose a client submits three requests with costs of 2, 5 and 1 tokens. Skip a request when its cost exceeds the balance.

```codira
public func main() {
    var tokens: i32 = 4
    let costs: [i32] = [2, 5, 1]
    for cost in costs {
        if cost > tokens { continue }
        tokens -= cost
    }
    println(tokens)
}
```

The client spends 2, skips 5 and spends 1. One token remains. Replacing `continue` with `break` stops at the expensive request and leaves 2.

Use `0..n` to visit indices below `n`. The inclusive range `1..=n` also visits `n`.
