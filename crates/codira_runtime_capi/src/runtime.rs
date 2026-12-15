//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Original module content restored; copyright header moved to top.
//!
//! Exposes the Codira runtime using the C ABI.

use std::{ffi::c_void, mem::ManuallyDrop, ops::Deref, os::raw::c_char, slice};

use codira_abi as abi;
use codira_capi_utils::{
    codira_error_try, error::ErrorHandle, try_convert_c_string, try_deref, try_deref_mut,
};
use codira_memory::{ffi::Type, type_table::TypeTable, Type as RustType};
use codira_runtime::{FunctionDefinition, FunctionPrototype, FunctionSignature};

use crate::function::Function;

/// A C-style handle to a runtime.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Runtime(pub *mut c_void);

impl Runtime {
    /// Returns a reference to rust Runtime, or an error if this instance
    /// contains a null pointer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the internal pointers point to a valid
    /// [`codira_runtime::Runtime`].
    pub(crate) unsafe fn inner(&self) -> Result<&codira_runtime::Runtime, &'static str> {
        self.0
            .cast::<codira_runtime::Runtime>()
            .as_ref()
            .ok_or("null pointer")
    }

    /// Returns a mutable reference to rust Runtime, or an error if this
    /// instance contains a null pointer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the internal pointers point to a valid
    /// [`codira_runtime::Runtime`].
    // The C API owns the Runtime and hands back a raw handle; this is
    // the deliberate unsafe bridge from that handle to a Rust &mut.
    // Clippy's suggestion (take &mut self) would change the extern ABI.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn inner_mut(&self) -> Result<&mut codira_runtime::Runtime, &'static str> {
        self.0
            .cast::<codira_runtime::Runtime>()
            .as_mut()
            .ok_or("null pointer")
    }
}

/// Definition of an external function that is callable from Codira.
///
/// The ownership of the contained `TypeInfoHandles` is considered to lie with
/// this struct.
#[repr(C)]
#[derive(Clone)]
pub struct ExternalFunctionDefinition {
    /// The name of the function
    pub name: *const c_char,

    /// The number of arguments of the function
    pub num_args: u32,

    /// The types of the arguments
    pub arg_types: *const Type,

    /// The type of the return type
    pub return_type: Type,

    /// Pointer to the function
    pub fn_ptr: *const c_void,
}

/// Options required to construct a [`RuntimeHandle`] through
/// [`codira_runtime_create`]
///
/// # Safety
///
/// This struct contains raw pointers as parameters. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RuntimeOptions {
    /// Function definitions that should be inserted in the runtime before a
    /// codira library is loaded. This is useful to initialize `extern`
    /// functions used in a codira library.
    ///
    /// If the [`num_functions`] fields is non-zero this field must contain a
    /// pointer to an array of [`abi::FunctionDefinition`]s.
    pub functions: *const ExternalFunctionDefinition,

    /// The number of functions in the [`functions`] array.
    pub num_functions: u32,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        RuntimeOptions {
            functions: std::ptr::null(),
            num_functions: 0,
        }
    }
}

