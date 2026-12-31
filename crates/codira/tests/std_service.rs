//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Tests of `std.http.router`, `std.collections.lru_cache`,
//!   `std.resilience.{retry, breaker, limit}` and `std.time.clock` through the
//!   real `codira` binary. One Codira program per module reads generated cases
//!   from a file, runs them and prints what happened.
//! - Each is compared with a model written here from the module's description:
//!   the router with a search of every route, the cache with a list, the rate
//!   limiter and the breaker with their rules.

use std::{
    collections::{BTreeSet, VecDeque},
    process::Command,
};

use serde_json::{json, Value};

/// Runs `source` in a fresh package that holds `cases` as `cases.json`, and
/// returns the lines it printed.
fn run(source: &str, cases: &Value) -> Vec<String> {
    let dir = tempfile::Builder::new()
        .prefix("codira_std_service")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    std::fs::write(dir.path().join("cases.json"), cases.to_string()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--color", "disable"])
        .current_dir(dir.path())
        .env(
            "CODIRA_STD_PATH",
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../std")
                .canonicalize()
                .unwrap(),
        )
        .output()
        .expect("failed to spawn codira");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "codira run failed\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout.lines().map(str::to_owned).collect()
}

/// xorshift64*: the same cases on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 32) % n
    }
    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len() as u64) as usize]
    }
}

const PRELUDE: &str = r#"
import std.json.json.{Json, parse, to_string}
import std.fs.file.{read_file}
import std.sys.terminate.{panic}

func cases() -> [Json] {
    let bytes = match read_file("cases.json") { Result.Ok(b) -> b, Result.Err(_) -> panic("no cases") }
    match parse(string_from_utf8(bytes)!) { Result.Ok(v) -> v.as_array()!, Result.Err(_) -> panic("bad cases") }
}

func text(v: Json, i: usize) -> String { v.at(i)!.as_str()! }
func number(v: Json, i: usize) -> u64 { v.at(i)!.as_i64()! as u64 }
"#;

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

const ROUTER: &str = r#"
import std.http.router.{Router, router, Lookup, RouteError, Params}

public func main() {
    for c in cases() {
        let routes: Router[i64] = router()
        let added = c.at(0)!.as_array()!
        var i: usize = 0
        while i < added.len() {
            let r = added[i]
            match routes.add(text(r, 0), text(r, 1), i as i64) {
                Result.Ok(_) -> println("ok"),
                Result.Err(e) -> match e { RouteError.BadTemplate -> println("bad"), RouteError.Conflict -> println("conflict") },
            }
            i += 1
        }
        for l in c.at(1)!.as_array()! {
            match routes.lookup(text(l, 0), text(l, 1)) {
                Lookup.Found(m) -> {
                    var out = "found ".to_string() + m.handler.to_string()
                    var k: usize = 0
                    while k < m.params.len() {
                        out = out + " [" + m.params.at(k) + "]"
                        k += 1
                    }
                    println(out)
                },
                Lookup.NotAllowed(methods) -> {
                    var out = "allowed".to_string()
                    for name in methods { out = out + " " + name }
                    println(out)
                },
                Lookup.NotFound -> println("none"),
                Lookup.BadPath -> println("badpath"),
            }
        }
    }
}
"#;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Literal(String),
    Name(String),
    Rest(String),
}

fn kind(part: &Part) -> u8 {
    match part {
        Part::Literal(_) => 0,
        Part::Name(_) => 1,
        Part::Rest(_) => 2,
    }
}

