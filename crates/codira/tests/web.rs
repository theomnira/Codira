//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Builds packages with `codira build --target web` and runs the result in
//!   Node.js and in Bun, whichever are installed: every kind of value crossing
//!   both ways, calls that wait for promises, a collection at every allocation,
//!   and that nothing is left behind.
//! - Holds the generated code to its size budget.
//! - What cannot be built for the web is refused with a reason.
//!
//! `scripts/web_browsers.cjs` runs the same scripts in browsers.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// The most JavaScript a program's module may be, gzipped.
const GLUE_BUDGET: usize = 10 * 1024;

fn package(source: &str) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_web")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    dir
}

fn build(root: &Path, mode: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codira"))
        .args([
            "build", "--target", "web", "--color", "disable", "--mode", mode,
        ])
        .arg("--manifest-path")
        .arg(root.join("codira.toml"))
        .output()
        .expect("failed to spawn codira")
}

/// The module of a package built in `root`, or `None` if this compiler was
/// built without the web runtime.
fn built(root: &Path, mode: &str) -> Option<PathBuf> {
    let output = build(root, mode);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("built without the web runtime") {
        eprintln!("skipped: the compiler was built without the `wasm32-unknown-unknown` target");
        return None;
    }
    assert!(output.status.success(), "build failed:\n{stderr}");
    Some(root.join("target/web/app.js"))
}