/// Constructs a new runtime that loads the library at `library_path` and its
/// dependencies. If successful, the runtime `handle` is set, otherwise a
/// non-zero error handle is returned.
///
/// If a non-zero error handle is returned, it must be manually destructed using
/// [`codira_error_destroy`].
///
/// The runtime must be manually destructed using [`codira_runtime_destroy`].
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_create(
    library_path: *const c_char,
    options: RuntimeOptions,
    handle: *mut Runtime,
) -> ErrorHandle {
    let library_path = codira_error_try!(try_convert_c_string(library_path)
        .map_err(|e| format!("invalid argument 'library_path': {e}")));
    let handle = try_deref_mut!(handle);

    let user_functions = if options.functions.is_null() {
        if options.num_functions > 0 {
            return ErrorHandle::new("invalid argument: 'functions' is null pointer.");
        }
        None
    } else {
        Some(std::slice::from_raw_parts(
            options.functions,
            options.num_functions as usize,
        ))
    };

    let type_table = TypeTable::default();
    let user_functions = codira_error_try!(user_functions
        .into_iter()
        .flatten()
        .map(|def| {
            let name = try_convert_c_string(def.name)
                .map_err(|e| format!("invalid function name: {e}"))?;
            let return_type = ManuallyDrop::new(
                def.return_type
                    .to_owned()
                    .map_err(|e| format!("invalid function '{name}': 'return_type': {e}"))?,
            )
            .deref()
            .clone();

            if def.num_args > 0 && def.arg_types.is_null() {
                return Err(format!(
                    "invalid function '{name}': 'arg_types' is null pointer."
                ));
            }

            let arg_types: Vec<_> = if def.num_args > 0 {
                std::slice::from_raw_parts(def.arg_types, def.num_args as usize)
                    .iter()
                    .enumerate()
                    .map(|(i, arg)| -> Result<RustType, String> {
                        let ty = (*arg).to_owned().map_err(|e| {
                            format!("invalid function '{}': argument #{}: {}", name, i + 1, e)
                        })?;
                        Ok(ManuallyDrop::new(ty).deref().clone())
                    })
                    .collect::<Result<_, _>>()?
            } else {
                Vec::new()
            };

            Ok(FunctionDefinition {
                prototype: FunctionPrototype {
                    name: name.to_owned(),
                    signature: FunctionSignature {
                        arg_types,
                        return_type,
                    },
                },
                fn_ptr: def.fn_ptr,
            })
        })
        .collect::<Result<_, _>>());

    let runtime_options = codira_runtime::RuntimeOptions {
        library_path: library_path.into(),
        user_functions,
        type_table,
        heap_limit: None,
        heap_limit_note: None,
        gc_policy: codira_runtime::GcPolicy::default(),
        compaction: false,
        fuel: None,
        fail_nth_allocation: None,
        update_policy: codira_runtime::UpdatePolicy::Unchecked,
        update_rollback: false,
        update_probation: None,
        update_min_prover_revision: 0,
    };

    let runtime = match codira_runtime::Runtime::new(runtime_options) {
        Ok(runtime) => runtime,
        Err(e) => return ErrorHandle::new(format!("{e:?}")),
    };

    handle.0 = Box::into_raw(Box::new(runtime)).cast();
    ErrorHandle::default()
}

/// Destructs the runtime corresponding to `handle`.
#[no_mangle]
pub extern "C" fn codira_runtime_destroy(runtime: Runtime) -> ErrorHandle {
    if runtime.0.is_null() {
        return ErrorHandle::new("invalid argument 'runtime': null pointer");
    }
    let _runtime = unsafe { Box::from_raw(runtime.0.cast::<Runtime>()) };
    ErrorHandle::default()
}

/// Retrieves the [`FunctionDefinition`] for `fn_name` from the `runtime`. If
/// successful, `has_fn_info` and `fn_info` are set, otherwise a non-zero error
/// handle is returned.
///
/// If a non-zero error handle is returned, it must be manually destructed using
/// [`codira_error_destroy`].
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_find_function_definition(
    runtime: Runtime,
    fn_name: *const c_char,
    fn_name_len: usize,
    has_fn_info: *mut bool,
    fn_info: *mut Function,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    if fn_name.is_null() {
        return ErrorHandle::new("invalid argument 'fn_name': null pointer");
    }
    let name = codira_error_try!(std::str::from_utf8(slice::from_raw_parts(
        fn_name.cast::<u8>(),
        fn_name_len
    ))
    .map_err(|_error| String::from("invalid argument 'fn_name': invalid UTF-8 encoded")));
    let has_fn_info = try_deref_mut!(has_fn_info);
    let fn_info = try_deref_mut!(fn_info);
    match runtime.get_function_definition(name) {
        Some(info) => {
            *has_fn_info = true;
            *fn_info = info.into();
        }
        None => *has_fn_info = false,
    }

    ErrorHandle::default()
}

/// Retrieves the type information corresponding to the specified `type_name`
/// from the runtime. If successful, `has_type_info` and `type_info` are set,
/// otherwise a non-zero error handle is returned.
///
/// If a non-zero error handle is returned, it must be manually destructed using
/// [`codira_error_destroy`].
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_get_type_info_by_name(
    runtime: Runtime,
    type_name: *const c_char,
    has_type_info: *mut bool,
    type_info: *mut Type,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    let type_name =
        codira_error_try!(try_convert_c_string(type_name)
            .map_err(|e| format!("invalid argument 'type_name': {e}")));
    let has_type_info = try_deref_mut!(has_type_info);
    let type_info = try_deref_mut!(type_info);
    match runtime.get_type_info_by_name(type_name) {
        Some(info) => {
            *has_type_info = true;
            *type_info = info.into();
        }
        None => *has_type_info = false,
    }

    ErrorHandle::default()
}

