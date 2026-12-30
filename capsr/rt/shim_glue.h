/*
 * Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Glue shared by every versioned shim: validates the host API, keeps it in the shim's private .bss and builds the core context vtable on the stack.
 */
#ifndef CAPSR_SHIM_GLUE_H
#define CAPSR_SHIM_GLUE_H

#include "core.h"

/* Private, writable shim state (.bss). Never shared between processes. */
static const struct capsr_host_api *g_host;

static int shim_make_ctx(struct capsr_ctx *ctx) {
    const struct capsr_host_api *h = g_host;
    if (!h)
        return 0;
    ctx->user = h->user;
    ctx->alloc = h->alloc;
    ctx->log = h->log;
    ctx->ticks = h->ticks;
    return 1;
}

static int shim_accept_host(const struct capsr_host_api *host) {
    if (!host || host->abi != CAPSR_HOST_ABI || host->size < sizeof(struct capsr_host_api) || !host->alloc ||
        !host->log || !host->ticks)
        return 0;
    if (core_call_abi_version() != CAPSR_CORE_ABI)
        return 0;
    g_host = host;
    return 1;
}

#endif
