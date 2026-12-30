//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - The collected heap of a WebAssembly program: allocation, and a precise
//!   mark-and-sweep collector.
//!
//! # Memory
//!
//! Memory is handed out in blocks of 64 KiB (one WebAssembly page). A block
//! holds slots of one size, or is the first of a run that holds one large
//! slot. A slot is
//!
//! ```text
//! 0  descriptor   what the slot holds; 0 when it is free
//! 4  data         the address of the object's data: the word a reference
//!                 points at
//! 8  …            the data, aligned to 16 bytes
//! ```
//!
//! so a reference (the address of a word that holds the data's address, as
//! everywhere in Codira) is the address of the slot plus 4. An array that
//! has grown keeps its slot and points at a slot of its own for its elements.
//!
//! # Collection
//!
//! A collection starts only inside a call that allocates, before it
//! allocates. The roots are the frame records the compiler links into
//! `codira_gc_chain` (every live reference of every active Codira function;
//! see `codira_codegen::gc_roots`), one such chain per suspended call, the
//! compiler's lazily initialised constants, and the references the host
//! holds. Words found there may point into the middle of an object, or not
//! be references at all, and are looked up in the block table; words in
//! objects are followed only where the object's descriptor says a reference
//! is.
//!
//! Sweeping is done as allocation needs free slots, so a pause is only as
//! long as marking.

use core::ptr::{addr_of, addr_of_mut, null_mut};

use crate::{fail, Words};

pub(crate) const BLOCK: usize = 1 << 16;

/// What an object holds, as the compiler describes it.
#[repr(C)]
pub(crate) struct Descriptor {
    /// See the constants below.
    kind: u32,
    /// The size of the data, or of one array element.
    size: u32,
    /// Where an array's elements start; of a foreign object, its handle.
    data: u32,
    /// How many references the data, or one element, holds; their offsets
    /// follow.
    count: u32,
    offsets: [u32; 0],
}

const OBJECT: u32 = 0;
const ARRAY: u32 = 1;
/// The elements of an array that has grown.
const ELEMENTS: u32 = 2;
/// An object that stands for a JavaScript value; `data` is the offset of the
/// value's handle in it.
const FOREIGN: u32 = 3;

static ELEMENTS_DESCRIPTOR: Descriptor = Descriptor {
    kind: ELEMENTS,
    size: 0,
    data: 0,
    count: 0,
    offsets: [],
};

/// The header of an array's data.
#[repr(C)]
pub(crate) struct ArrayHeader {
    pub(crate) length: usize,
    pub(crate) capacity: usize,
}

/// A reference to an array.
pub(crate) type Array = *const *mut ArrayHeader;

/// A frame record (see `codira_codegen::gc_roots`).
#[repr(C)]
struct Record {
    previous: *const Record,
    _pad: u32,
    /// `0xC0DA << 48 | regions << 24 | words`.
    header: u64,
    _lo: u64,
    _hi: u64,
}

/// The frame records of the running call, innermost first.
#[no_mangle]
static mut codira_gc_chain: *const Record = core::ptr::null();

/// The lowest address the stack pointer may reach; plus 1 while the running
/// call may wait for its host (it runs on a stack of its own, and nothing
/// between it and the host runs on another).
#[no_mangle]
static mut codira_stack_limit: usize = 0;

/// A call that waits for its host: lives on that call's own stack.
#[repr(C)]
struct Suspended {
    next: *mut Suspended,
    previous: *mut Suspended,
    chain: *const Record,
    limit: usize,
}

static mut SUSPENDED: *mut Suspended = null_mut();

extern "C" {
    /// The compiler's lazily initialised constants: a count, then an address
    /// and a size each.
    static codira_constants: u32;
}

/// The references the host holds, by handle; a free entry holds the next
/// free handle, shifted left, plus 1.
static mut HELD: Words = Words::new();
static mut FREE_HELD: u32 = 0;

// The block table: for each block, 0 when it is not ours, else the address
// of the first block of its run, plus what that is.
const FREE_BLOCK: u32 = 1;
const SMALL: u32 = 2;
const LARGE: u32 = 3;
const RAW: u32 = 4;
const KIND: u32 = 7;
static mut BLOCKS: [u32; 1 << 16] = [0; 1 << 16];
/// The blocks that are or were in use: `[LOWEST, HIGHEST)`.
static mut LOWEST: usize = 1 << 16;
static mut HIGHEST: usize = 0;
/// No free block lies below this index.
static mut FIRST_FREE: usize = 0;