/// Retrieves the type information corresponding to the specified `type_id` from
/// the runtime. If successful, `has_type_info` and `type_info` are set,
/// otherwise a non-zero error handle is returned.
///
/// If a non-zero error handle is returned, it must be manually destructed using
/// [`codira_error_destroy`].
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_get_type_info_by_id(
    runtime: Runtime,
    type_id: *const abi::TypeId<'_>,
    has_type_info: *mut bool,
    type_info: *mut Type,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    let type_id = try_deref!(type_id);
    let has_type_info = try_deref_mut!(has_type_info);
    let type_info = try_deref_mut!(type_info);

    match runtime.get_type_info_by_id(type_id) {
        Some(info) => {
            *has_type_info = true;
            *type_info = info.into();
        }
        None => *has_type_info = false,
    }

    ErrorHandle::default()
}

/// Updates the runtime corresponding to `handle`. If successful, `updated` is
/// set, otherwise a non-zero error handle is returned.
///
/// A reload is deferred (`updated` is `false`) while any thread is inside
/// Codira code, as far as the runtime knows: a call made through a raw
/// function pointer counts only between `codira_thread_enter` and
/// `codira_thread_leave`. A later update retries it.
///
/// If a non-zero error handle is returned, it must be manually destructed using
/// [`codira_error_destroy`].
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_update(
    runtime: Runtime,
    updated: *mut bool,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner_mut()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    let updated = try_deref_mut!(updated);
    *updated = runtime.update();
    ErrorHandle::default()
}

/// Sets what a rebuilt library needs before the runtime swaps it in: with
/// `require_certificate`, a valid update certificate beside it
/// (`<library>.update.json`, written by `codira update prove`), re-checked
/// against the library running now; otherwise the update is refused and the
/// process keeps running the old version (see
/// [`codira_runtime_last_update_refusal`]). Without it, any rebuilt library
/// is swapped in, as before. It can be called at any time; an update is
/// checked against the bytes of the library as it was loaded or last
/// updated.
///
/// Checking needs a runtime library built with the `update-certificates`
/// feature (which links Z3); without it every update is refused while a
/// certificate is required.
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_set_update_policy(
    runtime: Runtime,
    require_certificate: bool,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner_mut()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    runtime.set_update_policy(if require_certificate {
        codira_runtime::UpdatePolicy::RequireCertificate
    } else {
        codira_runtime::UpdatePolicy::Unchecked
    });
    ErrorHandle::default()
}

/// Sets the lowest prover revision an update certificate may have been
/// written at: a certificate below it is refused like one that does not
/// re-check (`codira update check` prints a certificate's revision). 0, the
/// default, admits every revision.
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_set_update_min_prover_revision(
    runtime: Runtime,
    revision: u32,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner_mut()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    runtime.set_update_min_prover_revision(revision);
    ErrorHandle::default()
}

/// How many updates the runtime has decided, admitted or refused, while it
/// requires update certificates. A host that deployed a library calls
/// [`codira_runtime_update`] until this grows, then reads
/// [`codira_runtime_last_update_refusal`].
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_update_decisions(
    runtime: Runtime,
    decisions: *mut u64,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    let decisions = try_deref_mut!(decisions);
    *decisions = runtime.update_decisions();
    ErrorHandle::default()
}

/// Why the last update was refused while the runtime requires update
/// certificates, one reason per line; null when the last decided update was
/// admitted or none was refused.
///
/// A non-null `reasons` must be freed with [`codira_string_destroy`].
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_last_update_refusal(
    runtime: Runtime,
    reasons: *mut *const c_char,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    let reasons = try_deref_mut!(reasons);
    *reasons = match runtime.last_update_refusal() {
        None => std::ptr::null(),
        Some(lines) => std::ffi::CString::new(lines.join("\n").replace('\0', " "))
            .expect("NUL bytes were replaced")
            .into_raw()
            .cast_const(),
    };
    ErrorHandle::default()
}

