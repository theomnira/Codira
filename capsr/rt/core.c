/*
 * Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Immutable mock runtime core: the core jump table, a few real functions and a generated bulk of relocation-free text that every runtime version shares byte for byte.
 *
 * Rules for this file (checked by rt/check.sh):
 *  - no globals, no string literals, no .rodata, no libc, no builtins;
 *  - every environment access goes through struct capsr_ctx;
 *  - code is position independent and only references itself, so the
 *    assembled bytes do not depend on where the shim places the core.
 * build.sh renames the object's .text to .capsr_core.text; the linker
 * script puts .capsr_core.cjt first and pads the output section with int3 to
 * a page boundary.
 */
#include "core.h"

#define CORE_FN CAPSR_HIDDEN __attribute__((noinline))

uint64_t core_abi_version(void) CORE_FN;
uint64_t core_mix(const struct capsr_ctx *ctx, uint64_t x, uint64_t variant) CORE_FN;
uint64_t core_checksum(const struct capsr_ctx *ctx, const uint8_t *p, uint64_t n) CORE_FN;
uint64_t core_obj_build(const struct capsr_ctx *ctx, uint64_t count, uint64_t header, uint64_t payload,
                        uint64_t seed) CORE_FN;
uint64_t core_bulk(const struct capsr_ctx *ctx, uint64_t seed, uint64_t rounds) CORE_FN;
uint64_t core_workload(const struct capsr_ctx *ctx, const struct core_params *params, uint64_t seed) CORE_FN;
uint64_t core_feature_fold(const struct capsr_ctx *ctx, uint64_t x, uint64_t k) CORE_FN;
uint64_t core_unassigned_slot(void) CORE_FN;

/*
 * Core jump table. x86_64 encoding: 0xe9 rel32 (jmp), then int3 padding.
 * An ARM64 port uses "b imm26" (4 bytes) + "brk #0" padding, preceded by
 * "bti c" when BTI is enabled; the 16-byte slot size already fits that.
 */
__asm__(".pushsection .capsr_core.cjt,\"ax\",@progbits\n"
        ".balign 4096\n"
        ".macro CAPSR_CJT_SLOT idx, target\n"
        "  .globl capsr_cjt_\\idx\n"
        "  .hidden capsr_cjt_\\idx\n"
        "  .type capsr_cjt_\\idx,@function\n"
        "capsr_cjt_\\idx:\n"
        "  .byte 0xe9\n"
        "  .long \\target - . - 4\n"
        "  .fill 11, 1, 0xcc\n"
        "  .size capsr_cjt_\\idx, 16\n"
        ".endm\n"
        "capsr_cjt_base:\n"
        "CAPSR_CJT_SLOT 0, core_abi_version\n"
        "CAPSR_CJT_SLOT 1, core_mix\n"
        "CAPSR_CJT_SLOT 2, core_checksum\n"
        "CAPSR_CJT_SLOT 3, core_obj_build\n"
        "CAPSR_CJT_SLOT 4, core_bulk\n"
        "CAPSR_CJT_SLOT 5, core_workload\n"
        "CAPSR_CJT_SLOT 6, core_feature_fold\n"
        /* Slots 7..63 are reserved: they exist so later additions never move code. */
        ".rept 57\n"
        "  .byte 0xe9\n"
        "  .long core_unassigned_slot - . - 4\n"
        "  .fill 11, 1, 0xcc\n"
        ".endr\n"
        ".purgem CAPSR_CJT_SLOT\n"
        ".popsection\n");

uint64_t core_abi_version(void) { return CAPSR_CORE_ABI; }

uint64_t core_unassigned_slot(void) { return ~(uint64_t)0; }

static inline uint64_t rotl64(uint64_t x, unsigned r) { return (x << (r & 63u)) | (x >> ((64u - r) & 63u)); }

static inline uint64_t mix_xorshift_multiply(uint64_t x) {
    x ^= x >> 30;
    x *= 0xbf58476d1ce4e5b9ull;
    x ^= x >> 27;
    x *= 0x94d049bb133111ebull;
    x ^= x >> 31;
    return x;
}

