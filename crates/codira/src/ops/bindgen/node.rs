//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Renders a Node-API addon for a Codira library, with an ES module and
//!   TypeScript declarations around it, and compiles it.
//!
//! Node-API is a C interface that does not change between versions, so one
//! compiled addon loads in every version of Node.js and Bun that has it.
//! `bun:ffi`, the other JavaScript output, is quicker to set up (nothing is
//! compiled) but Bun calls it experimental, and it passes whatever it is
//! given: a string where a number belongs arrives as some number. An addon
//! checks each argument and throws.

use std::{fmt::Write as _, path::Path, process::Command};

use anyhow::anyhow;

use super::{c_type, comment_text, is_ascii_identifier, Export, Exports, Runtime, Scalar};

/// What every addon starts with: the part of `node_api.h` it uses (declared
/// here so that no headers have to be installed), and the conversions.
const PRELUDE: &str = include_str!("node_prelude.c");

/// What a Codira library needs of whoever loads it, when that is not the
/// Codira runtime: panics that end the call and not the process, and memory.
const HOST: &str = include_str!("host.c");

/// The part of the Codira ABI that [`HOST`] is compiled against.
fn abi_constants() -> String {
    use codira_abi::{Guid, PrimitiveType};

    fn row<T: PrimitiveType>(size: usize) -> (&'static Guid, usize) {
        (T::guid(), size)
    }
    let mut out = format!(
        "\n#define CODIRA_ABI_VERSION {}u\n\
         static const struct {{ uint8_t guid[16]; uint8_t size; }} codira_primitives[] = {{\n",
        codira_abi::ABI_VERSION
    );
    for (guid, size) in [
        row::<i8>(1),
        row::<i16>(2),
        row::<i32>(4),
        row::<i64>(8),
        row::<i128>(16),
        row::<u8>(1),
        row::<u16>(2),
        row::<u32>(4),
        row::<u64>(8),
        row::<u128>(16),
        row::<f32>(4),
        row::<f64>(8),
        row::<bool>(1),
        row::<()>(0),
    ] {
        let bytes: Vec<String> = guid.0.iter().map(u8::to_string).collect();
        let _ = writeln!(out, "    {{{{{}}}, {size}}},", bytes.join(","));
    }
    out.push_str("};\n\n");
    out
}

/// The names of an [`Export`]'s conversions in the prelude, `get_<this>` and
/// `make_<this>`.
const fn conversion(scalar: Scalar) -> &'static str {
    match scalar {
        Scalar::Bool => "bool",
        Scalar::I8 => "i8",
        Scalar::I16 => "i16",
        Scalar::I32 => "i32",
        Scalar::I64 => "i64",
        Scalar::Isize => "isize",
        Scalar::U8 => "u8",
        Scalar::U16 => "u16",
        Scalar::U32 => "u32",
        Scalar::U64 => "u64",
        Scalar::Usize => "usize",
        Scalar::F32 => "f32",
        Scalar::F64 => "f64",
    }
}

/// The TypeScript type of a parameter.
const fn parameter_type(scalar: Scalar) -> &'static str {
    match scalar {
        Scalar::Bool => "boolean",
        Scalar::I64 | Scalar::U64 => "number | bigint",
        Scalar::Isize | Scalar::Usize => "number | bigint | ArrayBuffer | ArrayBufferView",
        _ => "number",
    }
}

/// The TypeScript type of a result.
const fn result_type(scalar: Option<Scalar>) -> &'static str {
    match scalar {
        None => "void",
        Some(Scalar::Bool) => "boolean",
        Some(Scalar::I64 | Scalar::U64 | Scalar::Isize | Scalar::Usize) => "number | bigint",
        Some(_) => "number",
    }
}

/// `text` as a C string literal, byte by byte: a name may be any Unicode
/// identifier and a path anything at all.
fn c_string(text: &str) -> String {
    let mut out = String::from("\"");
    for byte in text.bytes() {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            // `?` too, so that no trigraph can form.
            b'?' => out.push_str("\\?"),
            b' '..=b'~' => out.push(char::from(byte)),
            // Always three digits: a digit after it stays its own character.
            _ => {
                let _ = write!(out, "\\{byte:03o}");
            }
        }
    }
    out.push('"');
    out
}

