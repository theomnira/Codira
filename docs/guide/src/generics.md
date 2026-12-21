# Generic functions

A generic parameter captures a relationship between arguments and the return value. Here both candidates have the same type, and the function returns that type.

```codira
func pick[T](a: T, b: T, first: bool) -> T {
    if first { a } else { b }
}

public func main() {
    println(pick(7, 9, true))
    println(pick(false, true, false))
}
```

The compiler infers an integer for the first call and a Boolean for the second. The body can select a value without knowing how to compare two values of type `T`. A generic operation that calls a method on `T` needs a trait bound declaring that method.
