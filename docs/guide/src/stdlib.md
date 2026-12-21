# Finding the standard library

The compiler follows imports into the standard library and loads the modules they depend on. This small example asks whether the ASCII byte 48 represents a digit.

```codira
import std.text.ascii.{is_digit}

public func main() {
    println(is_digit(48u8))
}
```

The answer is `true`. Try `65u8`, the byte for A, to get `false`.

If the compiler cannot locate the library, set `CODIRA_STD_PATH` to the absolute path of the checkout's `std` directory. A missing module can also be a release limitation. Consult the [26.12 module status](https://github.com/theomnira/Codira/blob/2612/std/STATUS.md) before relying on an import.
