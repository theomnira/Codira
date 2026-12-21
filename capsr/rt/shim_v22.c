/*
 * Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Versioned shim for runtime v22: 16-byte object headers, xorshift-multiply mixing, no feature function.
 */
#include "shim_glue.h"

#define V22_HEADER_SIZE 16u

static const char *v22_behaviour(void) {
    return "capsr-rt v22: layout=1 header=16 mix=xorshift-multiply objects=64x48 bulk_rounds=3";
}

static uint64_t v22_object_header_size(void) { return V22_HEADER_SIZE; }

static uint64_t v22_run_workload(uint64_t seed) {
    struct capsr_ctx ctx;
    if (!shim_make_ctx(&ctx))
        return 0;
    struct core_params p;
    p.mix_variant = 0;
    p.header_size = V22_HEADER_SIZE;
    p.payload_size = 48;
    p.object_count = 64;
    p.bulk_rounds = 3;
    p.version = 22;
    return core_call_workload(&ctx, &p, seed);
}

static const struct capsr_shim_table v22_table = {
    .magic = CAPSR_SHIM_MAGIC,
    .version = 22,
    .layout_id = 1,
    .epoch = 2201,
    .core_abi = CAPSR_CORE_ABI,
    .nfuncs = 3,
    .behaviour = v22_behaviour,
    .object_header_size = v22_object_header_size,
    .run_workload = v22_run_workload,
    .feature = 0,
};

CAPSR_EXPORT const struct capsr_shim_table *capsr_entry(const struct capsr_host_api *host) {
    if (!shim_accept_host(host))
        return 0;
    return &v22_table;
}
