# Standard library status

What each module of `std/` does today, what shows it, and what stands in
its way. One row per module that exists (120 files, the prelude included)
and one per module that is planned. This page says what the standard
library *is*; [ARCHITECTURE.md](ARCHITECTURE.md) says what it should
become and [ROADMAP.md](ROADMAP.md) in what order.

## Headline

| status | modules | meaning |
|---|---:|---|
| importable | 99 | A program's `import std.<module>.*` checks, builds and loads. |
| checks-but-not-importable | 1 | Clean when `std/` is checked as one package with its prelude, but a program importing it fails: it imports a module with errors, or uses a prelude name. |
| fails | 20 | The module's own file has diagnostics. |
| planned | 48 | No file yet; part of the target layout. |
| unsupported | 7 | Not planned, with the reason given in its row. |

Of the 99 importable modules, 93 are run end to end by a program against
independently computed values; `std.memory.page`,
`std.builtin.type_aliases` and the four `std.ai` modules module-level
constants unblocked (`std.ai.algorithm.functional`, `std.ai.tensor.buffer`,
`.raw`, `.shape`) are imported but not run.

## How the status column is made

The **status** column is not written by hand. It is derived from the two
standard-library ratchets, and `scripts/std_status.py --check` fails when
this page disagrees with them:

- `crates/codira_compiler/tests/snapshots/stdlib_import_ratchet__stdlib_import_status.snap`
  (does a one-line program `import std.<module>.*` check, build and load?)
  decides **importable**;
- `crates/codira_compiler/tests/snapshots/stdlib_check_ratchet__stdlib_check_status.snap`
  (diagnostics per file when `std/` is checked as one package with its
  prelude) separates **checks-but-not-importable** (no diagnostics of its
  own) from **fails**.

`python3 scripts/std_status.py` prints each module's derived status, the
first error the import ratchet records and its `needs:` reason. When a
ratchet snapshot changes, update the rows here in the same commit.
**planned** and **unsupported** rows name modules that have no file; they
are editorial, and the script only checks that they do not name a module
that exists.

"Importable" means *usable*, not *correct*. The **what works** column
names the test that runs a module; a module with no test there has not
been shown to compute anything.

## Columns

- **blocked by**: the first error of the import ratchet, shortened, and,
  in italics, its `needs:` reason where the ratchet records one (what the
  compiler cannot express yet, as opposed to a fault of the module).
- **safety**: what the module does not promise. Integer arithmetic wraps
  everywhere in Codira (no overflow trap), so a function documented
  without an overflow rule wraps.
- **platforms**:
  - **L+CI**: written and run on x86-64 Linux, and in the CI test job
    (`cargo nextest --workspace` on Linux, Windows and macOS). In CI run 98
    (commit `a980406deb`) none of these tests was among the failures on any
    runner; the per-runner test lists are not kept in the repository.
  - **L**: written and run on x86-64 Linux; its tests are not yet part of a
    recorded CI run.
  - **L+CI (imported)**: the import ratchet checks, builds and loads it on
    every CI runner; no program runs it.
  - **L+CI (source)**: the module's source is compiled into a test program
    that runs it (not through `import std`).
  - **—**: nothing runs.

Tests named below live in `crates/codira/tests/std_imports.rs` unless a
path is given.

## Importable