/// The start of a block of small slots.
#[repr(C)]
struct Small {
    /// The next block of its size.
    next: *mut Small,
    size: u32,
    count: u32,
    swept: u32,
    class: u32,
    marks: [u32; 128],
}

/// The first slot of a small block: 8 past a multiple of 16, so that data is
/// aligned to 16.
const FIRST_SLOT: usize = (core::mem::size_of::<Small>() + 15) / 16 * 16 + 8;

/// The start of a run that holds one large slot.
#[repr(C)]
struct Large {
    blocks: usize,
    marked: u32,
    bytes: usize,
}

const LARGE_SLOT: usize = 24;

const CLASSES: usize = 40;
/// The largest size that has a class.
const LARGEST_SMALL: usize = 8192;

struct Class {
    free: *mut u32,
    /// Slots of a new block that were never used: `[bump, end)`.
    bump: usize,
    end: usize,
    blocks: *mut Small,
    /// Where sweeping goes on.
    sweep: *mut Small,
}

static mut HEAP: [Class; CLASSES] = [const {
    Class {
        free: null_mut(),
        bump: 0,
        end: 0,
        blocks: null_mut(),
        sweep: null_mut(),
    }
}; CLASSES];

/// Bytes allocated since the last collection, and how many start the next.
static mut ALLOCATED: usize = 0;
static mut LIMIT: usize = MINIMUM;

/// Whether every allocation collects first and freed memory is overwritten
/// (see `codira_stress`).
static mut STRESS: bool = false;
const MINIMUM: usize = 1 << 20;
/// Bytes that survived the last collection.
static mut LIVE: usize = 0;
static mut COLLECTIONS: u32 = 0;
/// While this is not 0 the host holds references no root shows.
static mut PAUSED: u32 = 0;

static mut GRAY: Words = Words::new();

/// The class of a slot of `size` bytes and the size of its slots.
fn class_of(size: usize) -> (usize, usize) {
    if size <= 128 {
        let class = size.div_ceil(16).max(1);
        return (class - 1, class * 16);
    }
    // Four sizes to each doubling.
    let top = usize::BITS as usize - 1 - (size - 1).leading_zeros() as usize;
    let step = 1 << (top - 2);
    let quarter = (size - (1 << top)).div_ceil(step);
    (8 + (top - 7) * 4 + quarter - 1, (1 << top) + quarter * step)
}

/// A run of `count` blocks, whose content is unspecified.
pub(crate) unsafe fn take_blocks(count: usize) -> *mut u8 {
    let first = find_blocks(count);
    let address = first << 16;
    for index in first..first + count {
        BLOCKS[index] = address as u32 | RAW;
    }
    address as *mut u8
}

unsafe fn find_blocks(count: usize) -> usize {
    let mut run = 0;
    let mut seen_free = false;
    let mut index = FIRST_FREE;
    while index < HIGHEST {
        if BLOCKS[index] & KIND == FREE_BLOCK {
            if !seen_free {
                seen_free = true;
                FIRST_FREE = index;
            }
            run += 1;
            if run == count {
                return index + 1 - count;
            }
        } else {
            run = 0;
        }
        index += 1;
    }
    // Memory grows a little ahead of what is needed, by an eighth of what
    // there is: growing costs a call to the engine.
    let ahead = (HIGHEST.saturating_sub(LOWEST) / 8).min(256);
    let mut first = core::arch::wasm32::memory_grow(0, count + ahead);
    let mut got = count + ahead;
    if first == usize::MAX {
        first = core::arch::wasm32::memory_grow(0, count);
        got = count;
    }
    if first == usize::MAX {
        fail("out of memory: the page's memory cannot grow any further")
    }
    LOWEST = LOWEST.min(first);
    for index in first..first + got {
        BLOCKS[index] = (index << 16) as u32 | FREE_BLOCK;
    }
    HIGHEST = HIGHEST.max(first + got);
    first
}

/// Gives back the run that starts at `address`.
pub(crate) unsafe fn give_blocks(address: *mut u8) {
    let first = address as usize >> 16;
    let mut index = first;
    while index < HIGHEST && BLOCKS[index] & !KIND == address as u32 && BLOCKS[index] & KIND != FREE_BLOCK
    {
        BLOCKS[index] = (index << 16) as u32 | FREE_BLOCK;
        index += 1;
    }
    FIRST_FREE = FIRST_FREE.min(first);
}

