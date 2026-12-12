//! Register framework for QEMU Rust devices.
//!
//! A register map is a single-threaded, BQL-serialized engine without locks,
//! atomics or per-device monomorphization of its core:
//!
//! - [`RegisterMap`] owns the registers and decodes bus accesses;
//! - [`RegView`] is a typed handle to the elements of one register;
//! - [`AddressView`] and [`AddressSpace`] place registers into guest views;
//! - [`RegisterBank`] owns a map together with its typed registers.
//!
//! Create registers, place them with views, then freeze the layout with
//! [`RegisterMap::finish`]. Callbacks take the device context by `&mut`.

// Let proc-macro generated code use the same absolute path both inside this
// crate and from external device crates.
extern crate self as register_framework;

mod access;
mod access_info;
mod behavior;
mod callback;
mod decoder;
pub mod dsl;
mod diagnostics;
mod entity;
mod map_core;
mod snapshot;
mod types;
mod view;
mod wide_access;

pub mod bitfield;

pub use access_info::{RegAccessFieldSet, RegAccessInfo, StoredField, TypedRegAccessInfo};
pub use behavior::{rule, wide_rule, Access, AccessRule, RegInit, WideAccessRule};
pub use bitfield::width_types::*;
pub use diagnostics::{
    RegDump, RegDumpEntry, RegDumpField, RegDumpFieldDesc, RegDumpFieldTable, RegDumpFieldValue, RegDumpFields,
};
pub use dsl::{at, entity, EntitySpec, RegScope};
pub use entity::{RegDesc, RegView};
pub use map_core::{map_index, space, AccessGroup, DerivationBuilder, RegisterBank, RegisterMap, RegisterSpaceSpec};
pub use types::*;
pub use view::{address_space, repeat, view, AddressSpace, AddressView, EntityBundle, EntityBundleInfo, EntityRef, RepeatSpec};

pub use easy_regs_macros::{easy_regs, register_error};
pub use hlog;
pub use snafu;

/// Declares typed access field keys. Each key gets its own zero-sized tag, so
/// two keys never share an identity:
///
/// ```
/// use register_framework::{reg_access_fields, FieldKey};
/// reg_access_fields! {
///     /// Queue the access selects.
///     pub QUEUE: FieldKey<QueueTag, u32> = "queue";
///     pub MAPPED: FieldKey<MappedTag> = "mapped";
/// }
/// ```
#[macro_export]
macro_rules! reg_access_fields {
    ($($(#[$meta:meta])* $vis:vis $name:ident: FieldKey<$tag:ident $(, $value:ty)?> = $text:literal;)*) => {
        $(
            #[doc = concat!("Tag of the `", $text, "` access field.")]
            #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
            $vis struct $tag;

            $(#[$meta])*
            $vis const $name: $crate::FieldKey<$tag $(, $value)?> = $crate::FieldKey::new($text);
        )*
    };
}

/// Declares typed keys of `pre_access` hooks:
///
/// ```
/// use register_framework::{reg_pre_access_keys, PreAccessKey};
/// reg_pre_access_keys! {
///     /// Hook of the vendor window.
///     pub VENDOR: PreAccessKey<VendorTag> = "vendor";
/// }
/// ```
#[macro_export]
macro_rules! reg_pre_access_keys {
    ($($(#[$meta:meta])* $vis:vis $name:ident: PreAccessKey<$tag:ident> = $text:literal;)*) => {
        $(
            #[doc = concat!("Tag of the `", $text, "` pre-access hook.")]
            #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
            $vis struct $tag;

            $(#[$meta])*
            $vis const $name: $crate::PreAccessKey<$tag> = $crate::PreAccessKey::new($text);
        )*
    };
}

/// Common imports for register definitions and business logic.
pub mod prelude {
    pub use crate::bitfield::width_types::*;
    pub use crate::{
        at, easy_regs, entity, reg_access_fields, reg_device, reg_entity, reg_pre_access_keys, register_error, Access,
        RegData, RegDesc, RegView, RegisterMap, RegisterValue,
    };
}