/// Puts every later swap on probation: for the first `calls` calls (when
/// `calls` is not 0) or for `millis` milliseconds (when `millis` is not 0)
/// after a swap, a panic in a function the update replaced fails that call
/// instead of ending the process, and the update is rolled back at the next
/// [`codira_runtime_update`]; a window that ends without one commits the
/// swap there. Both 0 turns probation off. A window implies keeping swaps
/// reversible. A gated update's replaced functions are those its
/// certificate does not prove by identity; an ungated update replaces every
/// function of the reloaded libraries. Only Unix targets guard calls;
/// elsewhere a panic ends the process as always.
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_set_update_probation(
    runtime: Runtime,
    calls: u64,
    millis: u64,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner_mut()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    let window = match (calls, millis) {
        (0, 0) => None,
        (0, ms) => Some(codira_runtime::Probation::Duration(
            std::time::Duration::from_millis(ms),
        )),
        (n, 0) => Some(codira_runtime::Probation::Calls(n)),
        _ => {
            return ErrorHandle::new(
                "invalid arguments: a probation window is a number of calls or a duration, \
                 not both"
                    .to_string(),
            )
        }
    };
    runtime.set_update_probation(window);
    ErrorHandle::default()
}

/// How many updates a fault during their probation window rolled back (see
/// [`codira_runtime_set_update_probation`]).
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_fault_rollbacks(
    runtime: Runtime,
    rollbacks: *mut u64,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    let rollbacks = try_deref_mut!(rollbacks);
    *rollbacks = runtime.fault_rollbacks();
    ErrorHandle::default()
}

/// The fault that last rolled an update back: the function it was in, a
/// newline, then the panic report; null when none did.
///
/// A non-null `fault` must be freed with [`codira_string_destroy`].
///
/// # Safety
///
/// This function receives raw pointers as parameters. If any of the arguments
/// is a null pointer, an error will be returned. Passing pointers to invalid
/// data, will lead to undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn codira_runtime_last_fault(
    runtime: Runtime,
    fault: *mut *const c_char,
) -> ErrorHandle {
    let runtime = codira_error_try!(runtime
        .inner()
        .map_err(|e| format!("invalid argument 'runtime': {e}")));
    let fault = try_deref_mut!(fault);
    *fault = match runtime.last_fault() {
        None => std::ptr::null(),
        Some(f) => {
            std::ffi::CString::new(format!("{}\n{}", f.function, f.report).replace('\0', " "))
                .expect("NUL bytes were replaced")
                .into_raw()
                .cast_const()
        }
    };
    ErrorHandle::default()
}

#[cfg(test)]
mod tests {
    use std::{ffi::CString, mem::MaybeUninit, ptr};

    use codira_capi_utils::{
        assert_error_snapshot, assert_getter1, assert_getter2, assert_getter3,
        error::codira_error_destroy,
    };
    use codira_memory::HasStaticType;

    use super::*;
    use crate::{test_invalid_runtime, test_util::TestDriver};

    test_invalid_runtime!(
        runtime_find_function_definition(ptr::null(), 0, ptr::null_mut(), ptr::null_mut()),
        runtime_get_type_info_by_name(ptr::null(), ptr::null_mut(), ptr::null_mut()),
        runtime_get_type_info_by_id(ptr::null(), ptr::null_mut(), ptr::null_mut()),
        runtime_update(ptr::null_mut()),
        runtime_set_update_policy(true),
        runtime_update_decisions(ptr::null_mut()),
        runtime_last_update_refusal(ptr::null_mut())
    );

