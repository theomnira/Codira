//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Tests of `std.regex.regex` through the real `codira` binary: one Codira
//!   program (`HARNESS`) reads a file of cases (a pattern, a text and a
//!   template) and prints, for each, every match with its groups, the pieces
//!   between the matches and the text with the matches replaced.
//! - The `regex-lite` crate is the oracle: thousands of patterns made from a
//!   seeded generator, and patterns broken at random, must be accepted or
//!   refused alike and give the same answers.
//! - What the two do not share: the kinds of refusals, limits on a pattern's
//!   size and depth, and `replace_with`.
//! - A pattern that takes a backtracking engine exponential time is matched
//!   in time proportional to the text.

use std::{
    path::Path,
    process::{Command, Output},
    time::Duration,
};

use serde_json::{json, Value};

const HARNESS: &str = r#"
import std.json.json.{Json, JsonObject, parse, to_string}
import std.fs.file.{read_file}
import std.sys.terminate.{panic}
import std.regex.regex.{Regex, Captures}

func groups(c: Captures) -> Json {
    let out: [Json] = []
    var i: usize = 0
    while i < c.len() {
        if let m = c.get(i) {
            out.push(Json.Arr([Json.Int(m.start as i64), Json.Int(m.end as i64), Json.Str(m.text)]))
        } else {
            out.push(Json.Null)
        }
        i += 1
    }
    Json.Arr(out)
}

func answer(pattern: String, text: String, template: String) -> Json {
    match Regex.new(pattern) {
        Result.Err(_) -> Json.Null,
        Result.Ok(re) -> {
            let all = re.captures_all(text)
            let found = re.find_all(text)
            let same = all.len() == found.len() && re.is_match(text) == (found.len() > 0)
            let first = if let m = re.find(text) { m.start == found[0].start && m.end == found[0].end } else { found.len() == 0 }
            Json.Obj(JsonObject.new()
                .with("agrees", Json.Bool(same && first))
                .with("all", Json.Arr(all.map(func(c) { groups(c) })))
                .with("split", Json.Arr(re.split(text).map(func(s) { Json.Str(s) })))
                .with("replaced", Json.Str(re.replace_all(text, template)))
                .with("once", Json.Str(re.replace(text, template)))
                .with("names", Json.Arr(re.group_names().map(func(s) { Json.Str(s) }))))
        }
    }
}

public func main() {
    let bytes = match read_file("cases.json") { Result.Ok(b) -> b, Result.Err(_) -> panic("no cases") }
    let cases = match parse(string_from_utf8(bytes)!) { Result.Ok(v) -> v.as_array()!, Result.Err(_) -> panic("bad cases") }
    for c in cases {
        println(to_string(answer(c.at(0)!.as_str()!, c.at(1)!.as_str()!, c.at(2)!.as_str()!)))
    }
}
"#;

fn package(source: &str) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_std_regex")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    dir
}

fn run(dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .arg("run")
        .arg("--color")
        .arg("disable")
        .current_dir(dir)
        .env(
            "CODIRA_STD_PATH",
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../std")
                .canonicalize()
                .unwrap(),
        )
        .output()
        .expect("failed to spawn codira")
}

fn stdout_of(source: &str) -> String {
    let dir = package(source);
    let output = run(dir.path());
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "codira run failed\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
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
    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 32) as usize) % n
    }
    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }
}

const ATOMS: &[&str] = &[
    "a",
    "b",
    "c",
    "A",
    "B",
    "_",
    "1",
    "7",
    " ",
    "-",
    "é",
    "😀",
    "ß",
    ".",
    ".",
    "\\d",
    "\\w",
    "\\s",
    "\\D",
    "\\W",
    "\\S",
    "\\n",
    "\\t",
    "\\.",
    "\\x41",
    "\\x{e9}",
    "\\u00E9",
    "[ab]",
    "[^ab]",
    "[a-c1]",
    "[^\\w]",
    "[\\d_]",
    "[A-Z]",
    "[é-ü]",
    "[^é]",
    "[]a]",
    "[^]a]",
    "[a-]",
    "[-a]",
    "[[:alpha:]]",
    "[[:^digit:]a]",
    "[\\n ]",
    "[\\]\\\\]",
    "[\\D7]",
];
const PLACES: &[&str] = &["^", "$", "\\A", "\\z", "\\b", "\\B"];
const REPEATS: &[&str] = &[
    "*", "+", "?", "*?", "+?", "??", "{2}", "{1,2}", "{0,2}", "{0}", "{1,}", "{2,}?", "{0,1}?",
    "{1,3}?",
];
const TEXTS: &[&str] = &[
    "a", "b", "c", "A", "B", "C", "_", "1", "7", " ", "-", "é", "😀", "ß", "\n", "\t", ".", "]",
    "\\", "É",
];
const TEMPLATES: &[&str] = &[
    "<$0>", "$1-$2", "${1}x", "$$", "$n1", "", "$", "$9", "a${n2", "${n1}$1x", "$-", "é$0",
];

