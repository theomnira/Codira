# Arrays and lazy pipelines

An array can grow. Here the binding stays fixed while `push` changes the contents. The explicit type tells the compiler what an empty array will hold.

```codira
public func main() {
    let costs: [i64] = []
    costs.push(2)
    costs.push(5)
    costs.push(1)
    let total = costs.iter().filter(func(x) { x <= 2 }).sum()
    println(total)
}
```

The result is `3`. The filter passes 2 and 1 to the sum. A lazy pipeline consumes elements as the final operation needs them. Use `pop()` to remove the last item and handle the [optional result](optionals.md) when the array is empty.