/// The slot `size` bytes of data live in, all zero but its data pointer.
unsafe fn allocate(descriptor: *const Descriptor, size: usize) -> *mut u32 {
    let whole = size + 8;
    ALLOCATED += whole;
    let slot = if whole > LARGEST_SMALL {
        large_slot(whole)
    } else {
        let (class, slot_size) = class_of(whole);
        let heap = &mut *addr_of_mut!(HEAP[class]);
        let slot = if heap.free.is_null() {
            small_slot(heap, class, slot_size)
        } else {
            let slot = heap.free;
            heap.free = *slot.add(1) as *mut u32;
            slot
        };
        // Whole 8-byte words: short, so not a call to the engine's fill.
        let mut at = slot.cast::<u64>().add(1);
        let end = slot.cast::<u8>().add(slot_size).cast::<u64>();
        if slot_size > 256 {
            core::ptr::write_bytes(at.cast::<u8>(), 0, slot_size - 8);
        } else {
            while at < end {
                at.write(0);
                at = at.add(1);
            }
        }
        slot
    };
    slot.write(descriptor as u32);
    slot.add(1).write(slot.add(2) as u32);
    slot
}

#[cold]
#[inline(never)]
unsafe fn large_slot(whole: usize) -> *mut u32 {
    let blocks = (whole + LARGE_SLOT).div_ceil(BLOCK);
    let base = take_blocks(blocks);
    core::ptr::write_bytes(base, 0, whole + LARGE_SLOT);
    let first = base as usize >> 16;
    for index in first..first + blocks {
        BLOCKS[index] = base as u32 | LARGE;
    }
    base.cast::<Large>().write(Large {
        blocks,
        marked: 0,
        bytes: whole,
    });
    base.add(LARGE_SLOT).cast()
}

/// A free slot when the free list is empty.
#[inline(never)]
unsafe fn small_slot(heap: &mut Class, class: usize, size: usize) -> *mut u32 {
    while !heap.sweep.is_null() {
        let block = heap.sweep;
        heap.sweep = (*block).next;
        sweep(heap, block);
        if !heap.free.is_null() {
            let slot = heap.free;
            heap.free = *slot.add(1) as *mut u32;
            return slot;
        }
    }
    if heap.bump == heap.end {
        let block = take_blocks(1).cast::<Small>();
        // Free slots must read as free.
        core::ptr::write_bytes(block.cast::<u8>(), 0, BLOCK);
        let count = (BLOCK - FIRST_SLOT) / size;
        (*block).size = size as u32;
        (*block).count = count as u32;
        (*block).swept = 1;
        (*block).class = class as u32;
        (*block).next = heap.blocks;
        heap.blocks = block;
        BLOCKS[block as usize >> 16] = block as u32 | SMALL;
        heap.bump = block as usize + FIRST_SLOT;
        heap.end = heap.bump + count * size;
    }
    let slot = heap.bump as *mut u32;
    heap.bump += size;
    slot
}

/// Frees what the last collection did not mark in `block`.
unsafe fn sweep(heap: &mut Class, block: *mut Small) {
    if (*block).swept != 0 {
        return;
    }
    (*block).swept = 1;
    let size = (*block).size as usize;
    let mut slot = block as usize + FIRST_SLOT;
    for index in 0..(*block).count as usize {
        if (*block).marks[index / 32] >> (index % 32) & 1 == 0 {
            let words = slot as *mut u32;
            release(words);
            if STRESS {
                words.cast::<u8>().write_bytes(0xdd, size);
            }
            words.write(0);
            words.add(1).write(heap.free as u32);
            heap.free = words;
        }
        slot += size;
    }
}

/// Tells the host about a JavaScript value nothing refers to any more.
unsafe fn release(slot: *mut u32) {
    let descriptor = *slot as *const Descriptor;
    if !descriptor.is_null() && (*descriptor).kind == FOREIGN {
        crate::drop(*slot.add(2).byte_add((*descriptor).data as usize));
    }
}

/// The slot the word `pointer` points into, if it does.
unsafe fn slot_of(pointer: usize) -> *mut u32 {
    let entry = BLOCKS[pointer >> 16];
    let base = (entry & !KIND) as usize;
    match entry & KIND {
        SMALL => {
            let block = base as *const Small;
            let offset = pointer.wrapping_sub(base + FIRST_SLOT);
            let index = offset / (*block).size as usize;
            if offset < BLOCK && index < (*block).count as usize {
                let slot = (base + FIRST_SLOT + index * (*block).size as usize) as *mut u32;
                if *slot != 0 {
                    return slot;
                }
            }
            null_mut()
        }
        LARGE => {
            if pointer < base + LARGE_SLOT || pointer > base + LARGE_SLOT + (*(base as *const Large)).bytes
            {
                return null_mut();
            }
            (base + LARGE_SLOT) as *mut u32
        }
        _ => null_mut(),
    }
}

