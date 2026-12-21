# Functions and inout

A function returns its final expression. An `inout` parameter lets it update a variable supplied by its caller.

```codira
func remaining(capacity: i32, used: i32) -> i32 {
    capacity - used
}

func spend(inout balance: i32) {
    if balance > 0 { balance -= 1 }
}

public func main() {
    var tokens = remaining(10, 3)
    spend(tokens)
    println(tokens)
}
```

The output is `6`. Pass the variable directly. A literal such as `spend(7)` has no writable storage for the result. Passing the same variable twice to a function with two in-place parameters also violates the exclusivity rule.
