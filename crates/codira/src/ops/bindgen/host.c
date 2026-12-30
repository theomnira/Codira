/* What a Codira library expects of the program that loads it, for a host
 * without the Codira runtime.
 *
 * A library calls everything it does not hold itself through a table of
 * pointers: panics, allocation, printing, `extern "C"` functions. The Codira
 * runtime fills the table when it loads a library; a library opened with
 * `dlopen` alone has null pointers there, and the first panic or allocation
 * is a crash. This fills the table for calls that take and return scalars:
 *
 * - A panic abandons the call: it jumps back to CODIRA_CALL, and the host
 *   reports it as an error of its own. Codira frames own nothing that would
 *   have to be released.
 * - Memory comes from an arena that is emptied when the outermost call of the
 *   thread ends. Nothing a call allocated outlives it, because only scalars
 *   leave it; the values of module-level `let`s are kept for good.
 * - `extern "C"` functions are looked up in the library and in the process.
 * - Whatever else a library asks for (tasks, channels, text formatting)
 *   needs the Codira runtime: a call that gets there ends with an error that
 *   says so.
 */
#include <setjmp.h>
#include <stdlib.h>
#if !defined(_WIN32)
#include <pthread.h>
#endif

#if defined(_MSC_VER)
#define CODIRA_THREAD __declspec(thread)
#define CODIRA_NORETURN __declspec(noreturn)
#define codira_setjmp(b) setjmp(b)
#define codira_longjmp(b) longjmp(b, 1)
#elif defined(_WIN32)
/* Without unwinding: the frames in between have no unwind tables. */
#define CODIRA_THREAD _Thread_local
#define CODIRA_NORETURN __attribute__((noreturn))
#define codira_setjmp(b) __builtin_setjmp((void **)(b))
#define codira_longjmp(b) __builtin_longjmp((void **)(b), 1)
#else
#define CODIRA_THREAD _Thread_local
#define CODIRA_NORETURN __attribute__((noreturn))
#define codira_setjmp(b) _setjmp(b)
#define codira_longjmp(b) _longjmp(b, 1)
#endif

/* The parts of the Codira ABI this reads, as `codira_abi` lays them out. */
typedef union codira_type_id {
    uint8_t tag; /* 0: a type by its id, 1: a pointer, 2: an array */
    struct { uint8_t tag; uint8_t guid[16]; } concrete;
    struct { uint8_t tag; const union codira_type_id *element; } array;
    struct { uint8_t tag; struct { const union codira_type_id *pointee; bool is_mutable; } to; } pointer;
} codira_type_id;
typedef struct { const char *name; const codira_type_id *arguments; codira_type_id result; uint16_t count; } codira_prototype;
typedef struct {
    const char *name;
    uint32_t bits;
    uint8_t alignment;
    struct {
        uint8_t tag;
        struct {
            uint8_t guid[16];
            const char *const *field_names;
            const codira_type_id *field_types;
            const uint16_t *field_offsets;
            uint16_t field_count;
            uint8_t is_value; /* 0: a class, on the heap; 1: a struct */
            const char *const *previous_names;
        } record;
    } data;
} codira_type;
typedef struct {
    struct { const char *path; const void *functions; const codira_type *types; uint32_t function_count, type_count; } module;
    struct { const codira_prototype *prototypes; const void **pointers; uint32_t count; } functions;
    struct { const codira_type_id *ids; const void **handles; const char *const *names; uint32_t count; } types;
    const char *const *dependencies;
    uint32_t dependency_count;
} codira_library;

/* ---- A call ---- */

typedef struct codira_block { struct codira_block *next; size_t size, used, padding; } codira_block;

typedef struct codira_call {
    jmp_buf jump;
    struct codira_call *outer;
} codira_call;

static CODIRA_THREAD codira_call *codira_current;
static CODIRA_THREAD char codira_failure[1024];
static CODIRA_THREAD codira_block *codira_arena;
static CODIRA_THREAD int codira_keeping; /* inside the initializer of a `let` */