fn template(text: &str) -> Option<Vec<Part>> {
    let body = text.strip_prefix('/')?;
    if body.contains(['?', '#']) {
        return None;
    }
    let pieces: Vec<&str> = body.split('/').collect();
    let mut parts: Vec<Part> = Vec::new();
    for (i, piece) in pieces.iter().enumerate() {
        if let Some(inner) = piece.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
            let (name, rest) = match inner.strip_suffix("...") {
                Some(name) => (name, true),
                None => (inner, false),
            };
            let used = parts
                .iter()
                .any(|p| matches!(p, Part::Name(n) | Part::Rest(n) if n == name));
            if name.is_empty() || name.contains(['{', '}']) || used || rest && i + 1 != pieces.len()
            {
                return None;
            }
            parts.push(if rest {
                Part::Rest(name.into())
            } else {
                Part::Name(name.into())
            });
        } else {
            if piece.contains(['{', '}']) || *piece == "." || *piece == ".." {
                return None;
            }
            parts.push(Part::Literal((*piece).into()));
        }
    }
    Some(parts)
}

fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The values the route's names take on `segments`, if the route fits them.
fn fits(route: &[Part], segments: &[String]) -> Option<Vec<String>> {
    let mut values = Vec::new();
    for (i, part) in route.iter().enumerate() {
        let segment = segments.get(i)?;
        match part {
            Part::Literal(l) if l == segment => {}
            Part::Name(_) if !segment.is_empty() => values.push(segment.clone()),
            Part::Rest(_) if !segment.is_empty() => {
                if segments[i..].iter().any(|s| s.contains(['/', '\\'])) {
                    return None;
                }
                values.push(segments[i..].join("/"));
                return Some(values);
            }
            _ => return None,
        }
    }
    (route.len() == segments.len()).then_some(values)
}

fn answer(routes: &[(String, Vec<Part>, usize)], method: &str, target: &str) -> String {
    let path = &target[..target.find(['?', '#']).unwrap_or(target.len())];
    let Some(body) = path.strip_prefix('/') else {
        return "badpath".into();
    };
    let mut segments = Vec::new();
    for raw in body.split('/') {
        match decode(raw) {
            Some(s) if s != "." && s != ".." && !s.contains('\0') => segments.push(s),
            _ => return "badpath".into(),
        }
    }
    let fitting: Vec<_> = routes
        .iter()
        .filter_map(|(m, parts, id)| fits(parts, &segments).map(|v| (m, parts, *id, v)))
        .collect();
    let best = |wanted: &str| {
        fitting
            .iter()
            .filter(|(m, ..)| m.as_str() == wanted)
            .min_by_key(|(_, parts, ..)| parts.iter().map(kind).collect::<Vec<_>>())
    };
    let found = best(method).or_else(|| (method == "HEAD").then(|| best("GET")).flatten());
    if let Some((_, _, id, values)) = found {
        let mut out = format!("found {id}");
        for v in values {
            out += &format!(" [{v}]");
        }
        return out;
    }
    let allowed: BTreeSet<&str> = fitting.iter().map(|(m, ..)| m.as_str()).collect();
    if allowed.is_empty() {
        "none".into()
    } else {
        format!(
            "allowed {}",
            allowed.into_iter().collect::<Vec<_>>().join(" ")
        )
    }
}