| module | status | what works (test) | blocked by | safety | platforms |
|---|---|---|---|---|---|
| `std.ai.runtime` | importable | f32 tensors, matmul, add, relu, softmax, a Linear layer trained by SGD (`crates/codira/tests/db_and_ai.rs`: `the_std_wrappers_compile_and_work`, `a_codira_program_trains_a_linear_layer_and_the_loss_falls`) | — | Experimental. Tensors are not traced by the GC and must be freed. | L+CI |
| `std.base64.base64` | importable | base64, base32, base16 encode/decode over `[u8]` against the standard test vectors (`std_base64_matches_the_standard_test_vectors`) | — | Lenient, non-canonical decoder: accepts malformed input (`QQ=A` decodes to two bytes, see Defects); not for validation. Not constant time. | L+CI |
| `std.base64.base64_string` | importable | base64, base32, base16 between `[u8]` and `String` against the standard test vectors (`std_string_modules_work`) | — | Lenient decoder, as `std.base64.base64`. Not constant time. | L+CI |
| `std.bit.bit` | importable | counts, reversal, byte swap, rotations, widths, floor/ceil powers of two on `u64`/`u32` (`std_bit_operations_are_exact`) | — | `bit_ceil` above 2^63 returns 1. | L+CI |
| `std.bit.mask` | importable | masks, field extract/insert, bit select, single-bit ops (`std_bit_operations_are_exact`) | — | A bit position >= 64 is taken modulo 64 (shifts are masked). | L+CI |
| `std.builtin.type_aliases` | importable | `Never` = `never` | — | — | L+CI (imported) |
| `std.cap.cap` | importable | The six `@capability` types of `[capabilities] mode = "enforce"`: `Fs`, `Clock`, `Process`, `Env`, `Net`, `Ffi`. In enforce mode the standard library is trusted and a call of a standard-library function needs the capability of every service it reaches, worked out by the compiler, so no library function is annotated (`crates/codira/tests/capability_std.rs`; `codira_hir::capability` unit tests) | — | For a std call the capability must be these types (a lookalike of the same name does not count); for a service the program calls itself it is matched by name. Naming a std function as a value and `dyn` coercions are checked. Not followed: a trait method called through a generic parameter. Not enforced at run time. | L+CI |
| `std.cmp.cmp` | importable | traits `Eq` and `Ord` for every integer and float type, `bool` and `str`, `Eq` for `String` (bytes compared inline, eight at a time); `min_of`, `max_of`, `str_equal`, `str_compare` (`std_collections_map_set_deque_heap_and_counter`; `std_collections_map_matches_rust_hash_map`) | — | IEEE floats: a NaN is not equal to itself, so a NaN key is never found again. | L+CI |
| `std.core.prelude` | importable | the program prelude: `Result`, `Error`, `AnyError`, `Eq`, `Ord`, `From`, `Into`, `Iterator` in scope in every program without an import, after the program's own names (`crates/codira/tests/std_imports.rs`: `the_program_prelude_needs_no_import_and_yields_to_the_program`) | — | Loaded only when a program mentions one of its names. | L+CI |
| `std.convert.convert` | importable | traits `From[T]` and `Into[T]` (generic traits), widening integer and float conversions; `?` passes an error on through the caller's `From[E]` (`crates/codira/tests/traits.rs`: `question_mark_converts_through_from`) | — | No blanket `Into` from `From`: a type implements each it wants. | L+CI |
| `std.env.env` | importable | `get_var`, `var_or`, `has_var`, `set_var`, `remove_var`, `vars` (live environment), `current_dir`, `set_current_dir`, `current_exe`, `temp_dir`, `process_id`, `args`, `program_name`, errors as `EnvError` (implements `Error`) (runtime: `variables_round_trip`, `directories_and_identity`; `std_env_reads_and_changes_the_process_environment`, `crates/codira/tests/env_services.rs`, in a process of its own) | — | `set_var`, `remove_var` and `set_current_dir` change the whole process: a C library reading the environment or directory at the same moment races (documented; do it at start-up). Values and paths that are not UTF-8 are errors. Linux tested. | L+CI |
| `std.format.repr` | importable | `Representable` and `repr(dyn Representable)`: `bool`, every integer width, `f32`, `f64` and `String` implement it; `repr_string` (quotes, escapes `\" \\ \n \r \t \0`, `\xNN`), `repr_array([dyn Representable])` over mixed types, `repr_optional`; rewritten from a module that did not check (`repr_describes_values_of_different_types`, `crates/codira/tests/std_repr.rs`) | — | Making a `dyn` value allocates. A bare number literal is not converted to a `dyn` (`repr(42)` is an error; write `repr(42 as i64)`). Conflicts in name, not in use, with the `Representable` of `std.builtin.traits` (which does not check). | L+CI |
| `std.http.client` | importable | `get`, `post`, `fetch` for an `http://` or `https://` URL (one request, `Connection: close`; HTTPS through `std.net.tls`, the certificate always checked against the platform's authorities), `fetch_tls` and `connect_tls` with a `TlsConfig` of your own authorities, `connect` + `send_request` for a kept connection, `parse_url`, `keeps_alive`; skips 1xx, reads Content-Length, chunked and until-close bodies with a limit (16 MiB default), 30 s timeouts (`a_codira_client_reads_every_kind_of_response_and_refuses_bad_ones`: against a Rust server answering in every framing and misbehaving; `a_codira_client_verifies_the_certificates_of_https_servers`: against rustls servers, trusted and refused) | — | No redirects (a 3xx is returned), no proxies, no gzip, no cookies. | L+CI |
| `std.http.message` | importable | `Headers` (case-insensitive), strict request and response head parsing, body framing (`Content-Length`, chunked, until close) and the smuggling shapes it refuses, chunk sizes, `serialize_request`/`serialize_response` that refuse CR/LF/NUL, `Request`, `Response`, `HttpError` implements `Error` (`http_messages_parse_strictly_and_serialize_safely`: 100 cases of RFC 9110/9112 rules, expected output written by hand) | — | Heads are read as UTF-8. No trailers (read and dropped), no content codings, no HTTP/2. | L+CI |
| `std.http.server` | importable | `serve_connection(stream, handler, config)`: keep-alive and pipelined requests, 400/413/431/501/505 for what it cannot serve, `Expect: 100-continue`, HEAD, HTTP/1.0, timeouts and limits (a per-read idle timeout, and a total budget for a request's head and body that ends a trickling or stalled client with a 408: `a_codira_server_ends_slow_requests_and_idle_connections`), a lingering close capped at 1 MiB and 2 s; `serve_tls_connection` for HTTPS (`curl_and_openssl_talk_to_a_codira_https_server`); `serve_sequential`; `serve_concurrently` and `serve_tls_concurrently`, a task per connection with the handler as a `send func` (`serve_concurrently_serves_many_clients_at_once`; the HTTPS test serves through the TLS one), or by spawning your own function that calls `serve_connection` (`a_codira_server_answers_requests_correctly_and_refuses_malformed_ones`, `curl_talks_to_a_codira_server`, `a_codira_server_with_a_task_per_connection_serves_many_clients_at_once`: 16 clients in 307 ms where serial service needs 4.8 s) | — | The handler of the concurrent helpers must be a `send func`. No Date header. Not benchmarked against hyper yet. A negative literal in a `match` pattern is miscompiled by the compiler (reported), so the code tests `-4` by hand. | L+CI |
| `std.http.wire` | importable | `HttpConn`: a buffered connection; `read_head` (with `Closed`), `read_body` for a length, chunked or until-close body, with limits; used by the client and server | — | Reads 16 KiB at a time into a `[u8]`; not tuned. | L+CI |
| `std.iter.iter` | importable | the generic trait `Iterator[T]` and adapter classes (`Counter`, `Mapped`, `Filtered`, `Taken`, `Elements`): lazy sequences that can be passed and returned, and pipeline and `for` sources through a bound (`crates/codira/tests/pipelines.rs`: `iterator_trait_sources_and_returned_adapters`) | — | An adapter pulls through a function value per element; a loop through a bound counts as every effect. | L+CI |
| `std.collections.binary_heap` | importable | `BinaryHeap[T: Ord]`, a max-heap: `push`, `pop`, `peek`, `to_sorted_array` (`std_collections_map_set_deque_heap_and_counter`) | — | A class: copies share the heap. | L+CI |
| `std.collections.bitset` | importable | `BitSet`, the integers `0..capacity` one bit each in `[u64]`: `insert`, `remove`, `contains`, `toggle`, `count`, `union`, `intersection`, `difference`, `symmetric_difference`, `complement`, `is_subset`, `to_indices` (`std_collections_list_span_linked_list_dict_and_bitset_hold_any_type`) | — | Operations between sets of different capacities panic. | L+CI |
| `std.collections.counter` | importable | `Counter[T]` on `Map`: `add`, `subtract`, `count`, `total`, `most_common`; `unkeyed` (`std_collections_map_set_deque_heap_and_counter`; `custom_key_types_bring_their_own_hash`) | — | Keyed like `Map` (SipHash-1-3, a key per counter): DoS-resistant; `unkeyed()` is not. | L+CI |
| `std.collections.deque` | importable | `Deque[T]`, a ring buffer: push and pop at both ends, `get`, `set` (`std_collections_map_set_deque_heap_and_counter`) | — | A class: copies share the queue. `get`/`set` out of range panic. | L+CI |
| `std.collections.dict` | importable | `Dict[K, V]`, a hash map in insertion order: `set`, `get`, `get_or`, `remove`, `update`, `keys`, `values`, `entries` in the order keys were first set, a `Map` index over arrays the collector traces (`std_collections_list_span_linked_list_dict_and_bitset_hold_any_type`) | — | Keys hashed with SipHash under a per-map key, as `Map`. A removal leaves a hole until the next compaction. | L+CI |
| `std.collections.frozen` | importable | `FrozenArray[E]` (`freeze_array`, `len`, `get`, `first`, `last`, `to_array`, `iter`) and `FrozenMap[K, V]` (`freeze_map`, `len`, `get`, `get_or`, `contains_key`, `keys`, `values`, `entries`, `iter`): read-only copies tasks share without a copy, and that a lazily initialised module-level `let` can hold (`lazy_globals.rs`: `frozen_arrays_and_maps_are_lazily_initialised_and_shared_by_tasks`, `a_frozen_array_is_passed_to_tasks_without_a_copy`, `only_the_standard_librarys_containers_are_shareable`) | — | Shareable through `@frozen_container`, trusted by the compiler and honoured only in the standard library; a type argument that is an array or a mutable class makes the container not shareable. A copy is made once, at `freeze_*`. | L+CI |
| `std.collections.linked_list` | importable | `LinkedList[T]`, doubly linked, nodes the collector traces: push and pop at both ends, `get`, `set`, `insert`, `remove`, `reverse`, `contains` (`std_collections_list_span_linked_list_dict_and_bitset_hold_any_type`) | — | Indexed access is O(n). | L+CI |
| `std.collections.list` | importable | `List[T]` over `[T]`, any element type: `push`, `pop`, `insert`, `remove`, `slice`, `filter`, `contains`/`index_of`/`count` (`Eq`), a stable `sort` and `min`/`max` (`Ord`) (`std_collections_list_span_linked_list_dict_and_bitset_hold_any_type`) | — | — | L+CI |
| `std.collections.map` | importable | `Map[K, V]`, a Swiss table: 8-slot groups with a control word each, probed with SWAR, tombstones only where a probe needs them, 7/8 load; `insert`, `get`, `get_or`, `remove`, `contains_key`, `keys`, `values`, `entries`, `iter` (documented rules for changes while iterating), `with_capacity`, `reserve`, `capacity`, `shrink_to_fit`; `new` (SipHash-1-3 under a key per map from the runtime's entropy service), `with_key`, `unkeyed`; small maps of integer keys scanned unhashed (`std_collections_map_matches_rust_hash_map`: random operations with removals, re-insertions, resizes and tombstone churn against Rust's `HashMap` on every hasher and `String` keys; `tests/hash_map.rs`: flooding, iteration rules, keys per map and per run) | — | Keyed default **DoS-resistant**; `unkeyed()` is not. Lookups and removals 0.71x to 1.15x Rust's `HashMap` time with SipHash on both sides, 0.95x to 1.54x with the same unkeyed hash; insertion into new maps 1.0x to 3.5x (each growth is a new GC allocation); iteration 1.5x to 3.8x (agents/USING_CODIRA.md has the tables). No SIMD (the language has no vector types): 8-byte SWAR groups. | L+CI |
| `std.collections.optional` | importable | `some`, `none`, `unwrap` (panics on none), `unwrap_or`, `or_opt` (`std_collections_optional_unwraps_and_panics_on_none`) | — | Superseded by the language's `T?`. | L+CI |
| `std.collections.span` | importable | `Span[T]`, `MutableSpan[T]`: views of part of an array without copying, any element type; `slice`, `fill`, `copy_from`, `equals`, `starts_with` (`std_collections_list_span_linked_list_dict_and_bitset_hold_any_type`) | — | Checked against the view and the array on every access; a view does not follow an array that grows or has elements inserted before it. | L+CI |
| `std.collections.set` | importable | `Set[T]` on `Map`: `insert`, `contains`, `remove`, `union`, `intersection`, `difference`, `is_subset`; `with_capacity`, `with_key`, `unkeyed`, `reserve` (`std_collections_map_set_deque_heap_and_counter`; `std_collections_map_matches_rust_hash_map` against `HashSet`) | — | Keyed like `Map`: DoS-resistant; `unkeyed()` is not. | L+CI |
| `std.collections.string` | importable | on the built-in `String`: `join`, `insert`, `remove`, `substring`, `reverse`, `count`, `compare`, `split_whitespace`, code points (`std_string_modules_work`) | — | Byte indices; out-of-range or off-boundary indices panic. | L+CI |
| `std.complex.complex` | importable | arithmetic, Smith division, `powi`, `sqrt`, polar (`std_complex_arithmetic`) | — | `complex_norm` overflows above ~1e154 (no `hypot`); see Defects. | L+CI |
| `std.complex.complex_string` | importable | `complex_to_string` (`std_string_modules_work`) | — | — | L+CI |
| `std.crypto.aead` | importable | One-shot ChaCha20-Poly1305 and AES-256-GCM seal/open, RustCrypto `chacha20poly1305` and `aes-gcm` in the runtime, against RFC 8439 2.8.2 and the GCM specification's AES-256 cases (`chacha20_poly1305_matches_rfc_8439`, `aes256_gcm_matches_the_gcm_test_vectors`, `tampering_and_misuse_are_refused`; `aead_seals_opens_and_refuses_tampering`) | — | **A nonce must never repeat under a key**; the runtime cannot check it. Key is raw memory, not `secret`-typed, not wiped. Allocates. | L+CI |
| `std.crypto.ed25519` | importable | Ed25519 public key, sign and strict verify, `ed25519-dalek` in the runtime, against RFC 8032 section 7.1 tests 1 and 2 (`ed25519_matches_rfc_8032`; `ed25519_and_x25519_match_the_rfcs`, `crates/codira/tests/crypto_services.rs`) | — | Seed is raw memory, not `secret`-typed, not wiped; keys come from `std.random.rng`. Verification is strict (small-order keys and non-canonical signatures refused). | L+CI |
| `std.crypto.hash` | importable | SHA-256, SHA-512, BLAKE3 over raw memory (RustCrypto `sha2`, `blake3` in the runtime) against NIST and BLAKE3 vectors (`a_program_computes_sha256_through_std_crypto_hash`; `crates/codira/tests/fs_and_hash.rs`: `a_codira_program_computes_the_known_answer_digests`) | — | Cryptographic. Not constant time in the length. `@noalloc @nopanic @noblock` are trusted assertions about the runtime. | L+CI |
| `std.crypto.kdf` | importable | HKDF (RFC 5869) over SHA-256 and SHA-512, RustCrypto `hkdf` in the runtime, against RFC 5869 appendix A cases 1 to 3 (`hkdf_matches_rfc_5869` in the runtime; `streams_macs_and_kdfs_match_the_published_vectors`, `crates/codira/tests/crypto_services.rs`) | — | Not a password hash. Output at most 255 hash lengths. Keys are raw memory, not `secret`-typed; the runtime does not promise to wipe its copies. | L+CI |
| `std.crypto.mac` | importable | One-shot HMAC-SHA-256 and HMAC-SHA-512 and a constant-time tag check, RustCrypto `hmac` in the runtime, against RFC 4231 cases 1 to 4, 6, 7 and truncation (`hmac_matches_rfc_4231`, `hmac_streaming_and_verify`; `streams_macs_and_kdfs_match_the_published_vectors`) | — | Tag comparison is constant time in the tag's contents, not its length. Keys are raw memory, not `secret`-typed. | L+CI |
| `std.crypto.stream` | importable | Incremental SHA-256, SHA-512, BLAKE3 and HMAC behind generation-checked handles (`streaming_matches_the_published_digests`, `handles_are_checked`; `streams_macs_and_kdfs_match_the_published_vectors`) | — | Not `@noalloc`/`@noblock`. A finished or freed handle is refused. The runtime does not wipe key material when a stream ends. | L+CI |
| `std.crypto.x25519` | importable | X25519 public key and shared secret, `x25519-dalek` in the runtime, against RFC 7748 section 6.1 (`x25519_matches_rfc_7748`; `ed25519_and_x25519_match_the_rfcs`) | — | The shared secret is not a key (use `std.crypto.kdf`); unauthenticated; an all-zero result is refused. Raw memory, not `secret`-typed. | L+CI |
| `std.crypto.mlkem` | importable | ML-KEM-768 and ML-KEM-1024 key generation, encapsulation and decapsulation, the RustCrypto `ml-kem` crate (pinned) in the runtime, against NIST ACVP key-generation, encapsulation and decapsulation vectors (the decapsulation ones, with modified ciphertexts, through the crate's expanded-key constructor, a test-only path), and byte for byte against the independent `fips203` crate (`mlkem_keygen_matches_the_nist_vectors`, `mlkem_encaps_matches_the_nist_vectors`, `mlkem_decaps_matches_the_nist_vectors`, `interoperates_with_the_fips203_and_fips204_crates`, `crates/codira_runtime/src/native_pq.rs`; `mlkem_and_mldsa_work_through_a_program`, `crates/codira/tests/crypto_services.rs`) | — | **Unaudited implementation** (this project has not audited the crate, nor, by its own statement, have its authors). The decapsulation key is a 64-byte seed; keys and message randomness come from `std.random.rng`. A forged ciphertext decapsulates to a pseudorandom secret (implicit rejection). The secret is not a key (use `std.crypto.kdf`); unauthenticated. Raw memory, not `secret`-typed, not wiped by the runtime. | L+CI |
| `std.crypto.mldsa` | importable | ML-DSA-65 and ML-DSA-87 verifying key, signing (pure, with a context string) and verification, the RustCrypto `ml-dsa` crate (pinned) in the runtime, against NIST ACVP key-generation vectors, and signatures byte for byte equal to the independent `fips204` crate's from the same seed and `rnd` (`mldsa_keygen_matches_the_nist_vectors`, `mldsa_signs_and_verifies_and_rejects_changes`, `interoperates_with_the_fips203_and_fips204_crates`; `mlkem_and_mldsa_work_through_a_program`) | — | **Unaudited implementation**, as `std.crypto.mlkem`. The signing key is a 32-byte seed; `rnd` (fresh bytes, or 32 zeros for the deterministic variant) and seeds come from `std.random.rng`. Context of at most 255 bytes. Raw memory, not `secret`-typed, not wiped by the runtime. | L+CI |
| `std.db.db` | importable | snapshot-isolation transactions, commit, conflict, reopen (`db_and_ai.rs`: `the_std_wrappers_compile_and_work`, `a_codira_program_commits_reopens_and_reads_back`, `a_codira_program_observes_a_write_write_conflict`) | — | Experimental. Snapshot isolation, not serializable (write skew). One process per directory, no lock file. Whole data set in memory. | L+CI |
| `std.db.transaction` | importable | `transact(db, body)`: runs `body` in one transaction, commits on `Ok`, aborts on `Err`, `?` or early return (rows and every index entry, composite ones included); `TxError` (`Begin`, `Conflict`, `Commit`, `Aborted`, `Nested`); `db_check` turns a table write's code into a `Result` (`crates/codira/tests/transactions.rs`) | — | One transaction per database and thread: a nested `transact` is `TxError.Nested` at run time. No retry on conflict yet. | L+CI |
| `std.error.error` | importable | the `Error` trait (`message`, `source`, `into_any`), `AnyError` (a root cause, contexts, the original error's type name; `to_string` writes `outer: inner: root`), `context`/`with_context` on `Result[T, E: Error]`, and `?` converting any `E: Error` to `AnyError` through its `@error_conversion`; `FileError` and `ParseError` implement `Error` (`crates/codira/tests/error_context.rs`: `a_three_level_context_chain_through_question_mark_and_read_file`, `question_mark_converts_every_error_type_and_passes_any_error_on`, `main_returning_an_err_prints_the_chain_and_exits_with_status_1`) | — | An `AnyError` keeps the original error as a `dyn Error`, recovered by `downcast()` (`any_error_keeps_the_original_and_downcasts`). Adding a context copies the context array. | L+CI |
| `std.format.format` | importable | `format(template, [args])` with `{}` and `{0}`, `format_int`/`format_uint` in a base, `hex`/`bin`/`oct`, `pad_left`/`pad_right`/`center` (`std_string_modules_work`) | — | A template is read at run time: an unmatched placeholder is kept as written, not an error (`f".."` is checked at compile time). | L+CI |
| `std.fs.dir` | importable | mkdir, mkdir -p, rmdir, `stat`/`lstat` into a 32-byte record, directory listing by handle, uniquely named temporary file (`O_CREAT\|O_EXCL`, 0600) (runtime: `directories_are_made_listed_and_removed`, `stat_reports_kind_size_time_and_permissions`, `temp_files_are_new_private_and_open`; `files_directories_and_metadata_work_through_std_fs`) | — | Raw addresses and negative codes, like `std.fs.fs`. Listing order is the OS's. A temporary file is not removed for you. Linux tested; macOS and Windows build the same calls but are not run in CI here. | L+CI |
| `std.fs.file` | importable | `read_file(path) -> Result[[u8], FileError]` (`NotFound`, `PermissionDenied`, `IsADirectory`, `AlreadyExists`, `NotADirectory`, `DirectoryNotEmpty`, `NotUtf8`, `Other(code)`), errors passed on with `?`; `read_to_string`, `write_file`, `write_string` (whole-file, replacing), `create_dir_all`, `remove_dir`, `list_dir`, `metadata`/`symlink_metadata` (`Metadata`, `FileKind`), `exists` (`files_directories_and_metadata_work_through_std_fs`, `crates/codira/tests/fs_services.rs`); `FileError` implements `std.error.error`'s `Error` (`std_result_fs_file_and_text_ascii_read_and_parse_a_file`; `error_context.rs`) | — | Reads the whole file into memory; no size limit. The file is closed on every path. No writing: use `std.fs.fs`. | L+CI |
| `std.fs.fs` | importable | open, read, write, seek, size, fsync, close, remove, rename, directory sync (`a_program_writes_and_reads_a_file_through_std_fs`; `fs_and_hash.rs`: `a_codira_program_writes_reads_renames_and_removes_a_file`) | — | Raw addresses: the runtime checks length and non-null only. Errors are negative codes, not `Result`. Durability claimed on Linux only; `fs_sync_dir` unsupported on Windows. Handles are never closed automatically. | L+CI |
| `std.hashlib.hash` | importable | SipHash-1-3 and SipHash-2-4 (`siphash13`, `siphash13_str`, `siphash13_u64`, `siphash24_*`), `HashKey` (`random()` from the runtime's entropy service), `SipHasher13`; `Hashable` with `hash_keyed` (SipHash) and `hash_value` (unkeyed: the MurmurHash3 finalizer for integers, FNV-1a for `str` and `String`); FNV-1a 64 over bytes, integers, floats, bools; combiners (`std_siphash_matches_the_reference` against a reference checked with the authors' vector and Rust's SipHash; `std_hashlib_hash_is_fnv1a`) | — | SipHash is DoS-resistant under a secret key, **not** a cryptographic hash for integrity; FNV-1a and `hash_value` are **not DoS-resistant**. `combine_hash` mixes weakly. Bytes read as little-endian words on little-endian targets only. | L+CI |
| `std.hashlib.string_hash` | importable | `hash_string`, `hash_string_bytes`: FNV-1a 64, compared with Rust's (`std_string_modules_work`) | — | **Not cryptographic, not DoS-resistant.** | L+CI |
| `std.json.json` | importable | `Json` (null, bool, `i64` and `f64` numbers, `String`, arrays, insertion-ordered objects), a strict RFC 8259 parser with positions in its errors, compact and pretty printers whose floats round-trip (into a `String` or a reused `[u8]`), a streaming writer (`JsonWriter`, to a buffer or a file) and a pull parser (`JsonReader`) with the parser's rules and limits, and typed decoding over the reader with the JSONPath and byte offset in its errors (`crates/codira/tests/json.rs`: `conformance_with_the_standard`, `random_values_print_like_serde_json_and_round_trip`, `mutated_texts_agree_with_serde_json`, `random_bytes_and_truncations_never_crash`, `nesting_is_limited`, every case also through the reader and the writer; `json_typed.rs`: `random_records_decode_and_encode_like_serde_json`, `decoding_errors_name_the_path_and_the_byte_offset`, `the_writer_refuses_misplaced_calls`, `the_writer_streams_to_a_file`; `std_json_parses_reads_builds_and_prints`) | — | Never panics on input; nesting limited (128 by default, 1000 at most); size not limited. Duplicate keys rejected by default. Object keys hashed with unseeded FNV-1a: **not DoS-resistant** for large objects. Strings without escapes are views that keep the input alive. No derive: typed decoders and encoders are written by hand. | L |
| `std.math.constants` | importable | IEEE values of π, e, limits, infinities, NaN (`std_math_constants_are_the_ieee_values`) | — | Constants are niladic functions (`PI()`); module-level `let` constants now exist, and moving to them is an API change left to the module's owner. | L+CI |
| `std.math.fast` | importable | f32 approximations within their stated error (`std_math_fast_is_within_its_stated_error`) | — | Bounds hold for positive normal inputs only; `fast_pow`, `fast_tan` have none; `fast_ipow_*` is not exact. | L+CI |
| `std.math.math` | importable | libm-backed and intrinsic functions, rounding, `gcd`, `factorial`, classification, within 2 ulp of Rust's libm on the tested points (`std_math_math_matches_libm`) | — | `factorial`, `ipow`, `lcm` wrap on overflow. `tanh` is NaN above ~355; `sinh`/`tanh` lose all accuracy near 0 (untested; see Defects). | L+CI |
| `std.memory.page` | importable | (imported only; the runtime services are run by `crates/codira_runtime/tests/native_memory.rs` with their own declarations) | — | Raw OS memory; W^X enforced by the runtime; 0 on failure. | L+CI (imported) |
| `std.memory.region` | importable | arenas with quotas, alloc, used, free (`a_program_uses_std_memory_region_and_its_value_struct`) | — | Untraced memory: GC references stored there are invisible to the collector; stale addresses are not caught. Passing `Region` across modules allocates (value structs are boxed across modules). | L+CI |
| `std.net.net` | importable | Raw TCP and UDP over integer handles (a host is a `String`, so `std.http` can pass one parsed from a URL): connect (with timeout), listen, accept, read, write, `net_write_all`, shutdown, timeouts, `TCP_NODELAY`, local port and addresses, datagram send and receive, close, `NET_ERR_*` codes (runtime: `tcp_echoes_and_reports_end_of_file` (1 MB both ways), `errors_are_distinguished`, `closing_a_listener_wakes_a_blocked_accept`, `udp_sends_and_receives_datagrams`; `tcp_and_udp_through_std_net`, `crates/codira/tests/net_services.rs`) | — | Every wait goes through the blocking-I/O pool. No encryption (TLS is `std.net.tls`). IPv4 and IPv6 by the system resolver, which blocks. Linux tested; macOS and Windows use the same `std::net` calls (the runtime type-checks for Windows, nothing ran there). | L+CI |
| `std.net.socket` | importable | `TcpStream`, `TcpListener`, `UdpSocket` with `Result` errors (`NetError` implements `Error`): `tcp_connect`, `tcp_listen`, `accept`, `read_bytes`, `read_to_end`, `write_all_bytes`, `write_all_string`, `shutdown_write`, `udp_bind`, `send_to`, `recv_from`, timeouts, close (`tcp_and_udp_through_std_net`; `a_codira_client_talks_to_a_rust_server`, which checks the wire bytes against a Rust server) | — | Sockets are not closed for you. An empty read is end-of-file. TLS is `std.net.tls`. | L+CI |
| `std.net.tls` | importable | TLS 1.2 and 1.3 over a `TcpStream`, through the `rustls` crate with the `ring` provider (no protocol or cryptography of ours): `tls_client_config` (platform roots, or the bundled Mozilla roots when the platform has none, plus PEM authorities you pass), `tls_client_config_pinned` (only yours), `tls_server_config` (PEM chain and key), `tls_connect`, `tls_accept`, `tls_read_bytes`, `tls_write_all_bytes`, `tls_shutdown`, `tls_close`, `tls_alpn`, `tls_version`, `last_error` (runtime: `trusted_chain_carries_data_both_ways`, the refusals of an untrusted authority, a wrong name, an expired and a not-yet-valid certificate, IP-address names, truncation, extra trust anchors, bad configurations; `curl_and_openssl_talk_to_a_codira_https_server` (curl and openssl as peers: TLS 1.2 and 1.3, ALPN, IP and DNS names, 400 KB bodies, refusal without our authority), `a_codira_client_verifies_the_certificates_of_https_servers` (a rustls server: trusted, untrusted, wrong name, expired, other authority, cut connection), `crates/codira/tests/https_services.rs`) | `std.net.socket` | Verification is always on: there is no way to skip it. A connection cut without `close_notify` is `Truncated`. No client certificates, no session resumption control, no post-quantum hybrid key exchange (that needs the aws-lc-rs provider, a C library). Linux tested; macOS and Windows use the same crates (the runtime type-checks for Windows, nothing ran there). | L+CI |
| `std.process.process` | importable | `Command` (program, args, env, `clear_env`, `current_dir`, stdin/stdout/stderr inherit, pipe or null), `start`, `wait`, `try_wait`, `kill`, `detach`, `write_stdin`, `close_stdin`, `read_to_end`, `run`, `output`; `ExitStatus` (code or signal); `ProcessError` implements `Error` (runtime: four tests in `native_spawn`; `std_process_runs_and_controls_children`, `crates/codira/tests/process_services.rs`) | — | No shell: the program is started directly and arguments are passed as given. Pipes are `std.fs.fs` file handles; read output to the end before `wait` (a full pipe deadlocks); `output` captures stdout only. A child never waited for is a zombie. Tested on Linux. The runtime type-checks for `x86_64-pc-windows-gnu` but nothing here ran on Windows; there, `kill` while another task is waiting for the same child returns an error. | L+CI |
| `std.random.rng` | importable | xoshiro256** seeded by SplitMix64, against a Rust reference implementation (`std_random_rng_is_xoshiro256_starstar`); `os_random_u64`, `os_random_bytes`, `rng_from_entropy` from the runtime's entropy service (`the_entropy_service_gives_fresh_bytes`) | — | The generator is **not cryptographic**; the `os_random_*` bytes are (the operating system's generator). | L+CI |
| `std.result.result` | importable | `Result[T, E]` with `is_ok`, `is_err`, `ok`, `err`, `unwrap_or`, `unwrap_or_else`, `map`, `map_err`, `and_then`, `or`, `expect`, `unwrap`, `from_optional`; `?` on it (`std_result_fs_file_and_text_ascii_read_and_parse_a_file`; `crates/codira/tests/generic_enums.rs`) | — | `unwrap`, `expect` and `expect_err` panic. Cranelift `--jit` refuses `?`. A postcondition about a returned `Result` comes back Unknown from the verifier. | L+CI |
| `std.sys.arg` | importable | `args`, `argv`, `program_name`, `has_flag`, `get_option`, `positional_arg`, `env_get`, `env_has` as `String`/`String?` (`std_string_modules_work`) | — | Under `codira run` the arguments are the `codira` command line's, not the program's. | L+CI |
| `std.sys.terminate` | importable | `panic` writes `panic: <message>` and aborts; `assert`, `write_stderr` (`std_sys_terminate_panics_with_its_message`) | — | `debug_assert` follows the runtime's build, not the program's. | L+CI |
| `std.task.send` | importable | the marker traits `Send` (values cross between tasks) and `Share` (they cross without a copy), implemented by the compiler from a type's structure, as bounds on generic task functions and channel elements (`crates/codira/tests/task_values.rs`: `generic_task_functions_bounded_by_send`; `codira_hir`'s `validator::tasks` tests) | — | Not implementable by hand. | L+CI |
| `std.text.ascii` | importable | `is_space`, `is_digit`, `next_word`, `parse_i64` with a `ParseError` naming the offending byte's index, which implements `std.error.error`'s `Error`; all four `@inline`, compiled into their callers (`std_result_fs_file_and_text_ascii_read_and_parse_a_file`; `error_context.rs`; `error_propagation.rs`) | — | ASCII only. `parse_i64` reports overflow as an error, not a wrap. | L+CI |
| `std.time.date` | importable | Instant to calendar fields in a zone (`time_in_zone`, `local_time`, `utc_time`: year to second, weekday, day of year, UTC offset, DST), civil time to instant with gaps and folds reported (`instant_in_zone`, `Resolution`), zone abbreviation, system zone name, RFC 3339 format and parse, `now_unix`, `TimeError` implements `Error`; `jiff` in the runtime (runtime: `fields_follow_the_zone_rules`, `calendar_times_resolve_gaps_and_folds`, `rfc_3339_text_formats_and_parses`; `std_time_date_converts_between_instants_and_calendar_time`, `crates/codira/tests/date_services.rs`; the expected instants were checked against GNU `date`) | — | Needs the system's tz database on Unix (`/usr/share/zoneinfo`); without it only `UTC` is known and other names are `UnknownZone`. Bundled on Windows (not run here). Years -9999 to 9999. `now_unix` has the `f64` clock's precision. Adds about 484 KiB (0.39%) to the release `codira` binary (127,311,264 vs 126,815,808 bytes, measured). | L+CI |
| `std.time.time` | importable | `Duration` arithmetic, monotonic `Instant`, sleep, wall clock (`std_time_measures_and_sleeps`) | — | Duration arithmetic wraps on overflow (except `duration_sub`, which saturates). Wall clock is an `f64` of seconds. | L+CI |
| `std.ai.algorithm.functional` | importable | map/zip/reduce helpers over raw `f32` tensor buffers (imported by the import ratchet; not run) | — | Raw addresses, caller-owned memory. | — |
| `std.ai.tensor.buffer` | importable | `f32` tensor views over caller memory, sized with `std.ai.tensor.raw`'s module-level constants (imported by the import ratchet; not run) | — | Views over caller memory; no ownership. | — |
| `std.ai.tensor.raw` | importable | element sizes as module-level constants (`SIZE_F32`, ..), raw loads and stores (imported by the import ratchet; not run) | — | Raw loads and stores. | — |
| `std.ai.tensor.shape` | importable | tensor shapes up to `MAX_RANK` (a module-level constant) (imported by the import ratchet; not run) | — | — | — |

## Checks but not importable

| module | status | what works (test) | blocked by | safety | platforms |
|---|---|---|---|---|---|
| `std.sys.assert_compare` | importable | `assert_eq`, `assert_ne`, `assert_lt`, `assert_le` over any `EqualityComparable` / `Comparable` + `Stringable` type, printing both sides when they fail (`std_builtin_core.rs`: `comparing_assertions_pass_silently_and_print_both_sides_when_they_fail`) | — | Aborts with `panic: assertion failed: .. (left: .., right: ..)`. | CI |
| `std.ai.quantize` | importable | symmetric and asymmetric `i8` quantization, `dequantize`, `quantized_dot`, `quantization_error` (`std_ai_kernels.rs`: `quantization_round_trips_within_half_a_step`) | — | — | CI |
| `std.ai.linalg.vector` | importable | BLAS level 1: `dot`, `axpy`, `scale`, norms, distances (`std_ai_kernels.rs`: `vector_kernels_dot_norm_and_scale`) | — | Raw addresses. | CI |
| `std.builtin.string_literal` | importable | `StringLiteral` (address and length of static bytes): `string_literal_from_raw`, `_len`, `_byte`, `_eq`, `_cmp` (`std_builtin_modules.rs`: `string_literal_describes_static_bytes_by_address_and_length`) | — | The compiler does not yet produce one from a `"..."` token; superseded by the planned `std.string`. | CI |
| `std.math.sequence` | importable | `iota`, `arange`, `linspace`, returning the growable array `[i64]` / `[f64]` (`std_builtin_modules.rs`: `math_sequences_iota_arange_and_linspace`) | — | Returned `List` before; the growable array supersedes it. | CI |
| `std.prelude` | checks-but-not-importable | — | by design, not a defect: it is the file that imports all of `std/` for the standard library's own check (1051 diagnostics are those of the modules that still fail); programs have no prelude, so nothing imports it and it is not meant to become importable | — | — |

## Fails

| module | status | what works (test) | blocked by | safety | platforms |
|---|---|---|---|---|---|
| `std.ai.algorithm.reduction` | importable | sums, means, variance, min/max, arg-extremes and row-wise reductions of an `f32` view (`std_ai_kernels.rs`: `matmul_reductions_activations_and_a_linear_layer_run`) | — | Raw addresses. | CI |
| `std.ai.linalg.matmul` | importable | `matmul`, `gemm`, `transpose`, `matvec`, `outer` on `f32` views (`std_ai_kernels.rs`: `matmul_reductions_activations_and_a_linear_layer_run`) | — | Raw addresses, caller-owned memory. | CI |
| `std.ai.nn.activation` | importable | `relu`, `sigmoid`, `tanh`, `gelu`, `softmax`, `softmax_rows`, .. on `f32` views (`std_ai_kernels.rs`: `matmul_reductions_activations_and_a_linear_layer_run`) | — | — | CI |
| `std.ai.nn.layer` | importable | `linear`, `layer_norm`, `rms_norm`, attention scores on `f32` views (`std_ai_kernels.rs`: `matmul_reductions_activations_and_a_linear_layer_run`) | — | — | CI |
| `std.atomic.atomic` | importable | `AtomicU64`, `AtomicI64`, `AtomicU32`, `AtomicBool`: handles to a cell of a `Region` (std.memory.region), shared by every copy, including those sent to tasks; `load`, `store`, `fetch_add`/`fetch_sub` (and `fetch_and`/`or`/`xor` on `AtomicU64`), `exchange`, `compare_exchange` (`CasResult`); `MemoryOrder`, `atomic_fence` (`std_atomics_are_shared_by_tasks`: eight tasks adding to one counter, compare-exchange that misses and wins) | — | Every operation is sequentially consistent whatever ordering it is given. The cell lives as long as its region: a handle used after `region_free`/`region_reset` is undefined. | L+CI |
| `std.builtin.bool` | importable | `Bool`: `true_value`, `false_value`, `from_u8`, `and`, `or`, `not`, `xor`, `nand`, `eq`, `ne`, `to_bool`, `to_int`, `to_string`, `repr`, `hash_value`, `select` (`std_builtin_core.rs`: `bool_values_combine_compare_convert_and_hash`) | — | A wrapper struct, distinct from the `bool` primitive. | CI |
| `std.builtin.dtype` | fails | — | 231 diagnostics (`!` on a method call; a Mojo-style `DType`) | — | — |
| `std.builtin.error` | importable | `Error` (message and code): `new`, `with_code`, `unknown`, `out_of_bounds`, `invalid_argument`, `not_found`, `already_exists`, `permission_denied`, `not_implemented`, `overflow`, `timeout`, accessors, `to_string`, `repr`, `eq`, `hash_value`, `panic`, `panic_with_context` (`std_builtin_core.rs`: `errors_carry_a_message_and_a_code_and_can_end_the_program`) | — | `panic` writes to standard error and aborts (a `String` message, which `std.sys.terminate.panic` does not take). | CI |
| `std.builtin.int` | fails | — | undefined `__panic` (a prelude name not imported) | Duplicates the primitive integers. | — |
| `std.builtin.range` | importable | `Range`, `RangeInclusive`, `SteppedRange` (`len`, `contains`, `next`, `next_back`, `to_array`, `eq`, `to_string`), `range`, `range_to`, `stepped_range` (`std_builtin_core.rs`: `ranges_count_contain_step_and_collect`) | — | `next` takes `inout self` and returns a `RangeStep`; `for` loops over `0..n` are the language's own. | CI |
| `std.builtin.simd` | fails | — | undefined `__simd_storage[T, N]` (const generics, SIMD storage) | — | — |
| `std.builtin.slice` | fails | — | `Pointer[T]` and `&T` references | Unchecked views. | — |
| `std.builtin.sort` | fails | — | undefined `__intrinsic_ilog2` | Several algorithm defects (see Defects). | — |
| `std.builtin.swap` | fails | — | undefined type `Pointer[T]` | — | — |
| `std.builtin.traits` | importable | `Copyable`, `Movable`, `Sized`, `Defaultable`, `Destructible`, `EqualityComparable`, `Comparable` (with `ne`, `le`, `gt`, `ge`, `cmp` defaults), `Stringable`, `Representable`, `Identifiable`, `Indexable`, `Lengthable`, `Arithmetic`; `EqualityComparable`, `Comparable` and `Stringable` are implemented for the integer and float types, `bool`, `str` and `String` (`std_builtin_core.rs`: `the_core_traits_bound_generic_code_and_supply_their_defaults`, `the_primitive_types_implement_the_comparison_and_formatting_traits`) | — | `Hashable` is `std.hashlib.hash`'s; `Writable`, `Formattable` and `Iterable` were removed (they took trait-object parameters; iteration is `std.iter.iter`'s `Iterator[T]`). | CI |
| `std.builtin.tuple` | fails | — | undefined type `String` | Duplicates language tuples. | — |
| `std.builtin.types` | fails | — | undefined type `f16`; *needs: the `f16` and `bf16` types, and sizeof/alignof intrinsics it does not declare* | — | — |
| `std.collections.array` | fails | — | undefined `FixedBuf[T, N]` (const generics) | — | — |
| `std.ffi.cstring` | importable | `CString`: `cstring_from_string`, `_from_bytes`, `_from_address`, `_to_string` (`String?`), `_len`, `_byte_at` (`u8?`), `_equals`, `_concat`, `null_cstring` (`std_ffi.rs`: `cstring_is_built_from_strings_bytes_and_addresses`) | — | Holds a `[u8]`, so there is no stable C address to hand out: that is the planned `std.ffi`'s job. | CI |
| `std.ffi.unsafe_union` | importable | `UnsafeUnion`: a zero-filled byte region with little-endian store/load of integers, floats and bool, `store_bytes`/`load_bytes`, `zero`, `size` (`std_ffi.rs`: `an_unsafe_union_reinterprets_the_bytes_it_was_given`) | — | Not a C union: a byte array, not layout-compatible, with no C address. | CI |
| `std.gpu.globals` | fails | — | `WARP_SIZE` is not a constant (its initializer calls a function) | No kernel launch exists. | — |
| `std.gpu.host_info` | fails | — | use of possibly-uninitialized variable `info` | — | — |
| `std.gpu.id` | fails | — | 547 diagnostics (`StringLiteral` parameters) | — | — |
| `std.gpu.intrinsics` | fails | — | 638 diagnostics (undefined type `StringLiteral` first) | — | — |
| `std.gpu.profiler` | importable | `ProfileBlock` (`new`, `from_start`, `name`, `start_time`, `elapsed_ns`, `finish`, `report`), `time_block`, `perf_counter_ns` (`std_gpu.rs`: `a_profile_block_times_a_block_and_reports_on_stderr`) | — | Times on the CPU's monotonic clock, not on a device. | CI |
| `std.gpu.warp` | fails | — | 484 diagnostics (`globals.WARP_SIZE` read as a field first) | — | — |
| `std.hashlib.hasher` | importable | `Hasher` trait (writers take the hasher by value and return it); `AHasher` and `Fnv1aHasher`, each with free functions that change the caller's hasher in place (`fnv1a_write_string(h, s)` with `var h`) and the trait's by-value writers; `hash_with[H: Hasher, V: Hashable]` (`the_std_hasher_takes_the_hasher_in_place`: FNV-1a of a `String` against its `hash_value`, the in-place and by-value writers against each other, `reset`) | — | `AHasher` uses fixed seeds: not DoS-resistant. Neither hasher is keyed. | L+CI |
| `std.math.polynomial` | importable | Horner (`polynomial_evaluate`, `_f32`, `_fma`, `_ascending`, `_with_derivative`, `_compensated`), Estrin, `polynomial_from_roots`, on `[f64]` / `[f32]` (`std_builtin_modules.rs`: `polynomials_are_evaluated_by_every_scheme_and_built_from_roots`) | — | Estrin gave wrong results for odd coefficient counts before this module could be run; it pairs from the low-degree end now. | CI |
| `std.memory.alloc` | fails | — | 93 diagnostics (`&` for `&&` among them) | — | — |
| `std.memory.arc_pointer` | importable | shared plain data with an atomic strong count: `new`, `read`, `clone`, `destroy`, `strong_count`, `is_unique`, `ptr_eq`; crosses between tasks when its pointee may be shared (`crates/codira/tests/task_values.rs`: `the_standard_librarys_pointers_import_and_work`, `an_arc_pointer_crosses_when_its_pointee_can_be_shared`) | — | Plain data only (the compiler refuses any other `T`). Counts change only on explicit `clone`/`destroy`; copies are uncounted, and a copy used after the last `destroy` dangles. The pointee is read-only after `new`. | L+CI |
| `std.memory.memory` | fails | — | undefined `__intrinsic_memcpy` | `constant_time_eq` is not checked to be constant time. | — |
| `std.memory.owned_pointer` | fails | — | undefined `__intrinsic_addr_to_ref` | Nothing is freed automatically; copies can double free. | — |
| `std.memory.pointer` | importable | checked typed addresses of plain data in raw memory: `alloc`, `free`, `read`, `write` (null-checked), arithmetic, comparison, `to_string`; never crosses between tasks (`crates/codira/tests/task_values.rs`: `the_standard_librarys_pointers_import_and_work`, `pointers_that_write_never_cross_between_tasks`, `a_pointer_to_a_string_is_refused_through_a_generic_wrapper`; `crates/codira/tests/raw_memory.rs`) | — | Plain data only (the compiler refuses any other `T`). Not memory safe: no lifetime, liveness or alignment checking. | L+CI |
| `std.memory.unsafe_pointer` | importable | unchecked typed addresses of plain data: `alloc` (zeroed), `free`, `load`, `store`, element access, bulk copy and zeroing, arithmetic; never crosses between tasks (`crates/codira/tests/task_values.rs`: `the_standard_librarys_pointers_import_and_work`, `pointers_that_write_never_cross_between_tasks`) | — | Unsafe by design; plain data only (the compiler refuses any other `T`). | L+CI |
| `std.os.os` | importable | `listdir` (`DirEntry`: name, directory / file / symlink), `mkdir`, `mkdir_exist_ok`, `makedirs`, `rmdir`, `remove`, `rename`, `getcwd`, `chdir`; each returns `Result[_, OsError]` carrying the runtime's `FS_ERR_*` code (`std_paths.rs`: `os_lists_creates_renames_and_removes_and_reports_what_failed`) | — | `chdir` changes the whole process's directory (see `std.env.env`). Superseded by the planned `std.fs`. | CI |
| `std.os.path` | importable | `join`, `join3`, `split`, `splitext`, `basename`, `dirname`, `normpath`, `abspath`, and the queries `isdir`, `isfile`, `islink`, `exists` through the runtime's `codira_fs_stat` (`std_paths.rs`: `os_path_splits_joins_normalises_and_asks_the_file_system`) | — | `/` only: wrong on Windows. | CI |
| `std.pathlib.path` | importable | `Path` (a class over the path text): name, stem, suffix, suffixes, parent, join, `with_suffix`, `with_name`, `absolute`, `cwd`, `home`; `exists`, `is_dir`, `is_file`, `is_symlink`, `stat` (`FileStat?`), `read_text` / `read_bytes` (`String?`, `[u8]?`), `write_text` / `write_bytes`, `mkdir`, `rmdir`, `unlink`, `rename`, `iterdir` (`std_paths.rs`: `a_pathlib_path_names_reads_writes_lists_and_removes_files`) | — | Reaches the runtime's file services directly (they take `str`, a `Path` holds a `String`). No `resolve`: there is no canonical-path service. | CI |
| `std.random.random` | fails | — | module-level `var`; *needs: module-level mutable state (its generator is a global, and the compiler rejects a module-level `var`); and the growable `Array`* | Not cryptographic. Its entropy source `_platform_random_seed` does not exist (the runtime now has one, `codira_random_fill`, which `std.random.rng` uses). `shuffle`/`random_choice` have modulo bias (see Defects). | — |
| `std.sys.info` | fails | — | undefined value `__intrinsic_target_os` (its module-level `let`s would call it, so they are not constants either) | — | — |
| `std.sys.intrinsics` | fails | — | undefined trait `StringLiteral` | Unsafe by design. | — |
| `std.testing.suite` | importable | `TestSuite`: `test_suite_new`, `_add_test`, `_run` (results in order, timed with `std.time.time`), `_run_and_print`, `_run_and_exit`; `SuiteResults` with `suite_results_all_passed`, `_failures`, `_report` (`std_testing.rs`: `a_suite_runs_its_tests_in_order_and_reports_each_outcome`) | — | A test returns `nil` (pass) or a message (fail); a panic is not caught, because the language cannot recover from one. | CI |
| `std.testing.testing` | importable | Aborting assertions with a message you give (`assert_true`, `assert_false`, `assert_equal`, `assert_not_equal`, `assert_almost_equal`, `assert_is_none`, `assert_is_some`, `assert_greater`, `assert_greater_equal`, `assert_less`, `assert_contains`) and the `expect_*` forms with a default message (`std_testing.rs`: `assertions_pass_silently_and_a_failed_one_prints_what_differed_and_aborts`) | — | A failed assertion prints `panic: ..` to standard error and aborts: panics cannot be caught, so there is no `assert_raises`; `std.testing.suite` tests return their failure instead. | CI |

## Planned

Modules of the target layout ([ARCHITECTURE.md](ARCHITECTURE.md)) that
have no file yet. "Replaces" names what today's file becomes. The layer
is the API layer of the architecture, not a schedule; the milestone is in
[ROADMAP.md](ROADMAP.md).

| module | status | layer and purpose | blocked by (language, then runtime) | safety target | platforms |
|---|---|---|---|---|---|
| `std.panic` | planned | core: panic, assert, assert_eq, unreachable, todo (replaces `std.sys.terminate`, `std.sys.assert_compare`) | comparisons now go through `Eq`/`Ord`; formatting a `T` in the message | `@noalloc`; panics by definition | — |
| `std.option` | planned | core: helpers for `T?` (replaces `std.collections.optional`) | generic enums | `@noalloc @nopanic` except `unwrap`/`expect` | — |
| `std.result` | planned | core: `Result[T, E]` combinators (a first version exists as `std.result.result`) | moving it to `std.result` | `@noalloc @nopanic` except `unwrap`/`expect` | — |
| `std.str` | planned | core: operations on `str` (UTF-8 validation, find, split views, trim), byte-indexed | slices of `str` | `@noalloc`; byte indices; `T?` on bad boundaries | — |
| `std.slice` | planned | core: views, search, sort, binary search (replaces `std.builtin.slice`, `std.collections.span`, `std.builtin.sort`) | growable arrays (in progress), operators through traits | `@noalloc` except `stable_sort` | — |
| `std.num` | planned | core: integer and float limits, checked/wrapping/saturating/overflowing arithmetic, parsing (replaces the limits in `std.math.constants` and `std.builtin.types`) | module-level constants, `Result` | `@noalloc @nopanic` | — |
| `std.mem` | planned | core: copy, fill, compare, align, `size_of` (replaces `std.memory.memory`) | sizeof/alignof intrinsics | `@noalloc` | — |
| `std.ptr` | planned | core (unsafe): one raw typed pointer (replaces `std.memory.pointer`, `std.memory.unsafe_pointer`) | — | Explicitly unsafe | — |
| `std.cmp` | planned | fundamental: `Eq`, `Ord`, `Ordering`, min/max | operators through traits (`Eq`/`Ord` exist as `std.cmp.cmp`) | `@noalloc @nopanic` | — |
| `std.ops` | planned | fundamental: operator traits | operators through traits | — | — |
| `std.convert` | planned | fundamental: `From`/`Into`/`TryFrom` (`From`/`Into` exist as `std.convert.convert`) | `TryFrom` needs nothing more; blanket `Into` needs blanket implementations | — | — |
| `std.iter` | planned | fundamental: `Iterator`, adapters (`map`, `filter`, `zip`, `enumerate`, `chain`, `take`, `fold`, ...) (`Iterator[T]` and a first set of adapters exist as `std.iter.iter`) | associated types (an `Item` type) are not needed with `Iterator[T]`; blanket adapter methods (`it.map(f)` on every iterator) need blanket implementations | Adapters `@noalloc`; `collect` allocates | — |
| `std.string` | planned | fundamental: owned UTF-8 `String` (replaces `std.collections.string`, `std.builtin.string_literal`) | moving the built-in `String`'s extras into `std.string` | Allocates; byte indices | — |
| `std.collections` | planned | fundamental: `Array` (growable), `Map`, `Set`, `Deque`, `BinaryHeap`, `BitSet`, ordered map (replaces today's `std.collections.*`) | `BitSet`, ordered map, a keyed hasher; `Map`, `Set`, `Deque`, `BinaryHeap` exist under `std.collections.*` on growable arrays | Keyed default hasher (DoS-resistant) | — |
| `std.hash` | planned | fundamental: `Hash`/`Hasher` traits, FNV-1a, a keyed default hasher (replaces `std.hashlib.*`) | generic traits, in-place parameters | Default hasher keyed per process | — |
| `std.fmt` | planned | fundamental: `Display`/`Debug` traits, number formatting and parsing (replaces `std.format.*`) | generic traits; format specs (`f"{x:>8.3}"`) and a debug form of every type (`f"{x:?}"`) are built into the compiler | — | — |
| `std.alloc` | planned | fundamental: `Region`, pages, aligned allocation, allocator interface (replaces `std.memory.region`, `std.memory.page`, `std.memory.alloc`) | — | Raw memory | — |
| `std.random` | planned | fundamental: one `Rng` API (replaces `std.random.rng`, `std.random.random`), seeded or from OS entropy | — (the runtime entropy service exists: `codira_random_fill`) | Default generator not cryptographic; `std.crypto.random` is | — |
| `std.io` | planned | application: `Reader`/`Writer`, buffered I/O, stdin/stdout/stderr | `Result`, growable arrays, trait objects or generic traits; runtime stdin/stdout services | — | — |
| `std.fs` | planned | application: `File`, directories, metadata, `read_to_end`/`write_all` with `Result` (replaces `std.fs.fs`, `std.os.os`, file parts of `std.pathlib.path`) | `Result`, `String`; runtime directory services | Typed handles; `Result` errors | — |
| `std.path` | planned | application: one `Path` type and pure path functions, per-platform separators (replaces `std.os.path`, `std.pathlib.path`) | `String` | — | — |
| `std.env` | planned | application: arguments, environment variables, current directory (`std.env.env` replaced `std.os.env`, which is removed; `std.sys.arg` remains) | a current-directory service; `std.sys.arg` has arguments and environment | — | — |
| `std.process` | planned | application: exit, abort, pid, spawning commands (`std.process.process` replaced `std.os.process`, which is removed; exit/abort stay in `std.sys.terminate` for now) | `String`, `Result`; runtime process services | — | — |
| `std.thread` | planned | application: OS threads beyond `spawn` (names, sleep, available parallelism) | runtime thread services | — | — |
| `std.sync` | planned | application: `Mutex`, `RwLock`, `Once`, `Condvar`, `Barrier`; also covers the proposed `concurrent` | in-place parameters or classes; runtime lock services that park for the GC | — | — |
| `std.atomic` | planned | application: atomics with orderings (replaces `std.atomic.atomic`) | module-level constants; atomic intrinsics in the compiler | — | — |
| `std.text` | planned | application: Unicode (char properties, case, normalization, grapheme segmentation) | `String`, tables (module-level constants) | — | — |
| `std.encoding` | planned | application: base64/base32/hex (strict and lenient), UTF-16, percent-encoding (replaces `std.base64.*`) | `Result`, growable arrays | Strict decoding by default | — |
| `std.toml` | planned | application: parse and print TOML | as `std.json.json` | — | — |
| `std.regex` | planned | application: linear-time regular expressions (no backtracking) | `String`, collections | Linear time: no catastrophic backtracking | — |
| `std.crypto` | planned | application: hashes (today's `std.crypto.hash`), HMAC, HKDF, AEAD, CSPRNG, constant-time compare, over audited runtime crates | runtime services; secret types | Cryptographic; secrets `secret`-typed | — |
| `std.compress` | planned | application: deflate/gzip/zlib, zstd, over runtime crates | runtime services | Output size limits (zip bombs) | — |
| `std.http` | planned | application: HTTPS. The HTTP/1.1 client and server over TCP are `std.http.{message,wire,client,server}` (importable); HTTPS is built (`https://` URLs in the client, `serve_tls_connection` in the server, over `std.net.tls`); what is planned is the rest of the application layer (HTTP/2, cookies, redirects, proxies) | `std.net.socket`, rustls in the runtime | TLS verified by default | — |
| `std.cli` | planned | application: command-line argument parsing | `std.env`, derive (optional) | — | — |
| `std.task` | planned | advanced: helpers on `scope`/`spawn` (join handles, results, cancellation) | task payloads (strings, arrays, frozen classes across `spawn`: done, with `std.task.send`) | — | — |
| `std.channel` | planned | advanced: helpers on the language's channels (fan-in/out, timeouts) | richer channel element types | — | — |
| `std.stream` | planned | advanced: iterators over channels and I/O | `std.iter`, `std.task` | — | — |
| `std.serde` | planned | advanced: serialization framework used by `std.json`/`std.toml` | derive, generic traits | — | — |
| `std.binary` | planned | advanced: byte-order readers/writers, varints, fixed layouts | growable arrays, `Result` | Bounds-checked | — |
| `std.ffi` | planned | advanced: C strings, C types, callbacks (replaces `std.ffi.cstring`; drops `std.ffi.unsafe_union`) | `String` | Unsafe by design | — |
| `std.log` | planned | advanced: logging facade with levels and structured fields; spans for tracing | `String`, trait objects | — | — |
| `std.metrics` | planned | advanced: counters, gauges, histograms | `std.atomic` | — | — |
| `std.testing` | planned | advanced: assertions for `codira test`, property tests, golden files (replaces `std.testing.*`) | `String`, operators through traits | — | — |
| `std.bench` | planned | advanced: benchmarking with warm-up and statistics | `std.time`, closures | — | — |
| `std.tensor` | planned | domains: one tensor API over runtime-owned tensors and caller-memory views (replaces `std.ai.*`) | module-level constants; runtime services | — | — |
| `std.simd` | planned | domains: portable fixed-width vectors (replaces `std.builtin.simd`) | const generics, vector types in the compiler | — | — |
| `std.units` | planned | domains: named units and conversions on top of the language's `unit(..)` types | unit conversions in the language | — | — |
| `std.probability` | planned | domains: distributions, sampling, statistics | `std.random`, `std.math` | — | — |
| `std.async` | unsupported | not planned: `scope`/`spawn`, channels and algebraic effects cover structured concurrency without coloring functions `async`; see ARCHITECTURE.md | — | — | — |
| `std.actor` | unsupported | not planned as a module: an actor is a task owning a channel, a pattern for `std.task` docs | — | — | — |
| `std.concurrent` | unsupported | not planned: merged into `std.sync` | — | — | — |
| `std.reflection` | unsupported | not now: the language has no reflection; derive covers the common uses | — | — | — |
| `std.quantum` | unsupported | not planned: `codira quantum` compiles quantum kernels; a library would duplicate it | — | — | — |
| `std.image` | unsupported | not in `std`: a package (codecs are large and security-sensitive) | — | — | — |
| `std.science` | unsupported | not in `std`: too broad to specify; `std.math`, `std.tensor` and `std.probability` cover the base | — | — | — |

## Defects found by reading the code

These are code defects found while auditing `std/`, listed for whoever
implements the module; the code is not changed by the audit. False
documentation claims found at the same time were corrected in place
(`std.sys.terminate`, `std.math.math`, `std.math.fast`, `std.math.constants`,
`std.bit.bit`, `std.time.time`, `std.collections.optional`,
`std.hashlib.*`, `std.memory.*`, `std.builtin.sort`, `std.base64.base64`).

Line numbers are as of this page's commit.

### In importable modules

| file:line | defect |
|---|---|
| `std/math/math.code:229` | `tanh(x)` is NaN for x above about 354.9: `exp(2x)` overflows and `inf / inf` is NaN. The answer is 1. |
| `std/math/math.code:219,229` | `sinh` and `tanh` cancel catastrophically near 0: `sinh(1e-17)` is 0, not 1e-17 (relative error 100%). Use `expm1`. |
| `std/math/math.code:328` | `abs(-0.0)` returns -0.0 and a negative NaN stays negative; `__intrinsic_fabs_f64` is declared and unused. |
| `std/math/math.code:589` | `gcd` with an argument equal to the minimum i64 returns a negative number (`abs_i64` wraps). |
| `std/math/math.code:611,626` | `factorial` and `ipow` wrap silently on overflow (now documented); there is no checked form. |
| `std/math/math.code:660` | `next_power_of_two_u64(x)` for x above 2^63 returns 0 (undocumented); it also duplicates `std.bit.bit.bit_ceil`, which returns 1 there. |
| `std/math/math.code:716` | `signum(NaN)` is 0.0; IEEE practice (and Rust) is NaN. |
| `std/math/fast.code:40` | `fast_sqrt` of a negative number is 0, not NaN; of infinity, negative infinity (now documented). |
| `std/math/fast.code:64` | `floor_f32` truncates through `i32`, so it is wrong for \|x\| >= 2^31 (saturating cast); callers keep within range today. |
| `std/complex/complex.code:142` | `complex_norm` computes `sqrt(a*a + b*b)`: overflows to infinity for \|z\| above ~1e154 and underflows below ~1e-154; `hypot` exists. |
| `std/complex/complex.code:222` | `complex_powi(z, n)` for n equal to the minimum i64 returns 1 (`-exp` wraps). |
| `std/complex/complex.code:103` | `complex_div` by zero returns NaN components, while `complex_inv` of zero panics: two rules for the same case. |
| `std/complex/complex.code:246` | `complex_sqrt` loses accuracy when the real part is negative and large relative to the imaginary part (`r + re` cancels). |
| `std/base64/base64.code:122` | A group whose third symbol is `=` and fourth is not (`QQ=A`) decodes to two bytes, the second taken from the wrong position, instead of being rejected. Unused bits are not checked, so decoding is not canonical (now documented). |

### In modules that do not import yet

| file:line | defect |
|---|---|
| `std/builtin/sort.code:288` | Insertion sort's loop condition `j >= 0 & cmp(data.get(j as usize), key) > 0` uses non-short-circuit `&`: at `j == -1` it reads index `usize::MAX`. |
| `std/builtin/sort.code:210,241,329` | The same `&`/`|` for `&&`/`||` in `_merge`, `partial_sort` and `_sift_down` (`_sift_down` reads `child + 1` past the end). |
| `std/builtin/sort.code:374` | `nth_element` calls `_partition` on ranges of one or two elements, where `last - 1` and `j - 1` underflow (now documented). |
| `std/builtin/tuple.code:86,139,189,246,312` (every `eq` there), `std/memory/alloc.code:128` | `&` where `&&` is meant, in equality and range tests. A systematic substitution; every `&` between comparisons in `std/` should be reviewed. |
| `std/random/random.code:130` | `randint(I64_MIN, I64_MAX)`: the range count wraps to 0 and the modulo by 0 panics. `std.random.rng.rng_range_i64` handles this. |
| `std/random/random.code:199,216,233` | `shuffle`, `random_choice` and `random_sample` reduce with `%`, which is biased (the module's own `randint` uses rejection sampling). |
| `std/random/random.code:251` | `_platform_random_seed` is provided by nothing; the runtime's entropy service is `codira_random_fill` (used by `std.random.rng.os_random_u64`), which this module does not call. |
| `std/hashlib/hasher.code:74` | `ahasher_mix` is one multiply and one xor-shift per word: weak mixing; `buffer` is unused; `ahasher_reset` leaves `pad`. |
| `std/hashlib/hasher.code:225` | `hash_with(hasher: mut Hasher, value: Hashable)` uses traits as types (trait objects), which the language does not have. |
| `std/sys/arg.code`, `std/format/*.code` | Declare `extern func _platform_*` (and `char_from_byte`) returning `String` or `Array`: no runtime provides these symbols, and a C-ABI extern cannot return a GC object. |
| `std/os/path.code:9` | `PATH_SEP` is `/` on every platform. |
| `std/memory/owned_pointer.code`, `std/memory/arc_pointer.code` | Designs that need destructors and move-only types, which the language does not have (now documented). |
| `std/ffi/unsafe_union.code:14` | `UnsafeUnion` stores a GC byte array, so its layout is not a C union's and it cannot be passed to C. |

## Runtime services today

Everything `std` can reach outside pure computation is a runtime service
declared `extern "C"` (`crates/codira_runtime/src/native_*.rs`):

| area | services | wrapped by |
|---|---|---|
| files | `codira_fs_open`, `_read`, `_write`, `_seek`, `_size`, `_fsync`, `_close`, `_remove`, `_rename`, `_sync_dir`, `_last_os_error` | `std.fs.fs` |
| directories, metadata, temp files | `codira_fs_mkdir`, `_rmdir`, `_stat`, `_dir_open`, `_dir_next`, `_dir_close`, `_temp_file` | `std.fs.dir`, `std.fs.file` |
| hashes | `codira_hash_sha256`, `_sha512`, `_blake3` | `std.crypto.hash` |
| streaming hashes, MAC, KDF | `codira_crypto_hasher_new`, `_hmac_new`, `_update`, `_finish`, `_free`, `_hmac`, `_hmac_verify`, `_hkdf` | `std.crypto.stream`, `std.crypto.mac`, `std.crypto.kdf` |
| AEAD | `codira_aead_seal`, `_open` | `std.crypto.aead` |
| signatures, key exchange | `codira_ed25519_public_key`, `_sign`, `_verify`, `codira_x25519_public_key`, `_shared` | `std.crypto.ed25519`, `std.crypto.x25519` |
| post-quantum KEM and signatures | `codira_mlkem_keygen`, `_encaps`, `_decaps`, `codira_mldsa_keygen`, `_sign`, `_verify` | `std.crypto.mlkem`, `std.crypto.mldsa` |
| child processes | `codira_process_spawn`, `_id`, `_wait`, `_try_wait`, `_kill`, `_free` | `std.process.process` |
| environment | `codira_env_get`, `_set`, `_remove`, `_var_count`, `_var_at`, `_cwd`, `_set_cwd`, `_exe`, `_temp_dir`, `_pid` | `std.env.env` |
| sockets | `codira_net_tcp_connect`, `_tcp_listen`, `_tcp_accept`, `_read`, `_write`, `_shutdown`, `_set_timeout`, `_set_nodelay`, `_local_port`, `_local_addr`, `_peer_addr`, `_udp_bind`, `_udp_send_to`, `_udp_recv_from`, `_close`, `_last_os_error` | `std.net.net`, `std.net.socket` |
| TLS | `codira_tls_client_config`, `_server_config`, `_free_config`, `_connect`, `_accept`, `_read`, `_write`, `_shutdown`, `_alpn`, `_version`, `_close`, `_last_error` | `std.net.tls` |
| clocks | `codira_time_now`, `_monotonic_ns`, `_sleep_ns` | `std.time.time` |
| calendar and zones | `codira_time_zone_fields`, `_abbreviation`, `_timestamp`, `_system`, `_exists`, `_format`, `_parse` | `std.time.date` |
| termination | `codira_write_stderr`, `codira_abort`, `codira_exit`, `codira_is_debug` | `std.sys.terminate` |
| memory | `codira_region_*`, `codira_page_*`, `codira_icache_flush`, `codira_aligned_alloc`/`_free` | `std.memory.region`, `std.memory.page` |
| database | `codira_db_*` (open, begin, get, value_len, put, delete, commit, abort, checkpoint, close, last_os_error) | `std.db.db` |
| tensors | `codira_ai_*` (tensor new/read/free/rank/dim/numel, matmul, add, relu, softmax, linear layer) | `std.ai.runtime` |

Not provided, and needed by planned modules: standard input and output
other than `print`/`println`, directory listing and metadata, environment
variables, command-line arguments, current directory, process spawning,
OS entropy, sockets, locks that cooperate with the collector, and threads
beyond `spawn`.