static void codira_begin(codira_call *call) {
    call->outer = codira_current;
    codira_current = call;
}
static void codira_end(codira_call *call) {
    codira_current = call->outer;
    if (codira_current != NULL || codira_arena == NULL) return;
    while (codira_arena->next != NULL) {
        codira_block *next = codira_arena->next;
        free(codira_arena);
        codira_arena = next;
    }
    codira_arena->used = 0;
}

/* Runs `statement`, which calls into a Codira library; `failed` runs instead
 * of the rest of it if the call ends with a panic, with the reason in
 * `codira_failure`. */
#define CODIRA_CALL(statement, failed)          \
    do {                                        \
        codira_call codira_this;                \
        codira_begin(&codira_this);             \
        if (codira_setjmp(codira_this.jump)) {  \
            codira_end(&codira_this);           \
            failed;                             \
        } else {                                \
            statement;                          \
            codira_end(&codira_this);           \
        }                                       \
    } while (0)

static void codira_abandon_lets(void);

CODIRA_NORETURN static void codira_stop(void) {
    if (codira_current == NULL) {
        fprintf(stderr, "%s\n", codira_failure);
        abort();
    }
    codira_abandon_lets();
    codira_longjmp(codira_current->jump);
}

static void codira_do_panic(const uint8_t *message, size_t length, const uint8_t *file, size_t file_length, uint32_t line, uint32_t column) {
    if (length > 700) length = 700;
    if (file_length > 200) file_length = 200;
    snprintf(codira_failure, sizeof codira_failure, "%.*s (%.*s:%u:%u)", (int)length, (const char *)message, (int)file_length, (const char *)file, (unsigned)line, (unsigned)column);
    codira_stop();
}
static void codira_do_panic_index(uint64_t index, uint8_t is_signed, uint64_t length, const uint8_t *file, size_t file_length, uint32_t line, uint32_t column) {
    char message[128];
    int n = is_signed ? snprintf(message, sizeof message, "index out of bounds: the length is %llu but the index is %lld", (unsigned long long)length, (long long)index)
                      : snprintf(message, sizeof message, "index out of bounds: the length is %llu but the index is %llu", (unsigned long long)length, (unsigned long long)index);
    codira_do_panic((const uint8_t *)message, (size_t)n, file, file_length, line, column);
}

/* ---- Memory ---- */

/* What a type handle of the library points to: the size of a value of the
 * type, and for an array the distance between two elements. */
typedef struct { size_t size, stride; bool known; } codira_layout;
/* An object, as compiled code sees it: a pointer to a pointer to the data. */
typedef struct { void *data; size_t stride; } codira_object;
typedef struct { size_t length, capacity; } codira_array;