/// Runs `script` with each JavaScript runtime that is installed.
fn run(script: &str, module: &Path, expected: &str) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/web")
        .join(script);
    for runtime in ["node", "bun"] {
        let mut command = Command::new(runtime);
        if runtime == "node" {
            // For the check that nothing is left behind.
            command.arg("--expose-gc");
        }
        // `import()` takes a URL; a Windows path is not one.
        let url = format!(
            "file:///{}",
            module
                .display()
                .to_string()
                .replace('\\', "/")
                .trim_start_matches('/')
        );
        let Ok(output) = command.arg(&script).arg(url).output() else {
            eprintln!("skipped: `{runtime}` is not on PATH");
            continue;
        };
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == expected,
            "{runtime} {} failed:\n{}{}",
            script.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn every_value_crosses_and_nothing_leaks() {
    let dir = package(include_str!("web/crossing.code"));
    if let Some(module) = built(dir.path(), "dev") {
        run("crossing.mjs", &module, "everything crosses");
    }
}

#[test]
fn calls_wait_for_promises() {
    let dir = package(include_str!("web/waiting.code"));
    if let Some(module) = built(dir.path(), "dev") {
        run("waiting.mjs", &module, "calls wait and go on");
    }
}

/// `Map`, the router, the cache and the limiter need the runtime's hash keys
/// and locks, which a page provides itself. Snappy is all Codira.
#[test]
fn std_containers_work_in_a_page() {
    let dir = package(
        r#"
import std.collections.lru_cache.{LruCache}
import std.resilience.limit.{TokenBucket, token_bucket}
import std.time.clock.{clock_system}
import std.compress.snappy.{snappy_frame, snappy_unframe}
import std.http.router.{Router, router, Lookup}

func routes() -> Router[send func() -> i64] {
    let made: Router[send func() -> i64] = router()
    let one: send func() -> i64 = func() { 1 }
    let _ = made.add("GET", "/a", one)
    made
}

let ROUTES: Router[send func() -> i64] = routes()
let SEEN: LruCache[String, i64] = LruCache.new(8)
let BUCKET: TokenBucket = token_bucket(1, 0, clock_system())

@export
public func route(name: String) -> i64 {
    let path = f"/{name}"
    let found = match ROUTES.lookup("GET", path) {
        Lookup.Found(m) -> (m.handler)(),
        _ -> 0,
    }
    SEEN.set(path, found)
    found
}

// The length of 1000 bytes after Snappy there and back, with its checksums.
@export
public func packed() -> i64 {
    let data: [u8] = array_filled(7, 1000)
    match snappy_unframe(snappy_frame(data), 1000) {
        Result.Ok(back) -> back.len() as i64,
        Result.Err(_) -> -1,
    }
}

// The entries in the cache, plus 10 for each of the two takes that succeed.
@export
public func count() -> i64 {
    var n = SEEN.len() as i64
    if BUCKET.try_take(1) { n += 10 }
    if BUCKET.try_take(1) { n += 10 }
    n
}
"#,
    );
    if let Some(module) = built(dir.path(), "dev") {
        run("std.mjs", &module, "1 0 1 12 1000");
    }
}

#[test]
fn a_javascript_module_is_imported_from_its_declarations() {
    let dir = package(
        r#"
import root.shapes.*

public class Seen {
    var text: String,
}

@export
@async
public func use_library() -> String {
    let counter = counter_new("hits");
    counter_add(counter, 2.0);
    counter_add(counter, 3.0);
    let name = counter_get_name(counter);
    let total = counter_get_total(counter);
    let p = midpoint(Point { x: 0.0, y: 2.0 }, Point { x: 4.0, y: 0.0 });
    let tree = Tree { size: 1.0, children: [Tree { size: 2.0, children: [] }] };
    let size = totalSize(tree);
    let shouted = shout(name, Mode.loud);
    let words = split("a b c");
    let count = words.len();
    let found = match find("x") { nil -> "none", _ -> "some" };
    let later = doubleLater(21.0);
    let x = p.x;
    let y = p.y;
    let version = VERSION();
    let plain = join(words);
    let seen = Seen { text: "".to_string() };
    let options = options_new("t:");
    options_set_sep(options, "-");
    options_set_limit(options, 2.0);
    options_set_onPart(options, func(part) { seen.text = part });
    let joined = join_with(words, options);
    let sep = if let s = options_get_sep(options) { s } else { "?".to_string() };
    let heard = seen.text;
    f"{shouted} {total} {x} {y} {size} {count} {found} {later} {version} {plain} {joined} {sep} {heard}"
}
"#,
    );
    std::fs::write(
        dir.path().join("shapes.d.ts"),
        include_str!("web/shapes.d.ts"),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["import-ts", "--module", "../../shapes.mjs", "-o"])
        .arg(dir.path().join("src/shapes.code"))
        .arg(dir.path().join("shapes.d.ts"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::write(
        dir.path().join("shapes.mjs"),
        include_str!("web/shapes.mjs"),
    )
    .unwrap();
    if let Some(module) = built(dir.path(), "release") {
        run(
            "imported.mjs",
            &module,
            "HITS! 5.0 2.0 1.0 3.0 3 none 42.0 1.0 a+b+c t:a-b - a-b",
        );
    }
}

#[test]
fn the_generated_code_is_small() {
    let zipped = |path: &Path| -> Option<usize> {
        let script = "process.stdout.write(String(require('zlib').gzipSync(\
                      require('fs').readFileSync(process.argv[1]), { level: 9 }).length))";
        let output = Command::new("node")
            .args(["-e", script])
            .arg(path)
            .output()
            .ok()?;
        String::from_utf8_lossy(&output.stdout).parse().ok()
    };
    for (source, wasm_budget, glue_budget) in [
        (
            "@export\npublic func add(a: i32, b: i32) -> i32 { a + b }\n",
            300,
            2 * 1024,
        ),
        (include_str!("web/crossing.code"), 10 * 1024, GLUE_BUDGET),
    ] {
        let dir = package(source);
        let Some(module) = built(dir.path(), "release") else {
            return;
        };
        let wasm = module.with_extension("wasm");
        let (Some(wasm), Some(glue)) = (zipped(&wasm), zipped(&module)) else {
            eprintln!("skipped: `node` is not on PATH");
            return;
        };
        eprintln!("wasm {wasm} bytes gzipped, glue {glue} bytes gzipped");
        assert!(wasm <= wasm_budget, "the module is {wasm} bytes gzipped");
        assert!(glue <= glue_budget, "the glue is {glue} bytes gzipped");
    }
}

#[test]
fn a_build_over_the_size_budget_fails() {
    let dir = package("@export\npublic func f() -> i32 { 1 }\n");
    let over = |extra: &[&str], mode: &str| {
        Command::new(env!("CARGO_BIN_EXE_codira"))
            .args([
                "build", "--target", "web", "--color", "disable", "--mode", mode,
            ])
            .args(extra)
            .arg("--manifest-path")
            .arg(dir.path().join("codira.toml"))
            .output()
            .expect("failed to spawn codira")
    };
    if built(dir.path(), "release").is_none() {
        return;
    }
    let output = over(&["--max-glue", "100"], "release");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("over the budget of 100"), "{stderr}");
    // A development build is not what is shipped.
    assert!(over(&["--max-glue", "100"], "dev").status.success());
}

#[test]
fn what_cannot_cross_is_refused() {
    for (source, reason) in [
        (
            "@export\npublic func f(s: str) -> i32 { 0 }\n",
            "a `str` cannot cross",
        ),
        ("func f() {}\n", "it has nothing a page could call"),
        (
            "extern \"js\" {\n    @js(\"get x\")\n    func x() -> i32;\n}\n\
             @export\npublic func f() -> i32 { x() }\n",
            "does not fit its parameters",
        ),
        (
            "extern \"js\" {\n    @js(\"a b c\")\n    func x() -> i32;\n}\n\
             @export\npublic func f() -> i32 { x() }\n",
            "is not the name of anything in JavaScript",
        ),
    ] {
        let dir = package(source);
        let output = build(dir.path(), "release");
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("built without the web runtime") {
            return;
        }
        assert!(!output.status.success(), "{source}");
        assert!(stderr.contains(reason), "{source}\n{stderr}");
    }
}
