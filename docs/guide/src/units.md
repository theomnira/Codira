# Units of measure

A distance and a duration can both fit in an `f64`. Adding the two would still be a mistake. Attach dimensions to a function signature so that the compiler can check the calculation.

```codira
type Speed = f64 unit(m / s);

func speed(distance: f64 unit(m), time: f64 unit(s)) -> Speed {
    distance / time
}

public func main() { println("Dimensions checked") }
```

Division gives metres per second. Replace the division with addition to see a dimension mismatch. Unit annotations are erased after checking. They do not convert kilometres to metres for you.