#[test]
fn the_router_agrees_with_a_search_of_every_route() {
    const METHODS: &[&str] = &["GET", "POST", "HEAD"];
    const PIECES: &[&str] = &[
        "a",
        "b",
        "users",
        "",
        "{x}",
        "{y}",
        "{x}",
        "{rest...}",
        "a b",
        "é",
        "{",
        "a}",
        "{}",
        "..",
    ];
    const PATH: &[&str] = &[
        "a", "b", "users", "", "c", "a%20b", "a%2Fb", "%C3%A9", "é", "%2e%2E", ".", "..", "%00",
        "%zz", "%4", "%ff", "a%5Cb", "x.y", "%61",
    ];
    let mut rng = Rng(0x5eed_0001);
    let mut cases = Vec::new();
    let mut expected = Vec::new();
    for _ in 0..250 {
        let mut routes = Vec::new();
        let mut added = Vec::new();
        for id in 0..1 + rng.below(7) {
            let method = rng.pick(METHODS);
            let mut text = String::new();
            for _ in 0..1 + rng.below(3) {
                text.push('/');
                text += rng.pick(PIECES);
            }
            if rng.below(30) == 0 {
                text.remove(0);
            }
            added.push(json!([method, text]));
            expected.push(match template(&text) {
                None => "bad".to_owned(),
                Some(parts) => {
                    let shape = |p: &[Part]| {
                        p.iter()
                            .map(|p| match p {
                                Part::Literal(l) => (0, l.clone()),
                                other => (kind(other), String::new()),
                            })
                            .collect::<Vec<_>>()
                    };
                    let clash = routes.iter().any(|(m, p, _): &(String, Vec<Part>, usize)| {
                        m == method && shape(p) == shape(&parts)
                    });
                    if clash {
                        "conflict".to_owned()
                    } else {
                        routes.push((method.to_owned(), parts, id as usize));
                        "ok".to_owned()
                    }
                }
            });
        }
        let mut lookups = Vec::new();
        for _ in 0..30 {
            let method = rng.pick(&["GET", "POST", "HEAD", "PUT"]);
            let mut target = String::new();
            let segment = |rng: &mut Rng| {
                if rng.below(3) == 0 {
                    rng.pick(PATH)
                } else {
                    rng.pick(&["a", "b", "users", ""])
                }
            };
            // Half the paths follow a route, its names filled in.
            if !routes.is_empty() && rng.below(2) == 0 {
                let (_, parts, _) = &routes[rng.below(routes.len() as u64) as usize];
                for part in parts {
                    target.push('/');
                    match part {
                        Part::Literal(l) => target += &l.replace(' ', "%20"),
                        Part::Name(_) => target += segment(&mut rng),
                        Part::Rest(_) => {
                            target += segment(&mut rng);
                            for _ in 0..rng.below(3) {
                                target.push('/');
                                target += segment(&mut rng);
                            }
                        }
                    }
                }
            } else {
                for _ in 0..1 + rng.below(4) {
                    target.push('/');
                    target += segment(&mut rng);
                }
            }
            if rng.below(8) == 0 {
                target += "?q=/..#f";
            }
            if rng.below(40) == 0 {
                target.remove(0);
            }
            expected.push(answer(&routes, method, &target));
            lookups.push(json!([method, target]));
        }
        cases.push(json!([added, lookups]));
    }
    let mut got = run(&format!("{PRELUDE}{ROUTER}"), &Value::Array(cases));
    // The methods of a 405 are listed in the order the search met them.
    for line in &mut got {
        if let Some(methods) = line.strip_prefix("allowed ") {
            let sorted: BTreeSet<&str> = methods.split(' ').collect();
            *line = format!(
                "allowed {}",
                sorted.into_iter().collect::<Vec<_>>().join(" ")
            );
        }
    }
    let found = expected.iter().filter(|l| l.starts_with("found")).count();
    let allowed = expected.iter().filter(|l| l.starts_with("allowed")).count();
    assert!(found > 1000 && allowed > 200, "{found} {allowed}");
    for (i, (got, want)) in got.iter().zip(&expected).enumerate() {
        assert_eq!(got, want, "line {i}");
    }
    assert_eq!(got.len(), expected.len());
}

// ---------------------------------------------------------------------------
// Encoding and query strings
// ---------------------------------------------------------------------------

const ENCODING: &str = r#"
import std.http.router.{percent_encode, percent_decode, query_pairs}

public func main() {
    for c in cases() {
        let s = c.as_str()!
        println(percent_encode(s))
        if let d = percent_decode(s) { println(to_string(Json.Str(d))) } else { println("nil") }
        if let pairs = query_pairs(s) {
            let out: [Json] = []
            for p in pairs { out.push(Json.Arr([Json.Str(p.name), Json.Str(p.value)])) }
            println(to_string(Json.Arr(out)))
        } else {
            println("nil")
        }
    }
}
"#;

