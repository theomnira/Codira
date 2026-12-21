# Files and error propagation

Use `Result` when the caller needs to know why an operation failed. In the repository's [file summation example](https://github.com/theomnira/Codira/tree/2612/examples/results), reading a file and parsing a number have distinct error types.

```text
read_file(path)?    → bytes or an I/O error
next_word(...)      → a word range or nil
parse_i64(...)?     → an integer or a parse error
```

The function returns `Result[i64, Problem]`. Its `Problem` enum wraps both kinds of error. Each `?` returns early on failure. An empty input ends the loop normally and the sum remains zero.

Read the [complete implementation](https://github.com/theomnira/Codira/blob/2612/examples/results/src/mod.code) and trace the path taken by a file containing `10 20 x`. The third word triggers a parse error before a successful sum can be returned.
