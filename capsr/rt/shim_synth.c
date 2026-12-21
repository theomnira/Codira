/*
 * Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Template for synthetic benchmark shims; build.sh --synthetic K compiles it K times with CAPSR_SYNTH_ID=1..K to get K distinct versions over the same core.
 */
#include "shim_glue.h"

#ifndef CAPSR_SYNTH_ID
#error "CAPSR_SYNTH_ID must be defined (1..99)"
#endif
#ifndef CAPSR_SYNTH_TAG
#error "CAPSR_SYNTH_TAG must be defined (two-digit id string)"
#endif

#define SYNTH_HEADER_SIZE (16u + 8u * (CAPSR_SYNTH_ID % 3u))

static const char *synth_behaviour(void) {
    return "capsr-rt s" CAPSR_SYNTH_TAG ": synthetic shim over the shared core";
}

static uint64_t synth_object_header_size(void) { return SYNTH_HEADER_SIZE; }

static uint64_t synth_run_workload(uint64_t seed) {
    struct capsr_ctx ctx;
    if (!shim_make_ctx(&ctx))
        return 0;
    struct core_params p;
    p.mix_variant = CAPSR_SYNTH_ID & 1u;
    p.header_size = SYNTH_HEADER_SIZE;
    p.payload_size = 32u + 8u * (CAPSR_SYNTH_ID % 4u);
    p.object_count = 32u + CAPSR_SYNTH_ID;
    p.bulk_rounds = 1u + CAPSR_SYNTH_ID % 3u;
    p.version = 100u + CAPSR_SYNTH_ID;
    return core_call_workload(&ctx, &p, seed);
}

static const struct capsr_shim_table synth_table = {
    .magic = CAPSR_SHIM_MAGIC,
    .version = 100u + CAPSR_SYNTH_ID,
    .layout_id = 100u + CAPSR_SYNTH_ID,
    .epoch = 1u,
    .core_abi = CAPSR_CORE_ABI,
    .nfuncs = 3,
    .behaviour = synth_behaviour,
    .object_header_size = synth_object_header_size,
    .run_workload = synth_run_workload,
    .feature = 0,
};

CAPSR_EXPORT const struct capsr_shim_table *capsr_entry(const struct capsr_host_api *host) {
    if (!shim_accept_host(host))
        return 0;
    return &synth_table;
}
