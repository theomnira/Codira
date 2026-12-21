# Text and Unicode

A literal has type `str`. Call `to_string()` when you need a managed `String`. Interpolation inserts values into an `f` string.

```codira
public func main() {
    let word = "héllo".to_string()
    let bytes = word.len()
    println(f"{bytes} bytes")
    println(word.char_count(), " characters")
    println(word.slice(0, 3))
}
```

Bind the result of a method call before interpolating it. An interpolation hole accepts a name or field path.

Expect 6 bytes, 5 characters and `hé`. The accented letter occupies two UTF-8 bytes. Slicing at byte 2 splits that letter and causes a panic. Use character boundaries when extracting text.