/// A pattern of the grammar both sides read.
fn pattern(rng: &mut Rng, depth: usize, names: &mut usize) -> String {
    let mut out = String::new();
    let sides = if rng.below(4) == 0 {
        2 + rng.below(2)
    } else {
        1
    };
    for side in 0..sides {
        if side > 0 {
            out.push('|');
        }
        for _ in 0..rng.below(4) {
            match rng.below(12) {
                0 => out += rng.pick(PLACES),
                1..=4 if depth > 0 => {
                    match rng.below(7) {
                        0 => out += "(?:",
                        1 => {
                            *names += 1;
                            out += &format!("(?P<n{names}>");
                        }
                        2 => out += rng.pick(&["(?i:", "(?s:", "(?m:", "(?im-s:", "(?-i:"]),
                        3 => out += "((?i)",
                        _ => out.push('('),
                    }
                    out += &pattern(rng, depth - 1, names);
                    out.push(')');
                    // Not `{0}`: the oracle then forgets the group.
                    let repeat = rng.pick(REPEATS);
                    if repeat != "{0}" && rng.below(2) == 0 {
                        out += repeat;
                    }
                }
                _ => {
                    out += rng.pick(ATOMS);
                    if rng.below(3) == 0 {
                        out += rng.pick(REPEATS);
                        if rng.below(12) == 0 {
                            out += rng.pick(REPEATS);
                        }
                    }
                }
            }
        }
    }
    out
}

fn text(rng: &mut Rng) -> String {
    (0..rng.below(14)).map(|_| rng.pick(TEXTS)).collect()
}

/// What the oracle says of a case, in the harness's form.
fn expected(pattern: &str, text: &str, template: &str) -> Value {
    let Ok(re) = regex_lite::Regex::new(pattern) else {
        return Value::Null;
    };
    let all: Vec<Value> = re
        .captures_iter(text)
        .map(|c| {
            (0..c.len())
                .map(|i| c.get(i).map(|m| json!([m.start(), m.end(), m.as_str()])))
                .collect::<Vec<_>>()
                .into()
        })
        .collect();
    json!({
        "agrees": true,
        "all": all,
        "split": re.split(text).collect::<Vec<_>>(),
        "replaced": re.replace_all(text, template),
        "once": re.replace(text, template),
        "names": re.capture_names().map(|n| n.unwrap_or("")).collect::<Vec<_>>(),
    })
}

fn check(cases: &[(String, String, String)]) -> usize {
    let dir = package(HARNESS);
    std::fs::write(
        dir.path().join("cases.json"),
        serde_json::to_string(cases).unwrap(),
    )
    .unwrap();
    let output = run(dir.path());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), cases.len());
    let mut refused = 0;
    let mut wrong = Vec::new();
    for ((pattern, text, template), line) in cases.iter().zip(lines) {
        let expected = expected(pattern, text, template);
        let got: Value = serde_json::from_str(line).unwrap();
        refused += usize::from(expected.is_null());
        if got != expected {
            wrong.push(format!(
                "pattern {pattern:?} text {text:?} template {template:?}\n  codira   {got}\n  expected {expected}"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} cases differ:\n{}",
        wrong.len(),
        cases.len(),
        wrong[..wrong.len().min(12)].join("\n")
    );
    refused
}

#[test]
fn random_patterns_match_as_the_oracle_says() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut cases = Vec::new();
    for _ in 0..4000 {
        let p = pattern(&mut rng, 3, &mut 0);
        for _ in 0..3 {
            cases.push((p.clone(), text(&mut rng), rng.pick(TEMPLATES).to_string()));
        }
    }
    let refused = check(&cases);
    assert_eq!(refused, 0, "the generator makes patterns both sides read");
}

