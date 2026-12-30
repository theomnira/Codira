//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The process-environment services of `std/env/env.code`: environment
//!   variables (read live, set, remove, enumerate), the current directory
//!   (read, change), the path of the running executable, the system's temporary
//!   directory and the process id.
//!
//! All the entry points of the outside-world environment are here, in one
//! module, so a capability layer can gate them together.
//!
//! Conventions are those of `native_fs`: names and paths are `(addr, len)`
//! UTF-8; a text result is copied to `buf..buf + cap` and its *full* length is
//! returned, so a result longer than `cap` was cut and the program asks again
//! with a bigger buffer. A failure is a negative `ENV_ERR_*` code.
//!
//! Variables are read and written through Rust's `std::env`, which takes a
//! process-wide lock around each call, so these calls are safe against each
//! other. Native code that calls `getenv` or `setenv` itself (a C library the
//! program links) is not covered by that lock: on Unix, changing the
//! environment while another thread reads it through C is a data race in the C
//! library, which is why `set_var` is documented as a hazard in
//! `std/env/env.code` and best kept to program start.
//!
//! A variable name is non-empty and has no `=` and no NUL; a value has no NUL
//! (what the operating system allows). A value that is not UTF-8 is reported
//! as `ENV_ERR_NOT_UTF8`, not altered.

use std::{ffi::OsString, path::Path};

use crate::{FunctionDefinition, IntoFunctionDefinition};

/// A name, value or pointer was refused.
pub const ENV_ERR_INVALID_ARGUMENT: i32 = -1;
/// The variable is not set.
pub const ENV_ERR_NOT_SET: i32 = -2;
/// The value or path is not UTF-8.
pub const ENV_ERR_NOT_UTF8: i32 = -3;
/// The operating system refused (a missing directory, a permission).
pub const ENV_ERR_OS: i32 = -4;
/// The path or name is longer than the runtime allows.
pub const ENV_ERR_TOO_LONG: i32 = -5;

const MAX_BYTES: usize = 4096;

/// # Safety
///
/// When the checks pass the range must be readable.
unsafe fn text<'a>(addr: usize, len: usize) -> Option<&'a str> {
    if len > isize::MAX as usize || (addr == 0 && len != 0) {
        return None;
    }
    let bytes: &[u8] = if len == 0 {
        &[]
    } else {
        // Safety: the caller's contract.
        unsafe { std::slice::from_raw_parts(addr as *const u8, len) }
    };
    std::str::from_utf8(bytes).ok()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

/// Copies `value` to the buffer and returns its length.
///
/// # Safety
///
/// `buf..buf + cap` must be writable when `buf` is not null.
unsafe fn give(value: &str, buf: usize, cap: usize) -> i64 {
    if buf != 0 && cap != 0 {
        let n = value.len().min(cap);
        // Safety: the caller's contract; `n <= cap`.
        unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), buf as *mut u8, n) };
    }
    value.len() as i64
}

fn give_os(value: OsString, buf: usize, cap: usize) -> i64 {
    match value.to_str() {
        // Safety: the program passes `cap` writable bytes.
        Some(value) => unsafe { give(value, buf, cap) },
        None => i64::from(ENV_ERR_NOT_UTF8),
    }
}

/// The value of the variable `name`: its length, copied (cut at `cap`) to
/// `buf`; `ENV_ERR_NOT_SET` when unset. An empty value is length 0.
pub extern "C" fn codira_env_get(name_addr: usize, name_len: usize, buf: usize, cap: usize) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let Some(name) = (unsafe { text(name_addr, name_len) }) else {
        return i64::from(ENV_ERR_INVALID_ARGUMENT);
    };
    if !valid_name(name) {
        return i64::from(ENV_ERR_INVALID_ARGUMENT);
    }
    match std::env::var_os(name) {
        Some(value) => give_os(value, buf, cap),
        None => i64::from(ENV_ERR_NOT_SET),
    }
}

/// Sets the variable `name` to the value. Returns `0` or a negative error.
pub extern "C" fn codira_env_set(
    name_addr: usize,
    name_len: usize,
    value_addr: usize,
    value_len: usize,
) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(name), Some(value)) = (unsafe { text(name_addr, name_len) }, unsafe {
        text(value_addr, value_len)
    }) else {
        return ENV_ERR_INVALID_ARGUMENT;
    };
    if !valid_name(name) || value.contains('\0') {
        return ENV_ERR_INVALID_ARGUMENT;
    }
    // Safety: `set_var` is unsafe in the 2024 edition because the C library's
    // environment is not synchronised against native readers; the hazard is
    // documented in the module docs and std/env/env.code.
    unsafe { std::env::set_var(name, value) };
    0
}