    #[test]
    fn probation_is_set_and_its_faults_are_read() {
        use std::io::stderr;

        use codira_compiler::{Config, DisplayColor, Driver, PathOrInline, RelativePathBuf};

        let dir = tempfile::TempDir::new().unwrap();
        let config = Config {
            out_dir: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let (mut driver, file_id) = Driver::with_file(
            config,
            PathOrInline::Inline {
                rel_path: RelativePathBuf::from("mod.code"),
                contents: "public func answer() -> i64 { 41 }".to_owned(),
            },
        )
        .unwrap();
        assert!(!driver
            .emit_diagnostics(&mut stderr(), DisplayColor::Disable)
            .unwrap());
        let lib = driver.assembly_output_path_from_file(file_id);
        driver.write_all_assemblies(false).unwrap();
        let lib_path = CString::new(lib.to_str().unwrap()).unwrap();
        let mut runtime = Runtime(ptr::null_mut());
        let error = unsafe {
            codira_runtime_create(lib_path.as_ptr(), RuntimeOptions::default(), &mut runtime)
        };
        assert_eq!(error.0, ptr::null());

        // A number of calls, a duration, or off; not both.
        for (calls, millis) in [(5, 0), (0, 250), (0, 0)] {
            let error = unsafe { codira_runtime_set_update_probation(runtime, calls, millis) };
            assert_eq!(error.0, ptr::null());
        }
        let error = unsafe { codira_runtime_set_update_probation(runtime, 5, 250) };
        assert!(!error.0.is_null());
        unsafe { codira_error_destroy(error) };

        // No update has faulted.
        let mut rollbacks = 7u64;
        let error = unsafe { codira_runtime_fault_rollbacks(runtime, &mut rollbacks) };
        assert_eq!(error.0, ptr::null());
        assert_eq!(rollbacks, 0);
        let mut fault: *const c_char = ptr::NonNull::dangling().as_ptr();
        let error = unsafe { codira_runtime_last_fault(runtime, &mut fault) };
        assert_eq!(error.0, ptr::null());
        assert!(fault.is_null());

        let error = codira_runtime_destroy(runtime);
        assert_eq!(error.0, ptr::null());
    }

    #[test]
    fn a_runtime_that_requires_certificates_refuses_an_uncertified_rebuild() {
        use std::{ffi::CStr, io::stderr, time::Instant};

        use codira_compiler::{Config, DisplayColor, Driver, PathOrInline, RelativePathBuf};

        let dir = tempfile::TempDir::new().unwrap();
        let config = Config {
            out_dir: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let (mut driver, file_id) = Driver::with_file(
            config,
            PathOrInline::Inline {
                rel_path: RelativePathBuf::from("mod.code"),
                contents: "public func answer() -> i64 { 41 }".to_owned(),
            },
        )
        .unwrap();
        assert!(!driver
            .emit_diagnostics(&mut stderr(), DisplayColor::Disable)
            .unwrap());
        let lib = driver.assembly_output_path_from_file(file_id);
        driver.write_all_assemblies(false).unwrap();

        let lib_path = CString::new(lib.to_str().unwrap()).unwrap();
        let mut runtime = Runtime(ptr::null_mut());
        let error = unsafe {
            codira_runtime_create(lib_path.as_ptr(), RuntimeOptions::default(), &mut runtime)
        };
        assert_eq!(error.0, ptr::null());
        let error = unsafe { codira_runtime_set_update_policy(runtime, true) };
        assert_eq!(error.0, ptr::null());

        let decisions = || {
            let mut n = 0u64;
            let error = unsafe { codira_runtime_update_decisions(runtime, &mut n) };
            assert_eq!(error.0, ptr::null());
            n
        };
        let refusal = || {
            let mut text: *const c_char = ptr::null();
            let error = unsafe { codira_runtime_last_update_refusal(runtime, &mut text) };
            assert_eq!(error.0, ptr::null());
            if text.is_null() {
                None
            } else {
                let owned = unsafe { CStr::from_ptr(text) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { codira_capi_utils::codira_string_destroy(text) };
                Some(owned)
            }
        };
        assert_eq!(decisions(), 0);
        assert_eq!(refusal(), None);

        // A rebuild with no certificate beside it.
        driver
            .set_file_text("mod.code", "public func answer() -> i64 { 42 }")
            .unwrap();
        driver.write_all_assemblies(false).unwrap();
        let started = Instant::now();
        while decisions() == 0 {
            let mut updated = false;
            let error = unsafe { codira_runtime_update(runtime, &mut updated) };
            assert_eq!(error.0, ptr::null());
            assert!(!updated, "an uncertified rebuild must not be swapped in");
            assert!(started.elapsed().as_secs() < 20, "no decision");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let reasons = refusal().expect("the refusal is reported");
        assert!(reasons.contains("certificate"), "{reasons}");
        codira_runtime_destroy(runtime);
    }

    #[test]
    fn test_runtime_create_invalid_lib_path() {
        assert_error_snapshot!(
            unsafe { codira_runtime_create(ptr::null(), RuntimeOptions::default(), ptr::null_mut()) },
            @r#""invalid argument \'library_path\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_create_invalid_lib_path_encoding() {
        let invalid_encoding = ['�', '\0'];

        assert_error_snapshot!(
            unsafe {
                codira_runtime_create(
                    invalid_encoding.as_ptr().cast(),
                    RuntimeOptions::default(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'library_path\': invalid UTF-8 encoded""#
        );
    }

    #[test]
    fn test_runtime_create_invalid_functions() {
        let lib_path = CString::new("some/path").expect("Invalid library path");

        let options = RuntimeOptions {
            num_functions: 1,
            ..Default::default()
        };

        let mut handle = MaybeUninit::uninit();
        assert_error_snapshot!(
            unsafe { codira_runtime_create(lib_path.into_raw(), options, handle.as_mut_ptr()) },
            @r#""invalid argument: \'functions\' is null pointer.""#
        );
    }

    #[test]
    fn test_runtime_create_invalid_handle() {
        let lib_path = CString::new("some/path").expect("Invalid library path");

        assert_error_snapshot!(
            unsafe {
                codira_runtime_create(lib_path.into_raw(), RuntimeOptions::default(), ptr::null_mut())
            },
            @r#""invalid argument \'handle\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_create_invalid_user_function_name() {
        let lib_path = CString::new("some/path").expect("Invalid library path");

        let type_id = <()>::type_info().clone().into();
        let functions = [ExternalFunctionDefinition {
            name: ptr::null(),
            arg_types: ptr::null(),
            return_type: type_id,
            num_args: 0,
            fn_ptr: ptr::null(),
        }];

        let options = RuntimeOptions {
            functions: functions.as_ptr(),
            num_functions: 1,
        };

        let mut handle = MaybeUninit::uninit();
        assert_error_snapshot!(
            unsafe { codira_runtime_create(lib_path.into_raw(), options, handle.as_mut_ptr()) },
            @r#""invalid function name: null pointer""#
        );
    }

    #[test]
    fn test_runtime_create_invalid_user_function_name_encoding() {
        let lib_path = CString::new("some/path").expect("Invalid library path");

        let invalid_encoding = ['�', '\0'];
        let type_id = <()>::type_info().clone().into();
        let functions = [ExternalFunctionDefinition {
            name: invalid_encoding.as_ptr().cast(),
            arg_types: ptr::null(),
            return_type: type_id,
            num_args: 0,
            fn_ptr: ptr::null(),
        }];

        let options = RuntimeOptions {
            functions: functions.as_ptr(),
            num_functions: 1,
        };

        let mut handle = MaybeUninit::uninit();
        assert_error_snapshot!(
            unsafe { codira_runtime_create(lib_path.into_raw(), options, handle.as_mut_ptr()) },
            @r#""invalid function name: invalid UTF-8 encoded""#
        );
    }

    #[test]
    fn test_runtime_create_invalid_user_function_return_type() {
        let lib_path = CString::new("some/path").expect("Invalid library path");
        let function_name = CString::new("foobar").unwrap();

        let functions = [ExternalFunctionDefinition {
            name: function_name.as_ptr(),
            arg_types: ptr::null(),
            return_type: Type::null(),
            num_args: 0,
            fn_ptr: ptr::null(),
        }];

        let options = RuntimeOptions {
            functions: functions.as_ptr(),
            num_functions: 1,
        };

        let mut handle = MaybeUninit::uninit();
        assert_error_snapshot!(
            unsafe { codira_runtime_create(lib_path.into_raw(), options, handle.as_mut_ptr()) },
            @r#""invalid function \'foobar\': \'return_type\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_create_invalid_user_function_arg_types_ptr() {
        let lib_path = CString::new("some/path").expect("Invalid library path");
        let function_name = CString::new("foobar").unwrap();

        let type_id = <()>::type_info().clone().into();
        let functions = [ExternalFunctionDefinition {
            name: function_name.as_ptr(),
            arg_types: ptr::null(),
            return_type: type_id,
            num_args: 1,
            fn_ptr: ptr::null(),
        }];

        let options = RuntimeOptions {
            functions: functions.as_ptr(),
            num_functions: 1,
        };

        let mut handle = MaybeUninit::uninit();
        assert_error_snapshot!(
            unsafe { codira_runtime_create(lib_path.into_raw(), options, handle.as_mut_ptr()) },
            @r#""invalid function \'foobar\': \'arg_types\' is null pointer.""#
        );
    }

    #[test]
    fn test_runtime_create_invalid_user_function_arg_types() {
        let lib_path = CString::new("some/path").expect("Invalid library path");
        let function_name = CString::new("foobar").unwrap();
        let arg_types = [Type::null()];

        let type_id = <()>::type_info().clone().into();
        let functions = [ExternalFunctionDefinition {
            name: function_name.as_ptr(),
            arg_types: &arg_types as _,
            return_type: type_id,
            num_args: 1,
            fn_ptr: ptr::null(),
        }];

        let options = RuntimeOptions {
            functions: functions.as_ptr(),
            num_functions: 1,
        };

        let mut handle = MaybeUninit::uninit();
        assert_error_snapshot!(
            unsafe { codira_runtime_create(lib_path.into_raw(), options, handle.as_mut_ptr()) },
            @r#""invalid function \'foobar\': argument #1: null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_function_info_invalid_fn_name() {
        let driver = TestDriver::new(
            r#"
        public func main() -> i32 { 3 }
    "#,
        );

        assert_error_snapshot!(
            unsafe {
                codira_runtime_find_function_definition(
                    driver.runtime,
                    ptr::null(),
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'fn_name\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_function_info_invalid_fn_name_encoding() {
        let driver = TestDriver::new(
            r#"
        public func main() -> i32 { 3 }
    "#,
        );

        let invalid_encoding = ['�', '\0'];
        assert_error_snapshot!(
            unsafe {
                codira_runtime_find_function_definition(
                    driver.runtime,
                    invalid_encoding.as_ptr().cast(),
                    3,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'fn_name\': invalid UTF-8 encoded""#
        );
    }

    #[test]
    fn test_runtime_get_function_info_invalid_has_fn_info() {
        let driver = TestDriver::new(
            r#"
        public func main() -> i32 { 3 }
    "#,
        );

        let fn_name = CString::new("main").expect("Invalid function name");
        assert_error_snapshot!(
            unsafe {
                codira_runtime_find_function_definition(
                    driver.runtime,
                    fn_name.as_ptr(),
                    fn_name.as_bytes().len(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'has_fn_info\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_function_info_invalid_fn_info() {
        let driver = TestDriver::new(
            r#"
        public func main() -> i32 { 3 }
    "#,
        );

        let fn_name = CString::new("main").expect("Invalid function name");
        let mut has_fn_info = MaybeUninit::uninit();
        assert_error_snapshot!(
            unsafe {
                codira_runtime_find_function_definition(
                    driver.runtime,
                    fn_name.as_ptr(),
                    fn_name.as_bytes().len(),
                    has_fn_info.as_mut_ptr(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'fn_info\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_function_info_none() {
        let driver = TestDriver::new(
            r#"
        public func main() -> i32 { 3 }
    "#,
        );

        let fn_name = CString::new("add").expect("Invalid function name");
        assert_getter3!(codira_runtime_find_function_definition(
            driver.runtime,
            fn_name.as_ptr(),
            fn_name.as_bytes().len(),
            has_fn_info,
            _fn_definition,
        ));
        assert!(!has_fn_info);
    }

    #[test]
    fn test_runtime_get_function_info_some() {
        let driver = TestDriver::new(
            r#"
        public func main() -> i32 { 3 }
    "#,
        );

        let fn_name = CString::new("main").expect("Invalid function name");
        assert_getter3!(codira_runtime_find_function_definition(
            driver.runtime,
            fn_name.as_ptr(),
            fn_name.as_bytes().len(),
            has_fn_info,
            _fn_definition,
        ));
        assert!(has_fn_info);
    }

    #[test]
    fn test_runtime_get_type_info_by_name_invalid_type_name() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        assert_error_snapshot!(
            unsafe {
                codira_runtime_get_type_info_by_name(
                    driver.runtime,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'type_name\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_type_info_by_name_invalid_type_name_encoding() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        let invalid_encoding = ['�', '\0'];
        assert_error_snapshot!(
            unsafe {
                codira_runtime_get_type_info_by_name(
                    driver.runtime,
                    invalid_encoding.as_ptr().cast(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'type_name\': invalid UTF-8 encoded""#
        );
    }

    #[test]
    fn test_runtime_get_type_info_by_name_invalid_has_type_info() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        let type_name = CString::new("Foo").expect("Invalid type name");
        assert_error_snapshot!(
            unsafe {
                codira_runtime_get_type_info_by_name(
                    driver.runtime,
                    type_name.as_ptr(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'has_type_info\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_type_info_by_name_invalid_type_info() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        let type_name = CString::new("Foo").expect("Invalid type name");
        let mut has_type_info = false;
        assert_error_snapshot!(
            unsafe {
                codira_runtime_get_type_info_by_name(
                    driver.runtime,
                    type_name.as_ptr(),
                    &mut has_type_info as *mut _,
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'type_info\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_type_info_by_name_none() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        let type_name = CString::new("Bar").expect("Invalid type name");
        assert_getter2!(codira_runtime_get_type_info_by_name(
            driver.runtime,
            type_name.as_ptr(),
            has_type_info,
            _type_info,
        ));
        assert!(!has_type_info);
    }

    #[test]
    fn test_runtime_get_type_info_by_name_some() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        let type_name = CString::new("Foo").expect("Invalid type name");
        assert_getter2!(codira_runtime_get_type_info_by_name(
            driver.runtime,
            type_name.as_ptr(),
            has_type_info,
            _type_info,
        ));
        assert!(has_type_info);
    }

    #[test]
    fn test_runtime_get_type_info_by_id_invalid_type_id() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        assert_error_snapshot!(
            unsafe {
                codira_runtime_get_type_info_by_id(
                    driver.runtime,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'type_id\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_type_info_by_id_invalid_has_type_info() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        let type_id = abi::TypeId::Concrete(abi::Guid([0; 16]));
        assert_error_snapshot!(
            unsafe {
                codira_runtime_get_type_info_by_id(
                    driver.runtime,
                    &type_id as *const abi::TypeId<'_>,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'has_type_info\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_type_info_by_id_invalid_type_info() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        let type_id = abi::TypeId::Concrete(abi::Guid([0; 16]));
        let mut has_type_info = false;
        assert_error_snapshot!(
            unsafe {
                codira_runtime_get_type_info_by_id(
                    driver.runtime,
                    &type_id as *const abi::TypeId<'_>,
                    &mut has_type_info as *mut _,
                    ptr::null_mut(),
                )
            },
            @r#""invalid argument \'type_info\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_get_type_info_by_id_none() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        let type_id = abi::TypeId::Concrete(abi::Guid([0; 16]));
        assert_getter2!(codira_runtime_get_type_info_by_id(
            driver.runtime,
            &type_id as *const abi::TypeId<'_>,
            has_type_info,
            _type_info,
        ));
        assert!(!has_type_info);
    }

    #[test]
    fn test_runtime_get_type_info_by_id_some() {
        let driver = TestDriver::new(
            r#"
            public class Foo;
    "#,
        );

        let type_name = CString::new("Foo").expect("Invalid type name");
        assert_getter2!(codira_runtime_get_type_info_by_name(
            driver.runtime,
            type_name.as_ptr(),
            has_type_info,
            _type_info,
        ));
        assert!(has_type_info);
    }

    #[test]
    fn test_runtime_update_invalid_updated() {
        let driver = TestDriver::new(
            r#"
        public func main() -> i32 { 3 }
    "#,
        );

        assert_error_snapshot!(
            unsafe { codira_runtime_update(driver.runtime, ptr::null_mut()) },
            @r#""invalid argument \'updated\': null pointer""#
        );
    }

    #[test]
    fn test_runtime_update() {
        let driver = TestDriver::new(
            r#"
        public func main() -> i32 { 3 }
    "#,
        );

        assert_getter1!(codira_runtime_update(driver.runtime, _updated));
    }
}