#[test]
fn broken_patterns_are_refused_as_the_oracle_refuses_them() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let bits = [
        "(", ")", "[", "]", "{", "}", "*", "+", "?", "|", "^", "$", "\\", "-", ",", "2", "a", ":",
        "<", "P", "é", "0", "x",
    ];
    // Read by the oracle alone: `\<` and `\>` (edges of words), comments
    // (`(?x)`), group names with other signs, and how often to change flags.
    let theirs =
        regex_lite::Regex::new(r"\\[<>]|\(\?[ims-]*x|\(\?P?<\w*[^\w>]|\(\?[ims-]+\)[{*+?]")
            .unwrap();
    let mut cases = Vec::new();
    for _ in 0..4000 {
        let mut p: Vec<char> = pattern(&mut rng, 2, &mut 0).chars().collect();
        for _ in 0..1 + rng.below(3) {
            let at = rng.below(p.len() + 1);
            if at < p.len() && rng.below(2) == 0 {
                p.remove(at);
            } else {
                p.insert(at, rng.pick(&bits).chars().next().unwrap());
            }
        }
        let p: String = p.into_iter().collect();
        if !theirs.is_match(&p) {
            cases.push((p, text(&mut rng), "$1".to_string()));
        }
    }
    let refused = check(&cases);
    assert!(refused > 500 && refused < 3500, "{refused} refused");
}

#[test]
fn refusals_say_what_and_where() {
    let out = stdout_of(
        r#"
import std.regex.regex.{Regex, RegexError, escape}
import std.sys.terminate.{panic}
func say(p: String) {
    match Regex.new(p) {
        Result.Ok(re) -> { let n = re.group_count(); println(f"ok {n}") },
        Result.Err(RegexError.Syntax(_, at)) -> println(f"syntax {at}"),
        Result.Err(RegexError.Unsupported(_, at)) -> println(f"unsupported {at}"),
        Result.Err(RegexError.TooLarge) -> println("too large"),
    }
}
func re(p: String) -> Regex {
    match Regex.new(p) { Result.Ok(r) -> r, Result.Err(_) -> panic("refused") }
}
public func main() {
    say("a(b)(?<x>c)")
    say("ab(c")
    say("ab)c")
    say("é*[z")
    say("x(?=a)")
    say("x(?<!a)")
    say("(a)\\1")
    say("\\p{L}")
    say("(((a{500}){500}){500}")
    say("((a{500}){500}){500}")
    say("(".repeat(100000))
    say("(".repeat(150) + "a" + ")".repeat(150))
    let odd = "a.b*c[é] \\ $^ x-y #".to_string()
    let exact = re("^" + escape(odd) + "$")
    let yes = exact.is_match(odd)
    let no = exact.is_match("aXb*c[é] \\ $^ x-y #")
    println(f"{yes} {no}")
    let up = re("[a-z]+").replace_with("ab 12 cd", func(c) { c.text(0)!.to_upper() })
    println(up)
    let from = re("\\bb").find_from("ab b", 1)!
    println(f"{from.start}")
}
"#,
    );
    assert_eq!(
        out,
        "ok 3\nsyntax 2\nsyntax 2\nsyntax 3\nunsupported 1\nunsupported 1\nunsupported 5\nunsupported 2\n\
         syntax 0\ntoo large\ntoo large\nok 151\ntrue false\nAB 12 CD\n3\n"
    );
}

#[test]
fn a_search_takes_linear_time() {
    let out = stdout_of(
        r#"
import std.regex.regex.{Regex}
import std.sys.terminate.{panic}
import std.time.time.{perf_counter}
public func main() {
    for p in ["(a+)+$", "(a|a)*b", "(a*)*c", "(.*)(.*)(.*)(.*)x"] {
        let re = match Regex.new(p.to_string()) { Result.Ok(r) -> r, Result.Err(_) -> panic("refused") }
        // The search from each place is one search, so a hundred thousand
        // characters are a hundred thousand steps.
        let text = "a".repeat(100000) + "!"
        let start = perf_counter()
        let found = re.is_match(text)
        let took = perf_counter() - start
        println(f"{found} {took}")
    }
}
"#,
    );
    let lines: Vec<(&str, f64)> = out
        .lines()
        .map(|l| l.split_once(' ').unwrap())
        .map(|(found, took)| (found, took.parse().unwrap()))
        .collect();
    assert_eq!(lines.len(), 4);
    for (found, took) in lines {
        assert_eq!(found, "false");
        assert!(
            Duration::from_secs_f64(took) < Duration::from_secs(20),
            "{took} seconds"
        );
    }
}