/// Marks `slot`; `true` the first time.
unsafe fn mark(slot: *mut u32) -> bool {
    let entry = BLOCKS[slot as usize >> 16];
    let base = (entry & !KIND) as usize;
    if entry & KIND == LARGE {
        let large = base as *mut Large;
        let first = (*large).marked == 0;
        (*large).marked = 1;
        if first {
            LIVE += (*large).bytes;
        }
        return first;
    }
    let block = base as *mut Small;
    let index = (slot as usize - base - FIRST_SLOT) / (*block).size as usize;
    let word = &mut (*block).marks[index / 32];
    let bit = 1 << (index % 32);
    let first = *word & bit == 0;
    *word |= bit;
    if first {
        LIVE += (*block).size as usize;
    }
    first
}

/// Marks what a word that may be anything refers to.
unsafe fn mark_word(word: usize) {
    let slot = slot_of(word);
    if !slot.is_null() && mark(slot) {
        (*addr_of_mut!(GRAY)).push(slot as u32);
    }
}

/// Marks the object of a reference found in an object.
unsafe fn mark_reference(reference: usize) {
    // A reference to a constant object is not into the heap.
    if reference != 0 && BLOCKS[reference >> 16] & KIND >= SMALL {
        let slot = (reference - 4) as *mut u32;
        if mark(slot) {
            (*addr_of_mut!(GRAY)).push(slot as u32);
        }
    }
}

unsafe fn mark_range(start: usize, bytes: usize) {
    let mut at = start.next_multiple_of(4);
    while at + 4 <= start + bytes {
        mark_word(*(at as *const usize));
        at += 4;
    }
}

unsafe fn mark_chain(mut record: *const Record) {
    while !record.is_null() {
        let header = (*record).header;
        let words = (header & 0xff_ffff) as usize;
        let regions = (header >> 24 & 0xff_ffff) as usize;
        let mut region = record.add(1).cast::<u32>();
        for _ in 0..regions {
            mark_range(*region as usize, *region.add(2) as usize);
            region = region.add(4);
        }
        mark_range(region as usize, words * 8);
        record = (*record).previous;
    }
}

unsafe fn mark_fields(descriptor: *const Descriptor, data: usize) {
    let offsets = addr_of!((*descriptor).offsets).cast::<u32>();
    for index in 0..(*descriptor).count as usize {
        mark_reference(*((data + *offsets.add(index) as usize) as *const usize));
    }
}

/// Follows every reference of the objects marked and not yet looked at.
unsafe fn trace() {
    while let Some(slot) = (*addr_of_mut!(GRAY)).pop() {
        let slot = slot as *mut u32;
        let descriptor = *slot as *const Descriptor;
        let data = *slot.add(1) as usize;
        if (*descriptor).kind == ARRAY {
            let elements = (data - 8) as *mut u32;
            if elements != slot && mark(elements) {
                (*addr_of_mut!(GRAY)).push(elements as u32);
            }
            if (*descriptor).count != 0 {
                let mut element = data + (*descriptor).data as usize;
                for _ in 0..(*(data as *const ArrayHeader)).length {
                    mark_fields(descriptor, element);
                    element += (*descriptor).size as usize;
                }
            }
        } else {
            mark_fields(descriptor, data);
        }
    }
}