#[test]
fn percent_encoding_and_query_strings() {
    const PIECES: &[&str] = &[
        "a", "Z", "0", "-", ".", "_", "~", " ", "+", "&", "=", "%", "%20", "%2B", "%26", "%3D",
        "%C3%A9", "%ff", "%g1", "é", "😀", "/", "?",
    ];
    let mut rng = Rng(0x5eed_0002);
    let mut cases = Vec::new();
    let mut expected = Vec::new();
    for _ in 0..600 {
        let mut s = String::new();
        for _ in 0..rng.below(7) {
            s += rng.pick(PIECES);
        }
        expected.push(
            s.bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect::<String>(),
        );
        expected.push(match decode(&s) {
            Some(d) => Value::String(d).to_string(),
            None => "nil".into(),
        });
        let pairs: Option<Vec<Value>> = s
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (name, value) = p.split_once('=').unwrap_or((p, ""));
                let form = |t: &str| decode(&t.replace('+', " "));
                Some(json!([form(name)?, form(value)?]))
            })
            .collect();
        expected.push(match pairs {
            Some(p) => Value::Array(p).to_string(),
            None => "nil".into(),
        });
        cases.push(Value::String(s));
    }
    let got = run(&format!("{PRELUDE}{ENCODING}"), &Value::Array(cases));
    for (i, (got, want)) in got.iter().zip(&expected).enumerate() {
        assert_eq!(got, want, "line {i}");
    }
    assert_eq!(got.len(), expected.len());
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

const CACHE: &str = r#"
import std.collections.lru_cache.{LruCache}
import std.time.clock.{clock_manual}

public func main() {
    for c in cases() {
        let clock = clock_manual()
        let cache: LruCache[u64, u64] = LruCache.expiring(number(c, 0) as usize, number(c, 1), clock)
        for op in c.at(2)!.as_array()! {
            let kind = number(op, 0)
            let key = number(op, 1)
            let value = number(op, 2)
            if kind == 0 {
                if let v = cache.get(key) { println("got " + v.to_string()) } else { println("miss") }
            } else if kind == 1 {
                cache.set(key, value)
                println("set")
            } else if kind == 2 {
                println("value " + cache.get_or_insert_with(key, func() { value }).to_string())
            } else if kind == 3 {
                println(if cache.remove(key) { "removed" } else { "absent" })
            } else if kind == 4 {
                clock.advance_millis(value)
                println("later")
            } else {
                cache.clear()
                println("cleared")
            }
            println(cache.len() as i64)
        }
    }
}
"#;

#[test]
fn the_cache_agrees_with_a_list() {
    let mut rng = Rng(0x5eed_0003);
    let mut cases = Vec::new();
    let mut expected: Vec<String> = Vec::new();
    for _ in 0..200 {
        let capacity = rng.below(6) as usize;
        let ttl = [0, 5, 20][rng.below(3) as usize];
        // Newest first: key, value, expiry.
        let mut list: VecDeque<(u64, u64, u64)> = VecDeque::new();
        let mut now = 0;
        let mut ops = Vec::new();
        for _ in 0..150 {
            let kind = [0, 0, 0, 1, 1, 1, 2, 2, 3, 4, 4, 5][rng.below(12) as usize];
            if kind == 5 && rng.below(5) != 0 {
                continue;
            }
            let key = rng.below(8);
            let value = rng.below(12);
            ops.push(json!([kind, key, value]));
            let at = list.iter().position(|e| e.0 == key);
            let live = |e: &(u64, u64, u64)| e.2 == 0 || now < e.2;
            let expiry = if ttl == 0 { 0 } else { now + ttl };
            let insert = |list: &mut VecDeque<(u64, u64, u64)>, at: Option<usize>| {
                if capacity == 0 {
                    return;
                }
                if let Some(at) = at {
                    list.remove(at);
                } else if list.len() >= capacity {
                    list.pop_back();
                }
                list.push_front((key, value, expiry));
            };
            expected.push(match kind {
                0 | 2 => {
                    let hit = at.and_then(|at| {
                        let e = list.remove(at).unwrap();
                        live(&e).then(|| {
                            list.push_front(e);
                            e.1
                        })
                    });
                    match (kind, hit) {
                        (0, Some(v)) => format!("got {v}"),
                        (0, None) => "miss".into(),
                        (_, Some(v)) => format!("value {v}"),
                        (_, None) => {
                            insert(&mut list, None);
                            format!("value {value}")
                        }
                    }
                }
                1 => {
                    insert(&mut list, at);
                    "set".into()
                }
                3 => match at.map(|at| list.remove(at).unwrap()) {
                    Some(e) if live(&e) => "removed".into(),
                    _ => "absent".into(),
                },
                4 => {
                    now += value;
                    "later".into()
                }
                _ => {
                    list.clear();
                    "cleared".into()
                }
            });
            expected.push(list.len().to_string());
        }
        cases.push(json!([capacity, ttl, ops]));
    }
    let got = run(&format!("{PRELUDE}{CACHE}"), &Value::Array(cases));
    for (i, (got, want)) in got.iter().zip(&expected).enumerate() {
        assert_eq!(got, want, "line {i}");
    }
    assert_eq!(got.len(), expected.len());
}

