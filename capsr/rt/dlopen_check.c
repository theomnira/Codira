/*
 * Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Plain-dlopen oracle: loads a CAPSR image with the system dynamic linker, calls capsr_entry and prints the observable behaviour as one JSON line.
 *
 * Usage: dlopen_check IMAGE.so [SEED]
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#include "core.h"

static void *host_alloc(void *user, uint64_t size) {
    (void)user;
    return calloc(1, (size_t)size);
}

static void host_log(void *user, uint64_t event, uint64_t value) {
    (void)user;
    (void)event;
    (void)value;
}

static uint64_t host_ticks(void *user) {
    (void)user;
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s IMAGE.so [SEED]\n", argv[0]);
        return 2;
    }
    uint64_t seed = argc > 2 ? strtoull(argv[2], NULL, 0) : 1;
    void *h = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!h) {
        fprintf(stderr, "dlopen: %s\n", dlerror());
        return 1;
    }
    capsr_entry_fn entry = (capsr_entry_fn)dlsym(h, "capsr_entry");
    if (!entry) {
        fprintf(stderr, "dlsym: %s\n", dlerror());
        return 1;
    }
    static const struct capsr_host_api api = {
        CAPSR_HOST_ABI, sizeof(struct capsr_host_api), NULL, host_alloc, host_log, host_ticks,
    };
    const struct capsr_shim_table *t = entry(&api);
    if (!t || t->magic != CAPSR_SHIM_MAGIC) {
        fprintf(stderr, "capsr_entry returned no valid table\n");
        return 1;
    }
    uint64_t result = t->run_workload(seed);
    printf("{\"image\":\"%s\",\"version\":%u,\"layout_id\":%u,\"epoch\":%" PRIu64
           ",\"header_size\":%" PRIu64 ",\"behaviour\":\"%s\",\"seed\":%" PRIu64 ",\"result\":%" PRIu64,
           argv[1], t->version, t->layout_id, t->epoch, t->object_header_size(), t->behaviour(), seed, result);
    if (t->feature)
        printf(",\"feature\":%" PRIu64, t->feature(seed));
    printf("}\n");
    return 0;
}