static void *codira_allocate(size_t size) {
    void *memory = NULL;
    if (size <= SIZE_MAX / 2) {
        size = (size + 15) & ~(size_t)15;
        if (codira_keeping > 0) {
            memory = calloc(1, size + 16); /* kept for good */
        } else {
            if (codira_arena == NULL || codira_arena->size - codira_arena->used < size) {
                size_t block = size > 65536 - sizeof(codira_block) ? size : 65536 - sizeof(codira_block);
                codira_block *fresh = malloc(sizeof(codira_block) + block);
                if (fresh != NULL) {
                    fresh->next = codira_arena;
                    fresh->size = block;
                    fresh->used = 0;
                    codira_arena = fresh;
                }
            }
            if (codira_arena != NULL && codira_arena->size - codira_arena->used >= size) {
                memory = (char *)(codira_arena + 1) + codira_arena->used;
                codira_arena->used += size;
                memset(memory, 0, size);
            }
        }
    }
    if (memory == NULL) {
        snprintf(codira_failure, sizeof codira_failure, "out of memory: a Codira call asked for %zu bytes more", size);
        codira_stop();
    }
    return memory;
}
static codira_object *codira_object_of(const codira_layout *type, size_t size) {
    if (type == NULL || !type->known) {
        snprintf(codira_failure, sizeof codira_failure, "this function allocates a type only the Codira runtime knows");
        codira_stop();
    }
    codira_object *object = codira_allocate(sizeof *object + size);
    object->data = object + 1;
    object->stride = type->stride;
    return object;
}
static void *codira_do_new(const codira_layout *type, void *heap) {
    (void)heap;
    return codira_object_of(type, type == NULL ? 0 : type->size);
}
static size_t codira_array_size(size_t stride, size_t capacity) {
    if (stride != 0 && capacity > SIZE_MAX / 4 / stride) return SIZE_MAX / 2 - 64; /* refused by codira_allocate */
    return sizeof(codira_array) + stride * capacity;
}
static void *codira_do_new_array(const codira_layout *type, size_t length, void *heap) {
    (void)heap;
    codira_object *object = codira_object_of(type, codira_array_size(type == NULL ? 0 : type->stride, length));
    codira_array *array = object->data;
    array->length = array->capacity = length;
    return object;
}
static void codira_do_array_grow(codira_object *object, size_t least, void *heap) {
    (void)heap;
    codira_array *old = object->data;
    if (least <= old->capacity) return;
    size_t capacity = old->capacity > SIZE_MAX / 4 ? least : old->capacity * 2;
    if (capacity < least) capacity = least;
    if (capacity < 4) capacity = 4;
    codira_array *grown = codira_allocate(codira_array_size(object->stride, capacity));
    memcpy(grown, old, codira_array_size(object->stride, old->length));
    grown->capacity = capacity;
    object->data = grown;
}

/* ---- Module-level `let`s that are computed when first read ---- */

#if !defined(_WIN32)
/* The value follows 16 bytes: 0 not computed, 2 computed, 3 failed. One lock
 * for all of them: initializers may read each other's `let`s. */
static pthread_mutex_t codira_lets;
static pthread_once_t codira_lets_once = PTHREAD_ONCE_INIT;
static void codira_lets_start(void) {
    pthread_mutexattr_t recursive;
    pthread_mutexattr_init(&recursive);
    pthread_mutexattr_settype(&recursive, PTHREAD_MUTEX_RECURSIVE);
    pthread_mutex_init(&codira_lets, &recursive);
}
static CODIRA_THREAD uint32_t *codira_computing[64];

static uint32_t codira_do_let_enter(uint32_t *cell) {
    if (__atomic_load_n(cell, __ATOMIC_ACQUIRE) == 2) return 0;
    pthread_mutex_lock(&codira_lets);
    const char *why = *cell == 1 ? "a `let` needs its own value to compute it" : *cell == 3 ? "a `let` has no value: computing it failed before" : codira_keeping == 64 ? "`let`s that need each other are nested too deeply" : NULL;
    if (*cell == 2 || why != NULL) {
        pthread_mutex_unlock(&codira_lets);
        if (why == NULL) return 0;
        snprintf(codira_failure, sizeof codira_failure, "%s", why);
        codira_stop();
    }
    *cell = 1;
    codira_computing[codira_keeping++] = cell;
    return 1;
}
static void codira_do_let_done(uint32_t *cell) {
    codira_keeping--;
    __atomic_store_n(cell, 2, __ATOMIC_RELEASE);
    pthread_mutex_unlock(&codira_lets);
}
static void codira_abandon_lets(void) {
    while (codira_keeping > 0) {
        *codira_computing[--codira_keeping] = 3;
        pthread_mutex_unlock(&codira_lets);
    }
}
#else
static void codira_abandon_lets(void) {}
#endif

/* ---- Printing and comparing ---- */