// ---------------------------------------------------------------------------
// Rate limiter and breaker
// ---------------------------------------------------------------------------

const RESILIENCE: &str = r#"
import std.time.clock.{clock_manual}
import std.resilience.limit.{token_bucket}
import std.resilience.breaker.{breaker, BreakerConfig, BreakerState, Permit}

public func main() {
    for c in cases() {
        let clock = clock_manual()
        let bucket = token_bucket(number(c, 0), number(c, 1), clock)
        let config = BreakerConfig { failure_percent: number(c, 2), min_calls: number(c, 3), window_millis: number(c, 4), open_millis: number(c, 5) }
        let b = breaker(config, clock)
        let permits: [Permit] = []
        for op in c.at(6)!.as_array()! {
            let kind = number(op, 0)
            let n = number(op, 1)
            if kind == 0 {
                println(if bucket.try_take(n) { "taken" } else { "refused" })
            } else if kind == 1 {
                if let w = bucket.wait_millis(n) { println(w.to_string()) } else { println("never") }
            } else if kind == 2 {
                println(bucket.available().to_string())
            } else if kind == 3 {
                clock.advance_millis(n)
                println("later")
            } else if kind == 4 {
                if let p = b.admit() {
                    permits.push(p)
                    println("admitted")
                } else {
                    println("not admitted")
                }
            } else if kind == 5 {
                if permits.len() > 0 {
                    b.record(permits[(n as usize) % permits.len()], number(op, 2) == 1)
                }
                println("recorded")
            } else {
                match b.state() {
                    BreakerState.Closed -> println("closed"),
                    BreakerState.Open -> println("open"),
                    BreakerState.HalfOpen -> println("half open"),
                }
            }
        }
    }
}
"#;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Closed,
    Open,
    Half,
}

struct Breaker {
    percent: u64,
    min: u64,
    window: u64,
    open: u64,
    state: State,
    epoch: u64,
    start: u64,
    calls: u64,
    failures: u64,
    since: u64,
    probing: bool,
}

impl Breaker {
    fn go(&mut self, state: State, now: u64) {
        self.state = state;
        self.epoch += 1;
        (self.start, self.calls, self.failures) = (now, 0, 0);
        (self.since, self.probing) = (now, false);
    }
    fn state(&mut self, now: u64) -> State {
        if self.state == State::Open && now - self.since >= self.open {
            self.go(State::Half, now);
        }
        self.state
    }
    fn admit(&mut self, now: u64) -> Option<u64> {
        match self.state(now) {
            State::Closed => Some(self.epoch),
            State::Open => None,
            State::Half if self.probing && now - self.since < self.open => None,
            State::Half => {
                self.epoch += 1;
                (self.since, self.probing) = (now, true);
                Some(self.epoch)
            }
        }
    }
    fn record(&mut self, permit: u64, succeeded: bool, now: u64) {
        if permit != self.epoch {
            return;
        }
        match self.state {
            State::Open => {}
            State::Half => self.go(
                if succeeded {
                    State::Closed
                } else {
                    State::Open
                },
                now,
            ),
            State::Closed => {
                if now - self.start >= self.window {
                    (self.start, self.calls, self.failures) = (now, 0, 0);
                }
                self.calls += 1;
                self.failures += u64::from(!succeeded);
                if self.failures > 0
                    && self.calls >= self.min
                    && self.failures * 100 >= self.calls * self.percent
                {
                    self.go(State::Open, now);
                }
            }
        }
    }
}

