//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - What a standalone Codira executable needs to run, and nothing else: the
//!   payload format of `codira build --exe` ([`exe`]) and the heap policy of
//!   the runtime it starts ([`heap`]).
//! - A crate of its own so that the launcher links the runtime and not the
//!   compiler: inside the `codira` library it pulled all of LLVM into every
//!   executable.

pub mod exe;
pub mod heap;