/// Removes the variable `name` (not an error if it is unset).
pub extern "C" fn codira_env_remove(name_addr: usize, name_len: usize) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(name) = (unsafe { text(name_addr, name_len) }) else {
        return ENV_ERR_INVALID_ARGUMENT;
    };
    if !valid_name(name) {
        return ENV_ERR_INVALID_ARGUMENT;
    }
    // Safety: as for `codira_env_set`.
    unsafe { std::env::remove_var(name) };
    0
}

/// The number of variables set now.
pub extern "C" fn codira_env_var_count() -> i64 {
    std::env::vars_os().count() as i64
}

/// The `index`-th variable now, as `NAME=value`: its length, copied (cut at
/// `cap`) to `buf`. `ENV_ERR_NOT_SET` when `index` is out of range (the
/// environment shrank), `ENV_ERR_NOT_UTF8` when the entry is not UTF-8. The
/// order is the operating system's; indices are only stable if nothing
/// changes the environment between calls.
pub extern "C" fn codira_env_var_at(index: i64, buf: usize, cap: usize) -> i64 {
    let Ok(index) = usize::try_from(index) else {
        return i64::from(ENV_ERR_INVALID_ARGUMENT);
    };
    match std::env::vars_os().nth(index) {
        Some((name, value)) => {
            let mut entry = name;
            entry.push("=");
            entry.push(value);
            give_os(entry, buf, cap)
        }
        None => i64::from(ENV_ERR_NOT_SET),
    }
}

/// The current directory's path: its length, copied (cut at `cap`) to `buf`.
pub extern "C" fn codira_env_cwd(buf: usize, cap: usize) -> i64 {
    match std::env::current_dir() {
        Ok(path) => give_os(path.into_os_string(), buf, cap),
        Err(_) => i64::from(ENV_ERR_OS),
    }
}

/// Changes the current directory of the whole process.
pub extern "C" fn codira_env_set_cwd(path_addr: usize, path_len: usize) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(path) = (unsafe { text(path_addr, path_len) }) else {
        return ENV_ERR_INVALID_ARGUMENT;
    };
    if path.is_empty() || path.contains('\0') {
        return ENV_ERR_INVALID_ARGUMENT;
    }
    if path.len() > MAX_BYTES {
        return ENV_ERR_TOO_LONG;
    }
    match std::env::set_current_dir(Path::new(path)) {
        Ok(()) => 0,
        Err(_) => ENV_ERR_OS,
    }
}

/// The path of the running executable (as the OS reports it).
pub extern "C" fn codira_env_exe(buf: usize, cap: usize) -> i64 {
    match std::env::current_exe() {
        Ok(path) => give_os(path.into_os_string(), buf, cap),
        Err(_) => i64::from(ENV_ERR_OS),
    }
}

/// The system's temporary directory (`TMPDIR` or `/tmp` on Unix), without a
/// trailing separator: Windows ends the path it gives with `\`, which the
/// other directories here (`current_dir`) do not.
pub extern "C" fn codira_env_temp_dir(buf: usize, cap: usize) -> i64 {
    give_os(temp_dir().into_os_string(), buf, cap)
}

fn temp_dir() -> std::path::PathBuf {
    std::env::temp_dir().components().collect()
}

/// The id of this process.
pub extern "C" fn codira_env_pid() -> i64 {
    i64::from(std::process::id())
}