#[test]
fn the_rate_limiter_and_the_breaker_follow_their_rules() {
    let mut rng = Rng(0x5eed_0004);
    let mut cases = Vec::new();
    let mut expected: Vec<String> = Vec::new();
    for _ in 0..200 {
        let capacity = rng.below(6);
        let rate = [0, 1, 3, 100, 1000, 5000][rng.below(6) as usize];
        let percent = [0, 10, 50, 100][rng.below(4) as usize];
        let min = rng.below(5);
        let window = 1 + rng.below(200);
        let open = rng.below(100);
        let (mut now, mut seen) = (0u64, 0u64);
        let full = u128::from(capacity) * 1000;
        let mut level = full;
        let mut b = Breaker {
            percent,
            min,
            window,
            open,
            state: State::Closed,
            epoch: 0,
            start: 0,
            calls: 0,
            failures: 0,
            since: 0,
            probing: false,
        };
        let mut permits = Vec::new();
        let mut ops = Vec::new();
        for _ in 0..200 {
            let kind = rng.below(7);
            let n = match kind {
                3 if rng.below(10) == 0 => rng.below(1_000_000),
                3 => rng.below(120),
                5 => rng.below(64),
                _ => rng.below(7),
            };
            let ok = u64::from(rng.below(3) != 0);
            ops.push(json!([kind, n, ok]));
            let refill = |level: &mut u128, seen: &mut u64| {
                *level = full.min(*level + u128::from(now - *seen) * rate);
                *seen = now;
            };
            let cost = u128::from(n) * 1000;
            expected.push(match kind {
                0 => {
                    refill(&mut level, &mut seen);
                    if cost <= level {
                        level -= cost;
                        "taken".into()
                    } else {
                        "refused".into()
                    }
                }
                1 => {
                    refill(&mut level, &mut seen);
                    if cost > full {
                        "never".into()
                    } else if cost <= level {
                        "0".into()
                    } else if rate == 0 {
                        "never".into()
                    } else {
                        (cost - level).div_ceil(rate).to_string()
                    }
                }
                2 => {
                    refill(&mut level, &mut seen);
                    (level / 1000).to_string()
                }
                3 => {
                    now += n;
                    "later".into()
                }
                4 => match b.admit(now) {
                    Some(p) => {
                        permits.push(p);
                        "admitted".into()
                    }
                    None => "not admitted".into(),
                },
                5 => {
                    if !permits.is_empty() {
                        // Mostly the newest: an old permit is ignored.
                        let at = if n < 48 {
                            permits.len() - 1
                        } else {
                            n as usize % permits.len()
                        };
                        ops.pop();
                        ops.push(json!([kind, at, ok]));
                        b.record(permits[at], ok == 1, now);
                    }
                    "recorded".into()
                }
                _ => match b.state(now) {
                    State::Closed => "closed".into(),
                    State::Open => "open".into(),
                    State::Half => "half open".into(),
                },
            });
        }
        cases.push(json!([capacity, rate, percent, min, window, open, ops]));
    }
    let count = |what: &str| expected.iter().filter(|l| *l == what).count();
    assert!(count("open") > 200 && count("half open") > 200 && count("not admitted") > 200);
    let got = run(&format!("{PRELUDE}{RESILIENCE}"), &Value::Array(cases));
    for (i, (got, want)) in got.iter().zip(&expected).enumerate() {
        assert_eq!(got, want, "line {i}");
    }
    assert_eq!(got.len(), expected.len());
}

// ---------------------------------------------------------------------------
// Retry
// ---------------------------------------------------------------------------