static inline uint64_t mix_rotate_add_xor(uint64_t x) {
    x = rotl64(x, 13) + 0x6a09e667f3bcc909ull;
    x ^= rotl64(x, 41) + 0xbb67ae8584caa73bull;
    x = rotl64(x, 7) ^ (x >> 17);
    x += 0x3c6ef372fe94f82bull;
    x ^= rotl64(x, 29);
    return x;
}

uint64_t core_mix(const struct capsr_ctx *ctx, uint64_t x, uint64_t variant) {
    (void)ctx;
    if (variant == 0)
        return mix_xorshift_multiply(x);
    return mix_rotate_add_xor(x);
}

uint64_t core_checksum(const struct capsr_ctx *ctx, const uint8_t *p, uint64_t n) {
    (void)ctx;
    uint64_t h = 0xcbf29ce484222325ull;
    for (uint64_t i = 0; i < n; i++) {
        h ^= p[i];
        h *= 0x100000001b3ull;
    }
    return h;
}

uint64_t core_obj_build(const struct capsr_ctx *ctx, uint64_t count, uint64_t header, uint64_t payload,
                        uint64_t seed) {
    if (header < 16 || header > 64 || (header & 7u) || (payload & 7u) || payload > 4096 || count == 0 ||
        count > 4096)
        return 0;
    uint64_t stride = header + payload;
    uint8_t *base = (uint8_t *)ctx->alloc(ctx->user, stride * count);
    if (!base) {
        ctx->log(ctx->user, CAPSR_EV_ALLOC_FAILED, stride * count);
        return 0;
    }
    uint64_t h = seed;
    for (uint64_t i = 0; i < count; i++) {
        uint64_t *hdr = (uint64_t *)(base + i * stride);
        hdr[0] = 0x4f424a43ull ^ (i << 32);
        hdr[1] = stride;
        for (uint64_t w = 2; w < header / 8; w++)
            hdr[w] = h ^ (w * 0x9e3779b97f4a7c15ull);
        uint8_t *pl = base + i * stride + header;
        for (uint64_t j = 0; j < payload; j++)
            pl[j] = (uint8_t)((h >> ((j & 7u) * 8u)) ^ j);
        h = mix_xorshift_multiply(h + i);
    }
    ctx->log(ctx->user, CAPSR_EV_OBJECTS, count);
    return core_checksum(ctx, base, stride * count) ^ h;
}

/*
 * Generated bulk: 256 distinct relocation-free functions of ~20 multiply/xor
 * rounds each. Their only purpose is to make the core large (well over
 * 128 KiB) so page sharing is measurable, while still being executed by every
 * workload so the shared pages are actually used.
 */
#define BULK_ROUND(K, k)                                                                                    \
    x ^= x >> (((K) + (k)) % 29u + 3u);                                                                     \
    x *= ((0x9e3779b97f4a7c15ull ^ ((uint64_t)(K) * 0x100000001b3ull + (uint64_t)(k))) | 1ull);             \
    x += ((uint64_t)(K) << 32) ^ ((uint64_t)(k) * 0xd6e8feb86659fd93ull);

#define BULK_ROUNDS(K)                                                                                      \
    BULK_ROUND(K, 0) BULK_ROUND(K, 1) BULK_ROUND(K, 2) BULK_ROUND(K, 3) BULK_ROUND(K, 4) BULK_ROUND(K, 5)  \
    BULK_ROUND(K, 6) BULK_ROUND(K, 7) BULK_ROUND(K, 8) BULK_ROUND(K, 9) BULK_ROUND(K, 10)                  \
    BULK_ROUND(K, 11) BULK_ROUND(K, 12) BULK_ROUND(K, 13) BULK_ROUND(K, 14) BULK_ROUND(K, 15)              \
    BULK_ROUND(K, 16) BULK_ROUND(K, 17) BULK_ROUND(K, 18) BULK_ROUND(K, 19)