#[inline(never)]
unsafe fn collect() {
    COLLECTIONS += 1;
    // Finish the last collection: a dead object that is not freed yet must
    // not be found by a stray word, because what it refers to may be gone.
    for class in &mut *addr_of_mut!(HEAP) {
        let mut block = class.sweep;
        while !block.is_null() {
            sweep(class, block);
            block = (*block).next;
        }
        let mut block = class.blocks;
        while !block.is_null() {
            (*block).marks = [0; 128];
            block = (*block).next;
        }
    }

    LIVE = 0;
    mark_chain(codira_gc_chain);
    let mut call = SUSPENDED;
    while !call.is_null() {
        mark_chain((*call).chain);
        call = (*call).next;
    }
    let constants = addr_of!(codira_constants);
    for index in 0..*constants as usize {
        let cell = constants.add(1 + index * 2);
        mark_range(*cell as usize, *cell.add(1) as usize);
    }
    let held = &mut *addr_of_mut!(HELD);
    for index in 0..held.length {
        let word = *held.at(index);
        if word & 1 == 0 {
            mark_word(word as usize);
        }
    }
    trace();

    // Everything unmarked is garbage: large runs go back now, small slots
    // when they are needed. A block with nothing left in it goes back too.
    let mut index = LOWEST;
    while index < HIGHEST {
        let entry = BLOCKS[index];
        if entry & KIND == LARGE {
            let large = (index << 16) as *mut Large;
            let blocks = (*large).blocks;
            if (*large).marked == 0 {
                let slot = ((index << 16) + LARGE_SLOT) as *mut u32;
                release(slot);
                if STRESS {
                    slot.cast::<u8>().write_bytes(0xdd, (*large).bytes);
                }
                give_blocks(large.cast());
            }
            (*large).marked = 0;
            index += blocks;
        } else {
            index += 1;
        }
    }
    for class in &mut *addr_of_mut!(HEAP) {
        class.free = null_mut();
        class.bump = 0;
        class.end = 0;
        let mut link = addr_of_mut!(class.blocks);
        while !(*link).is_null() {
            let block = *link;
            (*block).swept = 0;
            if (*block).marks.iter().all(|&word| word == 0) {
                // Its free slots go on a list nobody keeps.
                sweep(class, block);
                class.free = null_mut();
                *link = (*block).next;
                give_blocks(block.cast());
            } else {
                link = addr_of_mut!((*block).next);
            }
        }
        class.sweep = class.blocks;
    }
    ALLOCATED = 0;
    LIMIT = if STRESS { 0 } else { LIVE.max(MINIMUM) };
}

/// Collects if it is time to: at the start of every call that allocates,
/// while everything the caller still needs is a root.
#[inline]
unsafe fn safepoint() {
    if ALLOCATED >= LIMIT && PAUSED == 0 {
        collect();
    }
}

#[export_name = "new"]
pub(crate) unsafe extern "C" fn new(descriptor: *const Descriptor, _heap: u32) -> *const u32 {
    safepoint();
    allocate(descriptor, (*descriptor).size as usize).add(1)
}

#[export_name = "new_array"]
pub(crate) unsafe extern "C" fn new_array(
    descriptor: *const Descriptor,
    length: usize,
    _heap: u32,
) -> Array {
    safepoint();
    let slot = allocate(descriptor, array_bytes(descriptor, length));
    let header = slot.add(2).cast::<ArrayHeader>();
    (*header).length = length;
    (*header).capacity = length;
    slot.add(1).cast()
}

unsafe fn array_bytes(descriptor: *const Descriptor, length: usize) -> usize {
    match length
        .checked_mul((*descriptor).size as usize)
        .and_then(|bytes| bytes.checked_add((*descriptor).data as usize + 64))
    {
        Some(bytes) => bytes - 64,
        None => fail("an array would be larger than memory"),
    }
}

#[export_name = "codira.array_grow"]
pub(crate) unsafe extern "C" fn array_grow(array: Array, minimum: usize, _heap: u32) {
    let old = *array;
    if minimum <= (*old).capacity {
        return;
    }
    safepoint();
    let descriptor = *array.cast::<u32>().sub(1) as *const Descriptor;
    let capacity = minimum.max((*old).capacity.saturating_mul(2)).max(4);
    let elements = allocate(&ELEMENTS_DESCRIPTOR, array_bytes(descriptor, capacity)).add(2);
    let used = (*descriptor).data as usize + (*old).length * (*descriptor).size as usize;
    core::ptr::copy_nonoverlapping(old.cast::<u8>(), elements.cast::<u8>(), used);
    let header = elements.cast::<ArrayHeader>();
    (*header).capacity = capacity;
    array.cast_mut().write(header);
}

// What the host calls. It never allocates between reading a reference out of
// memory and holding it.

/// Keeps `object` alive until the host releases the handle this returns.
#[no_mangle]
unsafe extern "C" fn codira_hold(object: u32) -> u32 {
    let held = &mut *addr_of_mut!(HELD);
    if FREE_HELD != 0 {
        let handle = FREE_HELD;
        let entry = held.at(handle as usize - 1);
        FREE_HELD = *entry >> 1;
        *entry = object;
        return handle;
    }
    held.push(object);
    held.length as u32
}

