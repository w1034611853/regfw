//! Register framework for QEMU Rust devices — v8.16 / crate 0.8.16.
//!
//! Module boundaries:
//! - [`reg_map`]: runtime MMIO/register map, behavior, callback, alias, identity,
//!   pre_access, reset, snapshot and structured MMIO result support.
//! - [`bitfield`]: primitive bit slicing and checked strong-width conversions
//!   such as `x.bits(0..12).u12()`.
//! - `dsl.rs`: layout DSL implementation, physically separated from the
//!   runtime and included by `reg_map` to preserve the v8.x public API.
//! - [`easy_regs`]: proc macro that exposes typed bilge field getter/setters.

// Let proc-macro generated code use the same absolute path both inside this
// crate and from external device crates.
extern crate self as register_framework;

pub mod bitfield;
pub mod reg_map;

pub use bitfield::width_types::*;
pub use easy_regs_macros::{easy_regs, register_error};
pub use snafu;
pub use reg_map::*;

/// Common imports for device register definitions and business logic.
pub mod prelude {
    pub use crate::bitfield::width_types::*;
    pub use crate::{easy_regs, register_error};
    pub use crate::reg_map::*;
    pub use crate::snafu::prelude::*;
    pub use crate::snafu::{Location, Snafu};
}
