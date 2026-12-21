/*
 * Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Mock runtime ABI shared by the immutable core, the versioned shims and the host (context vtable, host API, shim table, core jump table slots).
 */
#ifndef CAPSR_CORE_H
#define CAPSR_CORE_H

#include <stdint.h>

#define CAPSR_HIDDEN __attribute__((visibility("hidden")))
#define CAPSR_EXPORT __attribute__((visibility("default")))

/* ABI revision of the host API and of the core jump table. */
#define CAPSR_HOST_ABI 1u
#define CAPSR_CORE_ABI 1u

/* "CAPSRSHM" little endian. */
#define CAPSR_SHIM_MAGIC 0x4d48535253504143ull

/*
 * Environment vtable handed to every core function. The core has no globals,
 * no libc and no relocations: everything it needs from the outside world is
 * reached through this pointer.
 */
struct capsr_ctx {
    void *user;
    void *(*alloc)(void *user, uint64_t size);
    void (*log)(void *user, uint64_t event, uint64_t value);
    uint64_t (*ticks)(void *user);
};

/* What the host (loader or dlopen oracle) passes to capsr_entry. */
struct capsr_host_api {
    uint32_t abi;  /* CAPSR_HOST_ABI */
    uint32_t size; /* sizeof(struct capsr_host_api) */
    void *user;
    void *(*alloc)(void *user, uint64_t size);
    void (*log)(void *user, uint64_t event, uint64_t value);
    uint64_t (*ticks)(void *user);
};

/*
 * Returned by capsr_entry. Lives in .data.rel.ro of the shim; every pointer in
 * it is fixed up by an R_X86_64_RELATIVE relocation.
 */
struct capsr_shim_table {
    uint64_t magic;     /* CAPSR_SHIM_MAGIC */
    uint32_t version;   /* 22, 30, or 100 + n for synthetic shims */
    uint32_t layout_id; /* object layout generation */
    uint64_t epoch;
    uint32_t core_abi; /* CAPSR_CORE_ABI the shim was linked against */
    uint32_t nfuncs;   /* number of non-NULL function pointers below */
    const char *(*behaviour)(void);
    uint64_t (*object_header_size)(void);
    uint64_t (*run_workload)(uint64_t seed);
    uint64_t (*feature)(uint64_t x); /* NULL when the version lacks it */
};

typedef const struct capsr_shim_table *(*capsr_entry_fn)(const struct capsr_host_api *);

/* Parameters the shim passes to the core workload. */
struct core_params {
    uint64_t mix_variant; /* 0 = xorshift-multiply, 1 = rotate-add-xor */
    uint64_t header_size; /* object header bytes */
    uint64_t payload_size;
    uint64_t object_count;
    uint64_t bulk_rounds;
    uint64_t version;
};

/* Log events (the core has no strings, only numbers). */
#define CAPSR_EV_WORKLOAD_BEGIN 1u
#define CAPSR_EV_OBJECTS 2u
#define CAPSR_EV_WORKLOAD_END 3u
#define CAPSR_EV_ALLOC_FAILED 4u

/*
 * Core jump table (CJT). 64 slots of 16 bytes at the very start of the first
 * core page. Slot i is "jmp rel32" (5 bytes) followed by 11 bytes of int3.
 * The slot INDEX is the ABI: slots are append-only. Shims call the core only
 * through these symbols, which the static linker resolves to direct rel32
 * calls, so no dynamic relocation ever points into the core.
 */
#define CAPSR_CJT_SLOTS 64
#define CAPSR_CJT_SLOT_SIZE 16

uint64_t capsr_cjt_0(void) CAPSR_HIDDEN; /* core_abi_version */
uint64_t capsr_cjt_1(const struct capsr_ctx *, uint64_t x, uint64_t variant) CAPSR_HIDDEN; /* core_mix */
uint64_t capsr_cjt_2(const struct capsr_ctx *, const uint8_t *p, uint64_t n) CAPSR_HIDDEN; /* core_checksum */
uint64_t capsr_cjt_3(const struct capsr_ctx *, uint64_t count, uint64_t header, uint64_t payload,
                     uint64_t seed) CAPSR_HIDDEN; /* core_obj_build */
uint64_t capsr_cjt_4(const struct capsr_ctx *, uint64_t seed, uint64_t rounds) CAPSR_HIDDEN; /* core_bulk */
uint64_t capsr_cjt_5(const struct capsr_ctx *, const struct core_params *, uint64_t seed) CAPSR_HIDDEN; /* core_workload */
uint64_t capsr_cjt_6(const struct capsr_ctx *, uint64_t x, uint64_t k) CAPSR_HIDDEN; /* core_feature_fold (added for v30) */

#define core_call_abi_version capsr_cjt_0
#define core_call_mix capsr_cjt_1
#define core_call_checksum capsr_cjt_2
#define core_call_obj_build capsr_cjt_3
#define core_call_bulk capsr_cjt_4
#define core_call_workload capsr_cjt_5
#define core_call_feature_fold capsr_cjt_6

#endif
