//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
mod alloc;
mod faults;
mod heap;
mod minor;
mod parallel_mark;
mod snapshot;
mod structs;
#[macro_use]
mod util;
