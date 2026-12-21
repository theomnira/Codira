# Modules and imports

Split a package when a calculation deserves its own name and file. In the [Hello World package](hello-world.md), put this function in `src/quota.code`.

```codira
public func available(balance: i32, cost: i32) -> bool {
    balance >= cost
}
```

Replace `src/mod.code` with the entry point below.

```codira
import root.quota.available

public func main() {
    println(available(5, 3))
}
```

Run `codira run` from the package directory. The result is `true`. The file name supplies the module name. A dotted path in an expression denotes field access, so import the function before calling it.
