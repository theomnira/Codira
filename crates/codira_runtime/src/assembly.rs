//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use std::{
    collections::{HashMap, VecDeque},
    ffi::c_void,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use codira_abi as abi;
use codira_libloader::{CodiraLibrary, TempLibrary};
use codira_memory::{
    mapping::{Mapping, MemoryMapper},
    type_table::TypeTable,
    Type,
};
use itertools::Itertools;

use crate::{fn_cells::FnCells, garbage_collector::GarbageCollector, DispatchTable};

/// An error that occurs upon loading of a Codira library.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("An assembly with the same name already exists")]
    AlreadyExists,
    #[error(transparent)]
    FailedToLoadSharedLibrary(#[from] codira_libloader::InitError),
    #[error("ABI version mismatch. codiralib is `{actual}` but runtime is `{expected}`")]
    MismatchedAbiVersions { expected: u32, actual: u32 },
    /// The library was built with a hardware-safety mode this host cannot
    /// honour (for instance `--sanitize=memtag` without MTE).
    #[error(transparent)]
    Memtag(#[from] crate::memtag::MemtagError),
    #[error(transparent)]
    Other(#[from] io::Error),
}

/// An error that occurs upon linking of a Codira assembly.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// Failed to load assembly
    #[error(transparent)]
    LoadAssembly(#[from] LoadError),
    /// Failed to load type
    #[error("Failed to load type with id `{0}`")]
    LoadType(String),
    /// Failed to link function
    #[error(transparent)]
    Function(#[from] LinkFunctionsError),
    /// Failed to link assembly's types
    #[error("Failed to link types: {0:?}")]
    MissingTypes(Vec<String>),
    /// The assemblies being relinked wait for one another
    #[error("Assemblies depend on each other in a cycle: {assemblies:?}")]
    DependencyCycle {
        /// The assemblies that still waited for a dependency
        assemblies: Vec<String>,
    },
}

/// The name under which the compiler lists `module_path` as a dependency:
/// the file it wrote the module's assembly to.
fn dependency_name(module_path: &str) -> String {
    module_path.replace("::", "$")
}

/// An error that occurs upon linking of a Codira function prototype.
#[derive(Debug, thiserror::Error)]
pub enum LinkFunctionsError {
    /// Failed to resolve function argument
    #[error("Could not resolve function `{fn_name}`'s argument type #{idx}: {type_id}")]
    UnresolvedArgument {
        /// Function name
        fn_name: String,
        /// Argument index
        idx: usize,
        /// Argument type ID
        type_id: String,
    },
    /// Failed to resolve function return type
    #[error("Could not resolve function `{fn_name}`'s result type: {type_id}")]
    UnresolvedResult {
        /// Function name
        fn_name: String,
        /// Result type ID
        type_id: String,
    },
    /// Failed to retrieve function pointer due to mismatched function signature
    #[error("The function signature in the dispatch table does not match.\nExpected:\n\tfn {expected}\n\nFound:\n\tfn {found}")]
    MismatchedSignature {
        /// Expected function signature
        expected: String,
        /// Function signature found in dispatch table
        found: String,
    },
    /// Failed to load functions due to missing dependencies.
    #[error("Missing dependencies for functions: {functions:?}")]
    MissingDependencies {
        /// Function names for which dependencies were missing
        functions: Vec<String>,
    },
}

/// An assembly is a hot reloadable compilation unit, consisting of one or more
/// Codira modules.
pub struct Assembly {
    library_path: PathBuf,
    /// Keeps the library's poll byte written; dropped before `library`
    /// (fields drop in declaration order), so the byte is never written
    /// after the library is unloaded.
    _poll_byte: Option<codira_memory::gc::frames::PollByte>,
    library: TempLibrary,
    info: abi::AssemblyInfo<'static>,
    allocator: Arc<GarbageCollector>,
    fuel_instrumented: bool,
}

impl Assembly {
    /// Loads an assembly and its information for the shared library at
    /// `library_path`. The resulting `Assembly` is ensured to be linkable.
    ///
    /// # Safety
    ///
    /// A codiralib is simply a shared object. When a library is loaded,
    /// initialisation routines contained within it are executed. For the
    /// purposes of safety, the execution of these routines is conceptually
    /// the same calling an unknown foreign function and may impose
    /// arbitrary requirements on the caller for the call to be sound.
    ///
    /// Additionally, the callers of this function must also ensure that
    /// execution of the termination routines contained within the library
    /// is safe as well. These routines may be executed when the library is
    /// unloaded.
    ///
    /// See [`libloading::Library::new`] for more information.
    pub unsafe fn load(
        library_path: &Path,
        gc: Arc<GarbageCollector>,
        fuel_counter: *mut i64,
    ) -> Result<Self, LoadError> {
        let mut library = CodiraLibrary::new(library_path)?;

        let version = library.get_abi_version();
        if abi::ABI_VERSION != version {
            return Err(LoadError::MismatchedAbiVersions {
                expected: abi::ABI_VERSION,
                actual: version,
            });
        }

        let allocator_ptr = Arc::into_raw(gc.clone()) as *mut std::ffi::c_void;
        library.set_allocator_handle(allocator_ptr);
        let fuel_instrumented = library.set_fuel_counter(fuel_counter);
        let hooks = codira_memory::gc::frames::hooks();
        let poll_byte = library.set_gc_hooks(hooks.chain_fn, hooks.poll_word, hooks.poll_fn);
        // Safety: the byte is the library's, and lives as long as it.
        let poll_byte = codira_memory::gc::frames::register_poll_byte(poll_byte);

        // A `--sanitize=memtag` library runs only with tag checking on: its
        // MTE instructions do not exist on other CPUs, and running it with
        // checks off would claim a protection it does not have.
        let safety = library.set_hardware_safety(std::ptr::null_mut());
        if safety & abi::HARDWARE_SAFETY_MEMTAG != 0 {
            crate::memtag::activate()?;
        }

        let assembly = Assembly {
            info: library.get_info(),
            library_path: library_path.to_path_buf(),
            _poll_byte: poll_byte,
            library: library.into_inner(),
            allocator: gc,
            fuel_instrumented,
        };

        Ok(assembly)
    }

    /// On failure, returns debug names of all missing types.
    fn link_all_types<'abi>(
        type_table: &TypeTable,
        to_link: impl Iterator<Item = (&'abi abi::TypeId<'abi>, &'abi mut *const c_void, &'abi str)>,
    ) -> Result<(), Vec<String>> {
        // Try to link all LUT entries
        let failed_to_link = to_link
            .filter_map(|(type_id, type_info_ptr, debug_name)| {
                // Ensure that the function is in the runtime dispatch table
                if let Some(ty) = type_table.find_type_info_by_id(type_id) {
                    *type_info_ptr = Type::into_raw(ty);
                    None
                } else {
                    Some(debug_name)
                }
            })
            .map(ToString::to_string)
            .collect::<Vec<String>>();

        if failed_to_link.is_empty() {
            Ok(())
        } else {
            Err(failed_to_link)
        }
    }

    /// Returns true if the library was built with fuel instrumentation and
    /// is metered by the runtime's fuel counter.
    pub fn is_fuel_instrumented(&self) -> bool {
        self.fuel_instrumented
    }

    /// Private implementation of runtime linking
    fn link_all_functions<'abi>(
        dispatch_table: &DispatchTable,
        type_table: &TypeTable,
        fn_cells: &mut FnCells,
        to_link: impl Iterator<
            Item = (
                &'abi mut *const c_void,
                &'abi abi::FunctionPrototype<'abi>,
                &'abi libloading::Library,
            ),
        >,
    ) -> Result<(), LinkFunctionsError> {
        let mut to_link: Vec<_> = to_link.collect();

        let mut retry = true;
        while retry {
            retry = false;
            let mut failed_to_link = Vec::new();

            // Try to link outstanding entries
            for (dispatch_ptr, fn_prototype, library) in to_link {
                // Get the types of the function arguments
                let fn_proto_arg_type_infos = fn_prototype
                    .signature
                    .arg_types()
                    .iter()
                    .enumerate()
                    .map(|(idx, fn_arg_type_id)| {
                        type_table
                            .find_type_info_by_id(fn_arg_type_id)
                            .ok_or_else(|| LinkFunctionsError::UnresolvedArgument {
                                fn_name: fn_prototype.name().to_string(),
                                idx: idx + 1,
                                type_id: fn_arg_type_id.to_string(),
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;

                // Get the return type info
                let fn_proto_ret_type_info = type_table
                    .find_type_info_by_id(&fn_prototype.signature.return_type)
                    .ok_or_else(|| LinkFunctionsError::UnresolvedResult {
                        fn_name: fn_prototype.name().to_string(),
                        type_id: fn_prototype.signature.return_type.to_string(),
                    })?;

                // Ensure that the function is in the runtime dispatch table
                if let Some(existing_fn_def) = dispatch_table.get_fn(fn_prototype.name()) {
                    if fn_proto_arg_type_infos != existing_fn_def.prototype.signature.arg_types
                        || fn_proto_ret_type_info != existing_fn_def.prototype.signature.return_type
                    {
                        let expected = fn_proto_arg_type_infos
                            .iter()
                            .map(|ty| ty.name().to_owned())
                            .join(", ");
                        let found = existing_fn_def
                            .prototype
                            .signature
                            .arg_types
                            .iter()
                            .map(|ty| ty.name().to_owned())
                            .join(", ");

                        let fn_name = fn_prototype.name();

                        return Err(LinkFunctionsError::MismatchedSignature {
                            expected: format!(
                                "{fn_name}({expected}) -> {}",
                                fn_proto_ret_type_info.name()
                            ),
                            found: format!(
                                "{fn_name}({found}) -> {}",
                                existing_fn_def.prototype.signature.return_type.name()
                            ),
                        });
                    }

                    *dispatch_ptr = existing_fn_def.fn_ptr;
                    retry = true;
                } else {
                    failed_to_link.push((dispatch_ptr, fn_prototype, library));
                }
            }

            // Move all failed entries, for (potentially) another try
            to_link = failed_to_link;
        }

        // Anything still unresolved is not defined by another Codira assembly.
        // A function-value cell slot receives the runtime's cell for its key
        // (see `fn_cells`). Anything else may still be an `extern "C"` symbol
        // -- see `resolve_native_symbol`.
        to_link.retain_mut(|(dispatch_ptr, fn_prototype, library)| {
            if let Some(key) = fn_prototype.name().strip_prefix(abi::FN_VALUE_CELL_PREFIX) {
                **dispatch_ptr = fn_cells.cell_for(key);
                return false;
            }
            // A lazily initialised `let`'s cell (see `lazy`).
            if let Some(spec) = fn_prototype.name().strip_prefix(abi::LAZY_CELL_PREFIX) {
                **dispatch_ptr = fn_cells.lazy.cell_for(spec);
                return false;
            }
            match resolve_native_symbol(library, fn_prototype.name()) {
                Some(address) => {
                    // SAFETY: the dispatch slot holds a function pointer, and
                    // the address came from the platform's own symbol table.
                    // The *signature* is unchecked, and unavoidably so: a C
                    // symbol carries no type information, so the `extern`
                    // declaration is the contract -- exactly as it is in
                    // every other language's C FFI.
                    **dispatch_ptr = address;
                    false
                }
                None => true,
            }
        });

        if to_link.is_empty() {
            Ok(())
        } else {
            Err(LinkFunctionsError::MissingDependencies {
                functions: to_link
                    .into_iter()
                    .map(|(_, fn_prototype, _)| fn_prototype.name().to_string())
                    .collect(),
            })
        }
    }

    /// Tries to link the `assemblies`, resulting in a new [`DispatchTable`] on
    /// success. This leaves the original `dispatch_table` intact, in case
    /// of linking errors.
    pub(super) fn link_all<'a>(
        assemblies: impl Iterator<Item = &'a mut Assembly>,
        dispatch_table: &DispatchTable,
        type_table: &TypeTable,
        fn_cells: &mut FnCells,
    ) -> Result<(DispatchTable, TypeTable), LinkError> {
        let mut assemblies: Vec<&'a mut _> = assemblies.collect();

        // Load all types, this creates a new type table that contains the types
        // loaded
        let (type_table, _) = Type::try_from_abi(
            assemblies
                .iter()
                .flat_map(|asm| asm.info().symbols.types().iter()),
            type_table.clone(),
        )
        .map_err(|e| LinkError::LoadType(e.to_string()))?;

        let types_to_link = assemblies
            .iter_mut()
            .flat_map(|asm| asm.info.type_lut.iter_mut())
            // Only take signatures into account that do *not* yet have a type handle assigned
            // by the compiler.
            .filter(|(_, ptr, _)| ptr.is_null());

        Assembly::link_all_types(&type_table, types_to_link).map_err(LinkError::MissingTypes)?;

        // Clone the dispatch table, such that we can roll back if linking fails
        let mut dispatch_table = dispatch_table.clone();

        // Insert all assemblies' functions into the dispatch table
        for assembly in assemblies.iter() {
            dispatch_table.insert_module(&assembly.info().symbols, &type_table);
        }

        // Each slot travels with the library that declared it: an `extern "C"`
        // function the package's own native sources define (`[native]` C,
        // C++ or assembly linked as an object) is found there.
        let functions_to_link = assemblies
            .into_iter()
            .flat_map(|asm| {
                let library = asm.library.library();
                asm.info
                    .dispatch_table
                    .iter_mut()
                    .map(move |(ptr, prototype)| (ptr, prototype, library))
            })
            // Only take signatures into account that do *not* yet have a function pointer assigned
            // by the compiler.
            .filter(|(ptr, _, _)| ptr.is_null());

        Assembly::link_all_functions(&dispatch_table, &type_table, fn_cells, functions_to_link)?;

        // Collect remaining types
        Type::collect_unreferenced_type_data();

        Ok((dispatch_table, type_table))
    }

    /// Tries to link the `unlinked_assemblies`, resulting in a new
    /// [`DispatchTable`] on success. This leaves the original
    /// `dispatch_table` intact, in case of linking errors.
    pub(super) fn relink_all(
        unlinked_assemblies: &mut HashMap<PathBuf, Assembly>,
        linked_assemblies: &mut HashMap<PathBuf, Assembly>,
        dispatch_table: &DispatchTable,
        type_table: &TypeTable,
        fn_cells: &mut FnCells,
        retired: &mut Vec<(PathBuf, Assembly)>,
    ) -> Result<(DispatchTable, TypeTable), LinkError> {
        // An assembly's dependencies are named by the file the compiler wrote
        // for them (`hash$hashlib$std`), while an assembly is known by its
        // module path (`hash::hashlib::std`): compare them in one spelling.
        // Spelled differently, no nested module ever matched, its dependants
        // were put back in the queue forever, and the relink -- which runs
        // with the world stopped -- never returned.
        let reloaded: std::collections::HashSet<String> = unlinked_assemblies
            .values()
            .map(|assembly| dependency_name(assembly.info.symbols.path()))
            .collect();
        // Only a dependency that is being relinked now has to be linked
        // first; one that is not is already linked and stays so.
        let mut dependencies: HashMap<String, Vec<String>> = unlinked_assemblies
            .values()
            .map(|assembly| {
                let info = &assembly.info;
                let dependencies: Vec<String> = info
                    .dependencies()
                    .map(From::from)
                    .filter(|dependency: &String| reloaded.contains(dependency))
                    .collect();

                (dependency_name(info.symbols.path()), dependencies)
            })
            .filter(|(_, dependencies)| !dependencies.is_empty())
            .collect();

        // Associate the new assemblies with the old assemblies
        let mut assemblies_to_link: VecDeque<_> = unlinked_assemblies
            .iter_mut()
            .map(|(old_path, asm)| (linked_assemblies.get(old_path), asm))
            .collect();

        // Clone the type table, such that we can roll back if linking fails
        let mut type_table = type_table.clone();

        // Clone the dispatch table, such that we can roll back if linking fails
        let mut dispatch_table = dispatch_table.clone();

        // The heap migrations this relink asks for, in the order the assemblies
        // were linked. They are only *collected* while linking and applied once
        // every assembly has linked.
        //
        // The two tables above are clones, so an error leaves the caller's
        // originals untouched, and the new assemblies are simply dropped. The
        // heap has no such copy: `map_memory` rewrites live objects in place.
        // It used to run here, per assembly, before that assembly's functions
        // were linked. An unresolved function then returned an error with the
        // old code and the old tables still installed, but with every live
        // object already rewritten to a layout that code was never compiled
        // against. Nothing below needs the migrated heap -- linking only reads
        // the tables -- so the migration can wait until nothing can fail.
        let mut memory_mappings: Vec<(Arc<GarbageCollector>, Mapping)> = Vec::new();

        let mut stalled = 0;
        while let Some(mut entry) = assemblies_to_link.pop_front() {
            let (ref old_assembly, ref mut new_assembly) = entry;

            let new_path = dependency_name(new_assembly.info().symbols.path());

            // Are there any dependencies that still need to be loaded?
            if dependencies.contains_key(&new_path) {
                // Every assembly in the queue is waiting for another one in
                // it: a dependency cycle, which no order resolves. Say so
                // instead of going round forever.
                stalled += 1;
                if stalled > assemblies_to_link.len() + 1 {
                    let mut waiting: Vec<String> = dependencies.keys().cloned().collect();
                    waiting.sort();
                    return Err(LinkError::DependencyCycle {
                        assemblies: waiting,
                    });
                }
                assemblies_to_link.push_back(entry);

                continue;
            }
            stalled = 0;

            let old_types: Option<(&Assembly, Vec<Type>)> = old_assembly.map(|old_assembly| {
                // Remove the old assemblies' types from the type table.
                //
                // A type can be defined by more than one assembly: every
                // module that uses an instantiation of a generic struct
                // (`Box[i32]`) defines it, with the same GUID, and the
                // table holds one of them. When two such assemblies reload
                // together, the first removes the shared entry -- and its
                // mapping migrates the objects of that type, which all share
                // the table's one `Type` -- so the second finds it gone.
                // That is expected, not an inconsistency.
                let old_types = old_assembly
                    .info()
                    .symbols
                    .types()
                    .iter()
                    .filter_map(|type_info| type_table.remove_type_by_type_info(type_info))
                    .collect();

                (old_assembly, old_types)
            });

            // Collect all types that need to be loaded
            let (updated_type_table, new_types) =
                Type::try_from_abi(new_assembly.info.symbols.types(), type_table)
                    .map_err(|e| LinkError::LoadType(e.to_string()))?;
            type_table = updated_type_table;

            // Load all types, retrying types that depend on other unloaded
            // types within the module
            let types_to_link = new_assembly
                .info_mut()
                .type_lut
                .iter_mut()
                // Only take signatures into account that do *not* yet have a type handle assigned
                // by the compiler.
                .filter(|(_, ptr, _)| ptr.is_null());

            Assembly::link_all_types(&type_table, types_to_link)
                .map_err(LinkError::MissingTypes)?;

            // Work out how allocated objects have to be memory mapped. This
            // only compares the old types to the new ones; the objects
            // themselves are not touched until all assemblies have linked.
            if let Some((old_assembly, old_types)) = old_types {
                let mapping = Mapping::new(&old_types, &new_types);
                memory_mappings.push((old_assembly.allocator.clone(), mapping));
            }

            // Remove the old assembly's functions from the dispatch table
            if let Some(old_assembly) = old_assembly {
                dispatch_table.remove_module(&old_assembly.info.symbols);
            }

            // Insert the new assembly's functions into the dispatch table
            dispatch_table.insert_module(&new_assembly.info.symbols, &type_table);

            let library = new_assembly.library.library();
            let functions_to_link = new_assembly
                .info
                .dispatch_table
                .iter_mut()
                .map(|(ptr, prototype)| (ptr, prototype, library))
                // Only take signatures into account that do *not* yet have a function pointer
                // assigned by the compiler. When an assembly is compiled it
                // "pre-fills" its internal dispatch table with pointers to
                // self-referencing functions.
                .filter(|(ptr, _, _)| ptr.is_null());

            // Update the dispatch tables of the assemblies themselves based on
            // our global dispatch table. This will effectively link the
            // function definitions of the assemblies together. It also modifies
            // the internal state of the assemblies.
            //
            // Note that linking may fail because for instance functions
            // remaining unlinked (missing) or the signature of a function
            // doesnt match.
            Assembly::link_all_functions(
                &dispatch_table,
                &type_table,
                fn_cells,
                functions_to_link,
            )?;

            // Remove this assembly from the dependencies
            for dependencies in dependencies.values_mut() {
                dependencies.retain(|path| path != &new_path);
            }

            // Remove assemblies that no longer have dependencies
            dependencies.retain(|_, dependencies| !dependencies.is_empty());
        }

        // Every assembly linked, so from here on the relink cannot be refused:
        // memory map allocated objects.
        for (allocator, mapping) in memory_mappings {
            let _deleted_objects = allocator.map_memory(mapping);
            // DISCUSSION: Do we need to maintain an assembly for the type
            // LUT of allocated objects with deleted types?
        }

        let mut newly_linked = HashMap::new();
        std::mem::swap(unlinked_assemblies, &mut newly_linked);

        for (old_path, new_assembly) in newly_linked {
            // The replaced assembly goes to the caller, which drops it (its
            // code is unmapped) or keeps it for a rollback.
            let old = linked_assemblies
                .remove(&old_path)
                .expect("Assembly must exist.");
            retired.push((old_path.clone(), old));

            let new_path = new_assembly.library_path.clone();
            linked_assemblies.insert(new_path, new_assembly);
        }

        // Collect types
        Type::collect_unreferenced_type_data();

        Ok((dispatch_table, type_table))
    }

    /// Returns the assembly's information.
    pub fn info(&self) -> &abi::AssemblyInfo<'_> {
        &self.info
    }

    /// Returns the assembly's information.
    pub fn info_mut(&mut self) -> &mut abi::AssemblyInfo<'_> {
        // HACK: We want to make sure that the assembly info never outlives
        // self.
        unsafe { std::mem::transmute(&mut self.info) }
    }

    /// Returns the path corresponding to the assembly's library.
    pub fn library_path(&self) -> &Path {
        self.library_path.as_path()
    }

    /// Converts the `Assembly` into a `TempLibrary`, consuming the input in the
    /// process.
    pub fn into_library(self) -> TempLibrary {
        self.library
    }
}

/// Looks up `name` in the host process's native symbol table, for
/// `extern "C"` declarations.
///
/// Runtime linking otherwise resolves a dispatch-table entry only against
/// other loaded Codira assemblies, so
/// `extern "C" { func sqrt(x: f64) -> f64; }` compiled to a correct call and
/// then failed at load with "Missing dependencies for functions:
/// [\"sqrt\"]". This is the other half: a symbol no Codira assembly defines
/// is looked for where C symbols actually live.
///
/// # Where it looks, and why that differs by platform
///
/// On Unix, `Library::this()` is an `RTLD_DEFAULT`-style handle: it searches
/// the executable *and* everything linked into it, so libc symbols resolve
/// directly.
///
/// On Windows, `GetProcAddress` against the executable's own module handle
/// finds only what the executable exports -- not symbols in loaded DLLs. The
/// C runtime therefore has to be named explicitly, which is what the
/// `WINDOWS_C_RUNTIMES` list does. The list is ordered newest-first because
/// `ucrtbase` is the current runtime and `msvcrt` the legacy one, and a
/// program should bind to the modern one when both are present.
///
/// First, though, the library that declared the `extern`: a symbol the
/// package's own native sources define lives there. On Unix a library the
/// runtime loads is not in the `RTLD_DEFAULT` scope, so without this an
/// assembly-language function in `[native]` could never be called
/// ("missing dependencies: `asm_identity`").
///
/// Returns `None` when the symbol is not found anywhere, leaving the
/// caller's existing "missing dependencies" error to report it.
fn resolve_native_symbol(declaring: &libloading::Library, name: &str) -> Option<*const c_void> {
    // SAFETY: a lookup neither executes the symbol nor takes ownership of
    // it; the library stays loaded for as long as its assembly is.
    if let Ok(symbol) = unsafe { declaring.get::<*const c_void>(name.as_bytes()) } {
        return Some(*symbol);
    }

    #[cfg(windows)]
    {
        /// Modules searched for `extern "C"` symbols, in order.
        const WINDOWS_C_RUNTIMES: &[&str] = &["ucrtbase.dll", "msvcrt.dll", "kernel32.dll"];

        // The executable first: a symbol the host itself exports should win
        // over a same-named one in a system library.
        if let Ok(this) = libloading::os::windows::Library::this() {
            // SAFETY: looking a symbol up cannot execute it; the pointer is
            // only stored.
            if let Ok(symbol) = unsafe { this.get::<*const c_void>(name.as_bytes()) } {
                return Some(*symbol);
            }
        }

        for module in WINDOWS_C_RUNTIMES {
            // SAFETY: `LoadLibrary` on a C runtime the process is already
            // using; any initialiser it has has therefore already run.
            let Ok(library) = (unsafe { libloading::os::windows::Library::new(module) }) else {
                continue;
            };

            // SAFETY: a lookup neither executes the symbol nor takes
            // ownership of it.
            let Ok(symbol) = (unsafe { library.get::<*const c_void>(name.as_bytes()) }) else {
                // Not here: release this handle before trying the next
                // module, so a miss does not retain a reference.
                continue;
            };
            let address = *symbol;

            // The handle is retained deliberately, and only on success: the
            // resolved pointer goes into the dispatch table and is called
            // for as long as the assembly is loaded, so unloading the module
            // out from under it would dangle. These are system runtimes that
            // stay mapped for the process's lifetime regardless.
            let _retained = std::mem::ManuallyDrop::new(library);
            return Some(address);
        }

        None
    }

    #[cfg(not(windows))]
    {
        let this = libloading::os::unix::Library::this();
        // SAFETY: as above -- a lookup neither executes nor takes ownership.
        let symbol = unsafe { this.get::<*const c_void>(name.as_bytes()) }.ok()?;
        // Copying the address out of the symbol reads nothing behind it.
        Some(*symbol)
    }
}
