/*
 * Copyright (c) 2026 Omnira CJSC
 * Author: Tunjay Akbarli
 * Date: December 14, 2026
 *
 * Functionality:
 * - A guard around one call into Codira code during an update's probation
 *   window (see `src/probation.rs`): `codira_guard_run` runs the call
 *   behind a `sigsetjmp`; a panic in code the update replaced jumps back to
 *   it instead of ending the process.
 * - The runtime's panic entry points for that build: they take the return
 *   address -- an address inside the Codira function that panicked -- and
 *   ask the runtime whether the panic escapes to the guard; otherwise the
 *   panic is reported and ends the process as always.
 *
 * Only Codira frames and the guard's own Rust thunk (which holds nothing
 * with a destructor) lie between the `sigsetjmp` and the `siglongjmp`.
 */

#include <setjmp.h>
#include <stddef.h>
#include <stdint.h>

static _Thread_local sigjmp_buf *codira_guard_current = NULL;

/* Implemented in Rust (`probation.rs`). */
extern uint8_t codira_fault_escapes(const uint8_t *message, size_t message_len,
                                    const uint8_t *file, size_t file_len,
                                    uint32_t line, uint32_t column,
                                    const void *pc);
extern uint8_t codira_index_fault_escapes(uint64_t index, uint8_t index_is_signed,
                                          uint64_t len, const uint8_t *file,
                                          size_t file_len, uint32_t line,
                                          uint32_t column, const void *pc);
extern void codira_report_panic(const uint8_t *message, size_t message_len,
                                const uint8_t *file, size_t file_len,
                                uint32_t line, uint32_t column);
extern void codira_report_index_panic(uint64_t index, uint8_t index_is_signed,
                                      uint64_t len, const uint8_t *file,
                                      size_t file_len, uint32_t line,
                                      uint32_t column);

/* Runs `thunk(data)`; 0 when it returned, 1 when a fault escaped it. */
int codira_guard_run(void (*thunk)(void *), void *data) {
    sigjmp_buf buf;
    sigjmp_buf *volatile previous = codira_guard_current;
    /* The signal mask is saved: a jump out of a signal handler puts it back. */
    if (sigsetjmp(buf, 1) != 0) {
        codira_guard_current = previous;
        return 1;
    }
    codira_guard_current = &buf;
    thunk(data);
    codira_guard_current = previous;
    return 0;
}

/* Ends the innermost guarded call of this thread. The caller has checked that
 * only Codira frames, and Rust frames holding nothing, are above its guard. */
void codira_guard_throw(void) {
    if (codira_guard_current != NULL) {
        siglongjmp(*codira_guard_current, 1);
    }
}

void codira_guarded_panic(const uint8_t *message, size_t message_len,
                          const uint8_t *file, size_t file_len, uint32_t line,
                          uint32_t column) {
    const void *pc = __builtin_return_address(0);
    if (codira_guard_current != NULL &&
        codira_fault_escapes(message, message_len, file, file_len, line, column, pc)) {
        siglongjmp(*codira_guard_current, 1);
    }
    codira_report_panic(message, message_len, file, file_len, line, column);
}

void codira_guarded_panic_index_out_of_bounds(uint64_t index, uint8_t index_is_signed,
                                              uint64_t len, const uint8_t *file,
                                              size_t file_len, uint32_t line,
                                              uint32_t column) {
    const void *pc = __builtin_return_address(0);
    if (codira_guard_current != NULL &&
        codira_index_fault_escapes(index, index_is_signed, len, file, file_len, line,
                                   column, pc)) {
        siglongjmp(*codira_guard_current, 1);
    }
    codira_report_index_panic(index, index_is_signed, len, file, file_len, line, column);
}