fn wrapper(out: &mut String, index: usize, export: &Export) {
    let count = export.params.len();
    let types = if count == 0 {
        "void".to_owned()
    } else {
        export
            .params
            .iter()
            .map(|p| c_type(*p))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let ret = export.ret.map_or("void", c_type);
    let _ = writeln!(
        out,
        "\n/* {} */\nstatic napi_value call_{index}(napi_env env, napi_callback_info info) {{",
        comment_text(&export.name)
    );
    let _ = writeln!(
        out,
        "    static const char name[] = {};",
        c_string(&export.name)
    );
    // One element at least: C has no empty arrays.
    let _ = writeln!(out, "    napi_value given[{}];", count.max(1));
    let _ = writeln!(out, "    void *address;");
    let _ = writeln!(
        out,
        "    if (!arguments(env, info, name, {count}, given, &address)) return NULL;"
    );
    for (i, param) in export.params.iter().enumerate() {
        let _ = writeln!(out, "    {} a{i};", c_type(*param));
        let _ = writeln!(
            out,
            "    if (!get_{}(env, given[{i}], name, {}, &a{i})) return NULL;",
            conversion(*param),
            i + 1
        );
    }
    let arguments = (0..count)
        .map(|i| format!("a{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let call = format!("(({ret} (*)({types}))address)({arguments})");
    let statement = match export.ret {
        Some(scalar) => {
            let _ = writeln!(out, "    {} result;", c_type(scalar));
            format!("result = {call}")
        }
        None => call,
    };
    let _ = writeln!(
        out,
        "    if (guarded) CODIRA_CALL({statement}, return panicked(env, name));\n    \
         else {statement};"
    );
    let _ = match export.ret {
        Some(scalar) => writeln!(out, "    return make_{}(env, result);", conversion(scalar)),
        None => writeln!(out, "    return NULL;"),
    };
    out.push_str("}\n");
}

/// The C source of the addon, which loads `library` (see the prelude's
/// `open_library` for where it looks).
pub(super) fn render(exports: &Exports, library: &str) -> String {
    let (bound, skipped) = super::partition(exports, Runtime::Node);
    let (declarations, functions) = PRELUDE
        .split_once("/* HOST */\n")
        .expect("the prelude says where the host goes");
    let mut out = [declarations, &abi_constants(), HOST, functions].concat();
    if !skipped.is_empty() {
        out.push_str("\n/* Not bound, with the reason for each:\n");
        for (name, reason) in &skipped {
            let _ = writeln!(out, " *   {}: {}", comment_text(name), comment_text(reason));
        }
        out.push_str(" */\n");
    }
    for (index, export) in bound.iter().enumerate() {
        wrapper(&mut out, index, export);
    }

    let _ = writeln!(
        out,
        "\nNAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {{\n    \
         void *library = open_library(env, {});\n    \
         if (library == NULL || !attach_library(env, library)) return NULL;",
        c_string(library)
    );
    for (index, export) in bound.iter().enumerate() {
        let _ = writeln!(
            out,
            "    if (!bind(env, exports, library, {}, call_{index})) return NULL;",
            c_string(&export.name)
        );
    }
    out.push_str("    return exports;\n}\n");
    out
}

/// The ES module around the addon `file`: Node.js cannot `import` an addon,
/// only `require` it.
fn render_module(exports: &Exports, file: &str) -> String {
    let (bound, _) = super::partition(exports, Runtime::Node);
    let mut out = format!(
        "// Generated by `codira bindgen --runtime node`. Do not edit.\n\
         import {{ createRequire }} from \"node:module\";\n\n\
         const native = createRequire(import.meta.url)(\"./{}\");\n\
         export default native;\n",
        super::ts_string_contents(file)
    );
    for export in bound {
        if named(export) {
            let _ = writeln!(out, "export const {0} = native.{0};", export.name);
        }
    }
    out
}

/// The TypeScript declarations of [`render_module`]'s output.
fn render_types(exports: &Exports) -> String {
    let (bound, _) = super::partition(exports, Runtime::Node);
    let mut out = String::from("// Generated by `codira bindgen --runtime node`. Do not edit.\n");
    let signature = |export: &Export| {
        let params = export
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| format!("a{i}: {}", parameter_type(*p)))
            .collect::<Vec<_>>()
            .join(", ");
        format!("({params}): {}", result_type(export.ret))
    };
    for export in &bound {
        if named(export) {
            let _ = writeln!(
                out,
                "export declare function {}{};",
                export.name,
                signature(export)
            );
        }
    }
    out.push_str("\ndeclare const native: {\n");
    for export in &bound {
        let _ = writeln!(
            out,
            "  \"{}\"{};",
            super::ts_string_contents(&export.name),
            signature(export)
        );
    }
    out.push_str("};\nexport default native;\n");
    out
}

/// Whether JavaScript can bind the export under its own name. One that it
/// cannot is a property of the default export only.
fn named(export: &Export) -> bool {
    is_ascii_identifier(&export.name)
        && export.name != "native"
        && export.name != "createRequire"
        && !super::JS_RESERVED.contains(&export.name.as_str())
}

/// Compiles the addon to `output`, whose extension is `.node`, and writes the
/// ES module (`.mjs`) and its declarations (`.d.mts`) beside it.
pub(super) fn build(exports: &Exports, library: &str, output: &Path) -> Result<(), anyhow::Error> {
    compile(&render(exports, library), output)?;

    let file = output
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    for (extension, contents) in [
        ("mjs", render_module(exports, &file)),
        ("d.mts", render_types(exports)),
    ] {
        let path = output.with_extension(extension);
        std::fs::write(&path, contents)
            .map_err(|e| anyhow!("could not write '{}': {e}", path.display()))?;
    }
    Ok(())
}

/// Compiles the addon alone to `output`, and leaves the one there if it was
/// compiled from the same source. The new file replaces the old one in one
/// step: a process that has the old one loaded keeps it.
pub(super) fn build_guard(
    exports: &Exports,
    library: &str,
    output: &Path,
) -> Result<(), anyhow::Error> {
    let source = render(exports, library);
    let stamp = output.with_extension("node.c");
    if output.is_file() && std::fs::read_to_string(&stamp).is_ok_and(|old| old == source) {
        return Ok(());
    }
    let directory = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(directory)?;
    let scratch = tempfile::tempdir_in(directory)?;
    let built = scratch.path().join("guard.node");
    compile(&source, &built)?;
    std::fs::rename(&built, output)
        .map_err(|e| anyhow!("could not write '{}': {e}", output.display()))?;
    std::fs::write(&stamp, source)
        .map_err(|e| anyhow!("could not write '{}': {e}", stamp.display()))?;
    Ok(())
}

/// Compiles the C `source` of an addon to `output`.
fn compile(source: &str, output: &Path) -> Result<(), anyhow::Error> {
    if cfg!(windows) {
        return Err(anyhow!(
            "an addon cannot be compiled here on Windows, where it has to be linked against \
             Node.js's own import library: write the C source with `-o addon.c` and build it with \
             node-gyp"
        ));
    }
    let file = tempfile::Builder::new().suffix(".c").tempfile()?;
    std::fs::write(file.path(), source)?;

    let clang = codira_compiler::find_clang();
    let mut command = Command::new(&clang);
    command.args(["-std=c11", "-O2", "-fPIC", "-fvisibility=hidden"]);
    if cfg!(target_os = "macos") {
        // Node.js and Bun provide the Node-API functions when they load it.
        command.args(["-bundle", "-undefined", "dynamic_lookup"]);
    } else {
        command.args(["-shared", "-s"]);
    }
    command.arg("-o").arg(output).arg(file.path());
    if cfg!(target_os = "linux") {
        command.arg("-ldl");
    }
    let result = command.output().map_err(|e| {
        anyhow!(
            "could not run `{}` to compile the addon: {e}. Install clang, or write the C source \
             with `-o addon.c`",
            clang.display()
        )
    })?;
    if !result.status.success() {
        return Err(anyhow!(
            "`{}` could not compile the addon:\n{}",
            clang.display(),
            String::from_utf8_lossy(&result.stderr)
        ));
    }
    Ok(())
}