/// The object behind a handle.
#[no_mangle]
unsafe extern "C" fn codira_held(handle: u32) -> u32 {
    *(*addr_of_mut!(HELD)).at(handle as usize - 1)
}

#[no_mangle]
unsafe extern "C" fn codira_release(handle: u32) {
    *(*addr_of_mut!(HELD)).at(handle as usize - 1) = FREE_HELD << 1 | 1;
    FREE_HELD = handle;
}

/// Stops (`1`) and allows (`-1`) collections around the host building
/// arguments or results out of several objects.
#[no_mangle]
unsafe extern "C" fn codira_pause(change: i32) {
    PAUSED = PAUSED.wrapping_add(change as u32);
}

/// Collects now, unless the host is building something. For tests.
#[no_mangle]
unsafe extern "C" fn codira_collect() {
    if PAUSED == 0 {
        collect();
    }
}

/// Makes every allocation collect first, and overwrites what is freed, so
/// that a reference the collector does not know about is noticed. For tests.
#[no_mangle]
unsafe extern "C" fn codira_stress(on: u32) {
    STRESS = on != 0;
    collect();
}

/// Numbers for tests and tools: 0 the bytes that survived the last
/// collection, 1 the bytes allocated since, 2 the collections so far, 3 the
/// objects JavaScript holds.
#[no_mangle]
unsafe extern "C" fn codira_statistic(which: u32) -> usize {
    match which {
        0 => LIVE,
        1 => ALLOCATED,
        3 => {
            let held = &mut *addr_of_mut!(HELD);
            let mut count = 0;
            for index in 0..held.length {
                count += usize::from(*held.at(index) & 1 == 0);
            }
            count
        }
        _ => COLLECTIONS as usize,
    }
}

// Calls that wait. Each runs on a stack of its own.

/// A stack for a call that may wait; returns its lowest address.
#[no_mangle]
unsafe extern "C" fn codira_stack_new() -> usize {
    match STACKS {
        0 => take_blocks(1) as usize,
        stack => {
            STACKS = *(stack as *const usize);
            stack
        }
    }
}

/// Stacks nobody uses, linked through their first words.
static mut STACKS: usize = 0;

#[no_mangle]
unsafe extern "C" fn codira_stack_free(stack: usize) {
    *(stack as *mut usize) = STACKS;
    STACKS = stack;
}

/// Makes `chain` and `limit` the running call's; returns the previous chain.
#[no_mangle]
unsafe extern "C" fn codira_enter(chain: *const Record, limit: usize) -> *const Record {
    let previous = codira_gc_chain;
    codira_gc_chain = chain;
    codira_stack_limit = limit;
    previous
}

#[no_mangle]
unsafe extern "C" fn codira_limit() -> usize {
    codira_stack_limit
}

#[no_mangle]
unsafe extern "C" fn codira_chain() -> *const Record {
    codira_gc_chain
}

/// The running call is about to call the function `name`, which waits.
#[no_mangle]
unsafe extern "C" fn codira_wait_check(name: *const u8, length: usize) {
    if codira_stack_limit & 1 == 0 {
        let mut message = crate::format::Small::new();
        message.put(b"`");
        message.put(&crate::bytes(name, length)[..length.min(100)]);
        message.put(b"` waits, and was reached from a call that cannot wait: mark the exported function `@async`");
        crate::fail_at(message.as_bytes(), core::ptr::null(), 0, 0, 0);
    }
}

/// The running call is about to wait: remember what it needs.
#[no_mangle]
unsafe extern "C" fn codira_wait_begin(call: *mut Suspended) {
    call.write(Suspended {
        next: SUSPENDED,
        previous: null_mut(),
        chain: codira_gc_chain,
        limit: codira_stack_limit,
    });
    if !SUSPENDED.is_null() {
        (*SUSPENDED).previous = call;
    }
    SUSPENDED = call;
    codira_gc_chain = core::ptr::null();
    codira_stack_limit = 0;
}

/// The call goes on.
#[no_mangle]
unsafe extern "C" fn codira_wait_end(call: *mut Suspended) {
    let Suspended {
        next,
        previous,
        chain,
        limit,
    } = call.read();
    if previous.is_null() {
        SUSPENDED = next;
    } else {
        (*previous).next = next;
    }
    if !next.is_null() {
        (*next).previous = previous;
    }
    codira_gc_chain = chain;
    codira_stack_limit = limit;
}
