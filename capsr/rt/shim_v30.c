/*
 * Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Versioned shim for runtime v30: 24-byte object headers, rotate-add-xor mixing and an extra feature function (core slot 6).
 */
#include "shim_glue.h"

#define V30_HEADER_SIZE 24u

static const char *v30_behaviour(void) {
    return "capsr-rt v30: layout=2 header=24 mix=rotate-add-xor objects=80x40 bulk_rounds=4 feature=fold30";
}

static uint64_t v30_object_header_size(void) { return V30_HEADER_SIZE; }

static uint64_t v30_run_workload(uint64_t seed) {
    struct capsr_ctx ctx;
    if (!shim_make_ctx(&ctx))
        return 0;
    struct core_params p;
    p.mix_variant = 1;
    p.header_size = V30_HEADER_SIZE;
    p.payload_size = 40;
    p.object_count = 80;
    p.bulk_rounds = 4;
    p.version = 30;
    return core_call_workload(&ctx, &p, seed);
}

static uint64_t v30_feature(uint64_t x) {
    struct capsr_ctx ctx;
    if (!shim_make_ctx(&ctx))
        return 0;
    return core_call_feature_fold(&ctx, x, 30);
}

static const struct capsr_shim_table v30_table = {
    .magic = CAPSR_SHIM_MAGIC,
    .version = 30,
    .layout_id = 2,
    .epoch = 3001,
    .core_abi = CAPSR_CORE_ABI,
    .nfuncs = 4,
    .behaviour = v30_behaviour,
    .object_header_size = v30_object_header_size,
    .run_workload = v30_run_workload,
    .feature = v30_feature,
};

CAPSR_EXPORT const struct capsr_shim_table *capsr_entry(const struct capsr_host_api *host) {
    if (!shim_accept_host(host))
        return 0;
    return &v30_table;
}
