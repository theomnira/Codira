# Tasks and channels

A scope waits for the tasks it owns. A channel carries the value produced by a worker back to its caller.

```codira
func square(n: i32, output: Channel[i32]) {
    output <- n * n
}

public func main() {
    scope {
        let output = channel(1)
        spawn square(6, output)
        let answer = <-output
        println(answer)
    }
}
```

The worker sends 36. The receiver waits if the channel is empty. Each send needs space in the channel or a receiver ready to consume its value. A scope cannot finish while a child is stuck waiting.

See [task and transfer rules](https://github.com/theomnira/Codira/blob/2612/docs/specs/tasks-sending-and-fibers.md) for restrictions on shared values and the experimental fiber scheduler.