#define BULK_FN(p, q)                                                                                       \
    uint64_t core_bulk_##p##q(uint64_t x) CORE_FN;                                                          \
    uint64_t core_bulk_##p##q(uint64_t x) {                                                                 \
        BULK_ROUNDS(0x##p##q)                                                                               \
        return x;                                                                                           \
    }

#define BULK_ROW(p)                                                                                         \
    BULK_FN(p, 0) BULK_FN(p, 1) BULK_FN(p, 2) BULK_FN(p, 3) BULK_FN(p, 4) BULK_FN(p, 5) BULK_FN(p, 6)      \
    BULK_FN(p, 7) BULK_FN(p, 8) BULK_FN(p, 9) BULK_FN(p, a) BULK_FN(p, b) BULK_FN(p, c) BULK_FN(p, d)      \
    BULK_FN(p, e) BULK_FN(p, f)

BULK_ROW(0)
BULK_ROW(1)
BULK_ROW(2)
BULK_ROW(3)
BULK_ROW(4)
BULK_ROW(5)
BULK_ROW(6)
BULK_ROW(7)
BULK_ROW(8)
BULK_ROW(9)
BULK_ROW(a)
BULK_ROW(b)
BULK_ROW(c)
BULK_ROW(d)
BULK_ROW(e)
BULK_ROW(f)

#define BULK_CALL(p, q) x = core_bulk_##p##q(x ^ r);
#define BULK_CALL_ROW(p)                                                                                    \
    BULK_CALL(p, 0) BULK_CALL(p, 1) BULK_CALL(p, 2) BULK_CALL(p, 3) BULK_CALL(p, 4) BULK_CALL(p, 5)        \
    BULK_CALL(p, 6) BULK_CALL(p, 7) BULK_CALL(p, 8) BULK_CALL(p, 9) BULK_CALL(p, a) BULK_CALL(p, b)        \
    BULK_CALL(p, c) BULK_CALL(p, d) BULK_CALL(p, e) BULK_CALL(p, f)

uint64_t core_bulk(const struct capsr_ctx *ctx, uint64_t seed, uint64_t rounds) {
    (void)ctx;
    uint64_t x = seed;
    for (uint64_t r = 0; r < rounds; r++) {
        BULK_CALL_ROW(0)
        BULK_CALL_ROW(1)
        BULK_CALL_ROW(2)
        BULK_CALL_ROW(3)
        BULK_CALL_ROW(4)
        BULK_CALL_ROW(5)
        BULK_CALL_ROW(6)
        BULK_CALL_ROW(7)
        BULK_CALL_ROW(8)
        BULK_CALL_ROW(9)
        BULK_CALL_ROW(a)
        BULK_CALL_ROW(b)
        BULK_CALL_ROW(c)
        BULK_CALL_ROW(d)
        BULK_CALL_ROW(e)
        BULK_CALL_ROW(f)
    }
    return x;
}

uint64_t core_feature_fold(const struct capsr_ctx *ctx, uint64_t x, uint64_t k) {
    (void)ctx;
    uint64_t acc = x ^ (k << 56);
    for (uint64_t i = 0; i < (k & 63u) + 1u; i++)
        acc = mix_rotate_add_xor(acc + i) ^ mix_xorshift_multiply(acc - i);
    return acc;
}

uint64_t core_workload(const struct capsr_ctx *ctx, const struct core_params *params, uint64_t seed) {
    uint64_t t0 = ctx->ticks(ctx->user);
    ctx->log(ctx->user, CAPSR_EV_WORKLOAD_BEGIN, params->version);
    uint64_t h = core_mix(ctx, seed ^ (params->version << 48), params->mix_variant);
    h ^= core_obj_build(ctx, params->object_count, params->header_size, params->payload_size, h);
    h = core_bulk(ctx, h, params->bulk_rounds);
    h = core_mix(ctx, h ^ (params->header_size << 8) ^ params->version, params->mix_variant);
    ctx->log(ctx->user, CAPSR_EV_WORKLOAD_END, ctx->ticks(ctx->user) - t0);
    return h;
}
