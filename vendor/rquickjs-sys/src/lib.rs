#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(clippy::unreadable_literal)]
#![allow(clippy::missing_safety_doc)]
#![allow(clippy::upper_case_acronyms)]
#![allow(clippy::uninlined_format_args)]
#![no_std]

use ::core::ptr;

/// Common error message for converting between C `size_t` and Rust `usize`;
pub const SIZE_T_ERROR: &str =
    "conversion between C type 'size_t' and Rust type 'usize' overflowed.";

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

#[cfg(not(feature = "bindgen"))]
include!(concat!("bindings/", bindings_env!("TARGET"), ".rs"));

#[cfg(target_pointer_width = "64")]
include!("inlines/ptr_64.rs");

#[cfg(target_pointer_width = "32")]
include!("inlines/ptr_32_nan_boxing.rs");

include!("inlines/common.rs");

// Local serialized-bytecode extension, also declared in quickjs.h.
pub const JS_WRITE_OBJ_ATOM_INDEX: u32 = 1 << 6;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct JSHostProperty {
    pub atom: JSAtom,
    pub value: JSValue,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct JSHostObservation {
    pub atom: JSAtom,
    pub ordinal: u32,
    pub value: JSValue,
}

// Shared by bundled and generated bindings; blocklisted in build.rs.
unsafe extern "C" {
    pub fn JS_NewHostLazyContainer(
        ctx: *mut JSContext,
        array: bool,
        count: usize,
        loader: JSValue,
    ) -> JSValue;
    pub fn JS_NewHostObjectFrom(
        ctx: *mut JSContext,
        count: ::core::ffi::c_int,
        props: *const JSHostProperty,
    ) -> JSValue;
    pub fn JS_DefineHostLazyProperty(
        ctx: *mut JSContext,
        obj: JSValue,
        atom: JSAtom,
        loader: JSValue,
    ) -> ::core::ffi::c_int;
    pub fn JS_DefineHostLazyArray(
        ctx: *mut JSContext,
        obj: JSValue,
        loader: JSValue,
    ) -> ::core::ffi::c_int;
    pub fn JS_IsHostLazyPristine(ctx: *mut JSContext, obj: JSValue, count: usize) -> bool;
    pub fn JS_IsHostLazyUnchanged(
        ctx: *mut JSContext,
        obj: JSValue,
        count: usize,
        observed: usize,
        props: *const JSHostObservation,
    ) -> bool;
}