const RETRY: &str = r#"
import std.time.clock.{clock_manual}
import std.random.rng.{rng_seeded}
import std.resilience.retry.{retry, retry_delay_millis, RetryPolicy, Backoff}
import std.resilience.breaker.{breaker, breaker_config, breaker_call, BreakerError}

public class Count {
    n: u64,
}

public func main() {
    let rng = rng_seeded(7)
    for c in cases() {
        let kind = number(c, 3)
        let backoff = if kind == 0 { Backoff.Constant } else if kind == 1 { Backoff.Linear } else { Backoff.Exponential }
        let policy = RetryPolicy { max_attempts: number(c, 0), base_millis: number(c, 1), max_millis: number(c, 2), backoff: backoff, jitter: false }
        let succeed_at = number(c, 4)
        let fatal_at = number(c, 5)
        let clock = clock_manual()
        let calls = Count { n: 0 }
        let out: Result[u64, u64] = retry(policy, clock, rng, func(attempt) {
            calls.n += 1
            if attempt == succeed_at { Result.Ok(attempt) } else { Result.Err(attempt) }
        }, func(e) { e != fatal_at })
        let word = match out { Result.Ok(v) -> "ok " + v.to_string(), Result.Err(e) -> "err " + e.to_string() }
        println(word + " calls " + calls.n.to_string() + " waited " + clock.now_millis().to_string())
        var jittered = policy
        jittered.jitter = true
        var inside = true
        var i: u64 = 1
        while i < 40 {
            let full = retry_delay_millis(policy, i, rng)
            let got = retry_delay_millis(jittered, i, rng)
            inside = inside && got <= full && got >= full - full / 2
            i += 1
        }
        println(if inside { "inside" } else { "outside" })
    }
    // A breaker that opens on the first failure refuses the second call.
    var config = breaker_config()
    config.min_calls = 1
    let b = breaker(config, clock_manual())
    var i = 0
    while i < 2 {
        let out: Result[u64, BreakerError[u64]] = breaker_call(b, func() { Result.Err(3 as u64) })
        match out {
            Result.Ok(_) -> println("ran"),
            Result.Err(e) -> match e { BreakerError.Refused -> println("refused"), BreakerError.Failed(x) -> println("failed " + x.to_string()) },
        }
        i += 1
    }
}
"#;

#[test]
fn retry_waits_longer_each_time_and_stops() {
    let mut rng = Rng(0x5eed_0005);
    let mut cases = Vec::new();
    let mut expected: Vec<String> = Vec::new();
    for i in 0..400 {
        let attempts = rng.below(7);
        let mut base = rng.below(50);
        let mut max = rng.below(500);
        // The largest numbers must neither overflow nor pass the cap.
        if i % 50 == 0 {
            (base, max) = (1 << 61, 1 << 62);
        }
        let attempts = if i % 50 == 0 { 4 } else { attempts };
        let kind = rng.below(3);
        let succeed_at = rng.below(9);
        let fatal_at = rng.below(12);
        cases.push(json!([attempts, base, max, kind, succeed_at, fatal_at]));
        let mut waited: u128 = 0;
        let mut attempt = 1;
        let word = loop {
            if attempt == succeed_at {
                break format!("ok {attempt}");
            }
            if attempt >= attempts.max(1) || attempt == fatal_at {
                break format!("err {attempt}");
            }
            let grown = u128::from(base)
                * match kind {
                    0 => 1,
                    1 => u128::from(attempt),
                    _ => 1 << (attempt - 1),
                };
            waited += grown.min(u128::from(max));
            attempt += 1;
        };
        expected.push(format!("{word} calls {attempt} waited {}", waited as u64));
        expected.push("inside".into());
    }
    expected.push("failed 3".into());
    expected.push("refused".into());
    let got = run(&format!("{PRELUDE}{RETRY}"), &Value::Array(cases));
    for (i, (got, want)) in got.iter().zip(&expected).enumerate() {
        assert_eq!(got, want, "line {i}");
    }
    assert_eq!(got.len(), expected.len());
}
