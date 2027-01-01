# Values and variables

Use `let` for a name that keeps its value and `var` for a running total or a counter. A type annotation after the name fixes the representation.

```codira
public func main() {
    let capacity: i32 = 10
    var balance: i32 = 4
    balance += 3
    println(balance, " of ", capacity)
}
```

The program prints `7 of 10`. Change `balance` to a `let` and try to compile again. The assignment now violates the binding rule. A `let` holding a reference still allows changes to the object it refers to.
