# Records and classes

Use a `struct` for a snapshot that should keep its original value. Use a `class` when several parts of the program should see changes to the same object.

```codira
struct Snapshot { tokens: i32 }
class Bucket { var tokens: i32 }

public func main() {
    let live = Bucket { tokens: 5 }
    let alias = live
    let before = Snapshot { tokens: live.tokens }
    alias.tokens -= 1
    println(before.tokens, " -> ", live.tokens)
}
```

The output is `5 -> 4`. The snapshot copied the count. Both class references point to one bucket. For the rules on construction and field visibility, see the [record specification](https://github.com/theomnira/Codira/blob/2612/docs/specs/record-visibility-and-invariants.md).