static void codira_do_print_str(const char *text, size_t length) { fwrite(text, 1, length, stdout); fflush(stdout); }
static void codira_do_print_i64(int64_t value) { printf("%lld", (long long)value); fflush(stdout); }
static void codira_do_print_u64(uint64_t value) { printf("%llu", (unsigned long long)value); fflush(stdout); }
static void codira_do_print_bool(uint8_t value) { fputs(value & 1 ? "true" : "false", stdout); fflush(stdout); }
static uint8_t codira_do_str_eq(const void *a, size_t a_length, const void *b, size_t b_length) {
    return a_length == b_length && (a_length == 0 || memcmp(a, b, a_length) == 0);
}

/* ---- Everything else ---- */

/* One function for each missing entry, so that the error can name it. */
#define CODIRA_MISSING 64
static const char *codira_missing[CODIRA_MISSING];
static void codira_lack(int index) {
    snprintf(codira_failure, sizeof codira_failure, "this function uses `%s`, which this program has no definition of%s", codira_missing[index],
             strncmp(codira_missing[index], "codira.", 7) == 0 ? ": it is part of the Codira runtime" : "");
    codira_stop();
}
#define CODIRA_LACK(n) static void codira_lack_##n(void) { codira_lack(n); }
#define CODIRA_8(m, n) m(n##0) m(n##1) m(n##2) m(n##3) m(n##4) m(n##5) m(n##6) m(n##7)
#define CODIRA_64(m) CODIRA_8(m, 0) CODIRA_8(m, 01) CODIRA_8(m, 02) CODIRA_8(m, 03) CODIRA_8(m, 04) CODIRA_8(m, 05) CODIRA_8(m, 06) CODIRA_8(m, 07)
CODIRA_64(CODIRA_LACK)
#define CODIRA_LACK_NAME(n) codira_lack_##n,
static void (*const codira_lacks[CODIRA_MISSING])(void) = {CODIRA_64(CODIRA_LACK_NAME)};

static const struct { const char *name; void (*function)(void); } codira_provided[] = {
#define CODIRA_PROVIDES(name, function) {name, (void (*)(void))function}
    CODIRA_PROVIDES("codira.panic", codira_do_panic),
    CODIRA_PROVIDES("codira.panic_index_out_of_bounds", codira_do_panic_index),
    CODIRA_PROVIDES("new", codira_do_new),
    CODIRA_PROVIDES("new_array", codira_do_new_array),
    CODIRA_PROVIDES("codira.array_grow", codira_do_array_grow),
#if !defined(_WIN32)
    CODIRA_PROVIDES("codira.lazy_enter", codira_do_let_enter),
    CODIRA_PROVIDES("codira.lazy_done", codira_do_let_done),
#endif
    CODIRA_PROVIDES("codira.print_str", codira_do_print_str),
    CODIRA_PROVIDES("codira.print_i64", codira_do_print_i64),
    CODIRA_PROVIDES("codira.print_u64", codira_do_print_u64),
    CODIRA_PROVIDES("codira.print_bool", codira_do_print_bool),
    CODIRA_PROVIDES("codira.str_eq", codira_do_str_eq),
};

/* The layout of a type: what a variable of it takes (`size` for the object
 * `new` makes, `stride` for one element of an array of it). */
static codira_layout codira_layout_of(const codira_library *library, const codira_type_id *id) {
    codira_layout out = {0, 0, true};
    if (id->tag != 0) {
        out.size = out.stride = sizeof(void *);
        return out;
    }
    for (size_t i = 0; i < sizeof codira_primitives / sizeof *codira_primitives; i++) {
        if (memcmp(codira_primitives[i].guid, id->concrete.guid, 16) == 0) {
            out.size = out.stride = codira_primitives[i].size;
            return out;
        }
    }
    for (uint32_t i = 0; i < library->module.type_count; i++) {
        const codira_type *type = &library->module.types[i];
        if (memcmp(type->data.record.guid, id->concrete.guid, 16) != 0) continue;
        size_t align = type->alignment == 0 ? 1 : type->alignment;
        out.size = ((size_t)type->bits + 7) / 8;
        out.stride = type->data.record.is_value ? (out.size + align - 1) / align * align : sizeof(void *);
        out.known = align <= 16;
        return out;
    }
    out.known = false;
    return out;
}

