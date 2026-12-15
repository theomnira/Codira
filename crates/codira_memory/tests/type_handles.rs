//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Handles to cached pointer and array types count as references: taking
//!   one again and dropping it must not let the type data collector free a
//!   type that other handles still hold. (Its own test binary: the type
//!   store is per process, and these counts must not see other tests'.)

use codira_memory::{HasStaticType, StructTypeBuilder, Type};

#[test]
fn cached_pointer_and_array_types_survive_dropped_extra_handles() {
    let foo = StructTypeBuilder::new("HandleFoo")
        .add_field("x", i64::type_info().clone())
        .finish();
    let array = foo.array_type();
    let pointer = foo.pointer_type(true);
    // The fast paths: the cached types again, dropped at once. Each must
    // take a reference and give it back, not just give one back.
    drop(foo.array_type());
    drop(foo.pointer_type(true));
    drop(foo);

    // Only `array` and `pointer` remain, and through them `HandleFoo`:
    // nothing they reach may go.
    let stats = Type::collect_unreferenced_type_data();
    assert_eq!(stats.collected_types, 0, "{stats:?}");
    assert_eq!(array.name(), "[HandleFoo]");
    assert_eq!(
        array.as_array().unwrap().element_type().name(),
        "HandleFoo"
    );
    assert_eq!(pointer.name(), "*mut HandleFoo");

    // Dropped, they go: the counts were balanced, not inflated.
    drop(array);
    drop(pointer);
    let stats = Type::collect_unreferenced_type_data();
    assert_eq!(stats.collected_types, 3, "{stats:?}");
}