/// The definitions of every function in this module.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_env_get as extern "C" fn(usize, usize, usize, usize) -> i64,
            "codira_env_get",
        ),
        IntoFunctionDefinition::into(
            codira_env_set as extern "C" fn(usize, usize, usize, usize) -> i32,
            "codira_env_set",
        ),
        IntoFunctionDefinition::into(
            codira_env_remove as extern "C" fn(usize, usize) -> i32,
            "codira_env_remove",
        ),
        IntoFunctionDefinition::into(
            codira_env_var_count as extern "C" fn() -> i64,
            "codira_env_var_count",
        ),
        IntoFunctionDefinition::into(
            codira_env_var_at as extern "C" fn(i64, usize, usize) -> i64,
            "codira_env_var_at",
        ),
        IntoFunctionDefinition::into(
            codira_env_cwd as extern "C" fn(usize, usize) -> i64,
            "codira_env_cwd",
        ),
        IntoFunctionDefinition::into(
            codira_env_set_cwd as extern "C" fn(usize, usize) -> i32,
            "codira_env_set_cwd",
        ),
        IntoFunctionDefinition::into(
            codira_env_exe as extern "C" fn(usize, usize) -> i64,
            "codira_env_exe",
        ),
        IntoFunctionDefinition::into(
            codira_env_temp_dir as extern "C" fn(usize, usize) -> i64,
            "codira_env_temp_dir",
        ),
        IntoFunctionDefinition::into(codira_env_pid as extern "C" fn() -> i64, "codira_env_pid"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> (usize, usize) {
        (text.as_ptr() as usize, text.len())
    }

    fn get(name: &str) -> Result<String, i64> {
        let mut buf = vec![0u8; 8192];
        let (a, l) = s(name);
        let n = codira_env_get(a, l, buf.as_mut_ptr() as usize, buf.len());
        if n < 0 {
            return Err(n);
        }
        Ok(String::from_utf8(buf[..n as usize].to_vec()).unwrap())
    }

    /// Variables are set, read, replaced and removed; a short buffer reports
    /// the full length; bad names are refused. One test, because the
    /// environment is shared by the whole test process.
    #[test]
    fn variables_round_trip() {
        let name = "CODIRA_ENV_TEST_VARIABLE";
        assert_eq!(get(name), Err(i64::from(ENV_ERR_NOT_SET)));
        let ((na, nl), (va, vl)) = (s(name), s("héllo wörld"));
        assert_eq!(codira_env_set(na, nl, va, vl), 0);
        assert_eq!(get(name).unwrap(), "héllo wörld");
        assert_eq!(std::env::var(name).unwrap(), "héllo wörld");
        let mut small = [0u8; 4];
        assert_eq!(codira_env_get(na, nl, small.as_mut_ptr() as usize, 4), 13);
        assert_eq!(&small, "héll".as_bytes().get(..4).unwrap());
        let (ea, el) = s("");
        assert_eq!(codira_env_set(na, nl, ea, el), 0);
        assert_eq!(get(name).unwrap(), "");
        // Enumeration sees it.
        let count = codira_env_var_count();
        let mut found = false;
        for i in 0..count {
            let mut buf = vec![0u8; 8192];
            let n = codira_env_var_at(i, buf.as_mut_ptr() as usize, buf.len());
            if n > 0 && buf[..n as usize].starts_with(b"CODIRA_ENV_TEST_VARIABLE=") {
                found = true;
            }
        }
        assert!(found);
        assert_eq!(
            codira_env_var_at(count + 5, 0, 0),
            i64::from(ENV_ERR_NOT_SET)
        );
        assert_eq!(codira_env_remove(na, nl), 0);
        assert_eq!(get(name), Err(i64::from(ENV_ERR_NOT_SET)));
        assert_eq!(codira_env_remove(na, nl), 0);
        for bad in ["", "A=B", "A\0B"] {
            let (a, l) = s(bad);
            assert_eq!(
                codira_env_set(a, l, va, vl),
                ENV_ERR_INVALID_ARGUMENT,
                "{bad:?}"
            );
            assert_eq!(
                codira_env_get(a, l, 0, 0),
                i64::from(ENV_ERR_INVALID_ARGUMENT)
            );
        }
        let (a, l) = s("OK");
        assert_eq!(
            codira_env_set(a, l, s("a\0b").0, 3),
            ENV_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            codira_env_get(0, 3, 0, 0),
            i64::from(ENV_ERR_INVALID_ARGUMENT)
        );
    }

    /// The current directory is read; the executable, the
    /// temporary directory and the pid agree with the standard library.
    #[test]
    fn directories_and_identity() {
        // Changing the directory is tested in a separate process (the std.env
        // end-to-end test): here it would change the cwd of every test.
        let mut buf = vec![0u8; 8192];
        let n = codira_env_cwd(buf.as_mut_ptr() as usize, buf.len());
        assert_eq!(
            std::str::from_utf8(&buf[..n as usize]).unwrap(),
            std::env::current_dir().unwrap().to_str().unwrap()
        );
        let root = tempfile::tempdir().unwrap();
        let missing = format!("{}/missing", root.path().to_str().unwrap());
        let (a, l) = s(&missing);
        assert_eq!(codira_env_set_cwd(a, l), ENV_ERR_OS);
        assert_eq!(codira_env_set_cwd(0, 0), ENV_ERR_INVALID_ARGUMENT);

        let n = codira_env_exe(buf.as_mut_ptr() as usize, buf.len());
        assert_eq!(
            std::str::from_utf8(&buf[..n as usize]).unwrap(),
            std::env::current_exe().unwrap().to_str().unwrap()
        );
        let n = codira_env_temp_dir(buf.as_mut_ptr() as usize, buf.len());
        assert_eq!(
            std::str::from_utf8(&buf[..n as usize]).unwrap(),
            temp_dir().to_str().unwrap()
        );
        assert!(!temp_dir().to_str().unwrap().ends_with(['/', '\\']));
        assert_eq!(codira_env_pid(), i64::from(std::process::id()));
    }
}