static void *codira_symbol(void *library, const char *name) {
#if defined(_WIN32)
    return (void *)(uintptr_t)GetProcAddress((HMODULE)library, name);
#else
    return dlsym(library, name);
#endif
}

/* Fills the tables of `library`, once for each library, on one thread. Whether a call into it
 * can need CODIRA_CALL. False with a reason in `codira_failure` if the
 * library cannot be used. */
static bool codira_attach(void *handle, bool *guarded) {
    *guarded = false;
    uint32_t (*version)(void) = (uint32_t (*)(void))(uintptr_t)codira_symbol(handle, "get_version");
    codira_library (*info)(void) = (codira_library (*)(void))(uintptr_t)codira_symbol(handle, "get_info");
    if (version == NULL || info == NULL) {
        snprintf(codira_failure, sizeof codira_failure, "it is not a Codira library");
        return false;
    }
    if (version() != CODIRA_ABI_VERSION) {
        snprintf(codira_failure, sizeof codira_failure, "it was built by another version of Codira than this host");
        return false;
    }
    codira_library library = info();
    int missing = 0;
#if !defined(_WIN32)
    pthread_once(&codira_lets_once, codira_lets_start);
#endif
    for (uint32_t i = 0; i < library.types.count; i++) {
        codira_layout *layout = malloc(sizeof *layout);
        if (layout == NULL) return false;
        const codira_type_id *id = &library.types.ids[i];
        *layout = codira_layout_of(&library, id);
        if (id->tag == 2) *layout = codira_layout_of(&library, id->array.element);
        library.types.handles[i] = layout;
    }
    for (uint32_t i = 0; i < library.functions.count; i++) {
        const char *name = library.functions.prototypes[i].name;
        const void **slot = &library.functions.pointers[i];
        if (strncmp(name, "codira.fn_code:", 15) == 0) continue; /* the library's own code */
        if (*slot != NULL) {
            /* The table is one for the whole process, and a panic must come
             * back to the host that made the call. */
            snprintf(codira_failure, sizeof codira_failure, "something else in this process has loaded the same file: give each addon a copy of its own");
            return false;
        }
        *guarded = true;
        for (size_t p = 0; p < sizeof codira_provided / sizeof *codira_provided; p++)
            if (strcmp(name, codira_provided[p].name) == 0) *slot = (const void *)(uintptr_t)codira_provided[p].function;
        if (strncmp(name, "codira.lazy:", 12) == 0) {
            /* <hash>|<size>|<key>: 16 bytes of state, then the value. */
            const char *size = strchr(name, '|');
            *slot = calloc(1, 32 + (size == NULL ? 0 : strtoul(size + 1, NULL, 10)));
            if (*slot == NULL) return false;
        } else if (strncmp(name, "codira.fn_cell:", 15) == 0) {
            /* A function used as a value: the slot points to a word that
             * holds its code, which the same library offers. */
            for (uint32_t j = 0; j < library.functions.count; j++) {
                const char *offer = library.functions.prototypes[j].name;
                if (strncmp(offer, "codira.fn_code:", 15) == 0 && strcmp(offer + 15, name + 15) == 0) *slot = &library.functions.pointers[j];
            }
        } else if (*slot == NULL && strncmp(name, "codira.", 7) != 0) {
            *slot = codira_symbol(handle, name);
#if !defined(_WIN32)
            if (*slot == NULL) *slot = dlsym(RTLD_DEFAULT, name);
#endif
        }
        if (*slot == NULL) {
            int index = missing < CODIRA_MISSING - 1 ? missing++ : CODIRA_MISSING - 1;
            codira_missing[index] = name;
            *slot = (const void *)(uintptr_t)codira_lacks[index];
        }
    }
    return true;
}
