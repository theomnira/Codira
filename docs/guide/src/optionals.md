# Optional values

A lookup may have no answer. Use `T?` to represent a value of type `T` or `nil`. This keeps a legitimate zero distinct from a missing value.

```codira
func first_positive(items: [i32]) -> i32? {
    for value in items {
        if value > 0 { return value }
    }
    nil
}

public func main() {
    if let n = first_positive([0, 4, 9]) {
        println(n)
    } else {
        println("No positive value")
    }
}
```

The first match is 4. Try `[0, 0]` to reach the alternative branch. Forcing an absent value with `!` causes a panic.
