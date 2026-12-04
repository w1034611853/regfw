//! Integer bit helpers used by register business logic.
//!
//! This module deliberately keeps two different operations separate:
//!
//! - [`BitWidthExt`] performs a checked conversion such as `x.u12()`. It never
//!   truncates high bits.
//! - [`BitFieldOps::bits`] explicitly slices a bit range before the checked
//!   conversion. Both Rust half-open ranges (`0..12`) and hardware-friendly
//!   inclusive ranges (`0..=11`) are supported.
//!
//! For register code, the inclusive form is recommended because it maps
//! directly to hardware documentation:
//!
//! - hardware `[11:0]`  -> `raw.bits(0..=11).u12()`;
//! - hardware `[23:12]` -> `raw.bits(12..=23).u12()`.
//!
//! Existing `raw.bits(0..12).u12()` code remains valid and has the same
//! semantics. Note that `0..=12` selects **13 bits** (`[12:0]`), not 12 bits.

use std::ops::{Range, RangeInclusive};

/// Strong non-native unsigned integer types used by bilge fields.
pub mod width_types {
    pub use bilge::prelude::{u1, u2, u3, u4, u5, u6, u7, u9, u10, u11, u12, u13, u14, u15, u17, u18, u19, u20, u21, u22, u23, u24, u25, u26, u27, u28, u29, u30, u31, u33, u34, u35, u36, u37, u38, u39, u40, u41, u42, u43, u44, u45, u46, u47, u48, u49, u50, u51, u52, u53, u54, u55, u56, u57, u58, u59, u60, u61, u62, u63};
}

pub use width_types::*;

/// Inputs accepted by low-level raw bit insertion helpers.
///
/// This trait is intentionally *not* used by `#[easy_regs]` field setters in
/// v8.10. Generated field setters now require the exact declared field type.
/// It remains only for compatibility with raw [`BitFieldOps::set_bits`] and
/// `TypedReg::write_bits` operations, whose semantics are explicitly bit-pattern
/// insertion and therefore allow truncation to the selected range.
pub trait EasyFieldInput: Copy {
    fn into_u128(self) -> u128;
}

macro_rules! impl_easy_field_input {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl EasyFieldInput for $ty {
                #[inline(always)]
                fn into_u128(self) -> u128 {
                    self as u128
                }
            }
        )+
    };
}

impl_easy_field_input!(
    u8, u16, u32, u64, u128, usize,
    i8, i16, i32, i64, i128, isize,
);

/// Bit range accepted by [`BitFieldOps::bits`].
///
/// Register business code should normally use [`RangeInclusive`], because an
/// inclusive Rust range matches the `[msb:lsb]` notation used by hardware
/// manuals without requiring `msb + 1` arithmetic at the call site.
///
/// This trait is public only because it appears in the public generic signature
/// of [`BitFieldOps::bits`]. Device code normally does not implement it.
#[doc(hidden)]
pub trait BitRange {
    /// Return `(lsb, width)` after validating the range against `bit_width`.
    #[doc(hidden)]
    fn resolve(self, bit_width: usize) -> (usize, usize);
}

impl BitRange for Range<usize> {
    #[inline(always)]
    fn resolve(self, bit_width: usize) -> (usize, usize) {
        let width = validate_half_open_range(&self, bit_width);
        (self.start, width)
    }
}

impl BitRange for RangeInclusive<usize> {
    #[inline(always)]
    fn resolve(self, bit_width: usize) -> (usize, usize) {
        let (lsb, msb) = self.into_inner();
        let width = validate_bit_range(lsb, msb, bit_width);
        (lsb, width)
    }
}

/// Primitive integer bit/bitfield operations.
///
/// [`bits`](BitFieldOps::bits) accepts both range styles:
///
/// - `x.bits(0..=11)` -> source bits `[11:0]` (**recommended**);
/// - `x.bits(12..=23)` -> source bits `[23:12]` (**recommended**);
/// - `x.bits(0..12)` -> source bits `[11:0]` (legacy/normal Rust style);
/// - `x.bits(12..24)` -> source bits `[23:12]` (legacy/normal Rust style).
///
/// The result remains the same primitive integer type as the source. Use
/// [`BitWidthExt`] afterwards when the business value should retain an explicit
/// bit width, e.g. `let vf: u12 = raw.bits(0..=11).u12();`.
///
/// Be careful with the inclusive upper bound: `0..=12` is 13 bits (`[12:0]`).
pub trait BitFieldOps: Copy + Sized {
    const BIT_WIDTH: usize;

    #[doc(hidden)]
    fn into_bit_pattern(self) -> u128;

    #[doc(hidden)]
    fn from_bit_pattern(value: u128) -> Self;

    #[inline(always)]
    fn bit(self, bit: usize) -> bool {
        validate_bit_index(bit, Self::BIT_WIDTH);
        ((self.into_bit_pattern() >> bit) & 1) != 0
    }

    #[inline(always)]
    fn get_bit(self, bit: usize) -> bool {
        self.bit(bit)
    }

    /// Extract a bit range and right-align it to bit 0.
    ///
    /// Prefer inclusive ranges in register code:
    ///
    /// ```rust,ignore
    /// let field = raw.bits(0..=11);   // hardware [11:0]
    /// let field = raw.bits(12..=23);  // hardware [23:12]
    /// ```
    ///
    /// Half-open ranges remain supported for compatibility:
    ///
    /// ```rust,ignore
    /// let field = raw.bits(0..12);    // also hardware [11:0]
    /// ```
    #[inline(always)]
    fn bits<R>(self, range: R) -> Self
    where
        R: BitRange,
    {
        let (lsb, width) = range.resolve(Self::BIT_WIDTH);
        let mask = low_u128_mask(width);
        Self::from_bit_pattern((self.into_bit_pattern() >> lsb) & mask)
    }

    /// Compatibility API using an inclusive `[lsb, msb]` range.
    #[inline(always)]
    fn get_bits(self, lsb: usize, msb: usize) -> Self {
        self.bits(lsb..=msb)
    }

    #[inline(always)]
    fn set_bit(&mut self, bit: usize, value: bool) {
        validate_bit_index(bit, Self::BIT_WIDTH);
        let mask = 1u128 << bit;
        let old = self.into_bit_pattern();
        let new = if value { old | mask } else { old & !mask };
        *self = Self::from_bit_pattern(new);
    }

    /// Compatibility/raw API. High input bits are deliberately truncated to
    /// the selected field width. Strongly typed `#[easy_regs]` field setters do
    /// not use this path.
    #[inline(always)]
    fn set_bits<V>(&mut self, lsb: usize, msb: usize, value: V)
    where
        V: EasyFieldInput,
    {
        let width = validate_bit_range(lsb, msb, Self::BIT_WIDTH);
        let value_mask = low_u128_mask(width);
        let field_mask = value_mask << lsb;
        let field_value = (value.into_u128() & value_mask) << lsb;
        let new = (self.into_bit_pattern() & !field_mask) | field_value;
        *self = Self::from_bit_pattern(new);
    }
}

#[inline(always)]
fn validate_bit_index(bit: usize, bit_width: usize) {
    assert!(bit < bit_width, "bit index {bit} is outside a {bit_width}-bit value");
}

#[inline(always)]
fn validate_bit_range(lsb: usize, msb: usize, bit_width: usize) -> usize {
    assert!(lsb <= msb, "invalid bit range: lsb {lsb} is greater than msb {msb}");
    assert!(msb < bit_width, "bit range [{msb}:{lsb}] is outside a {bit_width}-bit value");
    msb - lsb + 1
}

#[inline(always)]
fn validate_half_open_range(range: &Range<usize>, bit_width: usize) -> usize {
    assert!(range.start < range.end, "invalid empty/reversed bit range {}..{}", range.start, range.end);
    assert!(range.end <= bit_width, "bit range {}..{} is outside a {bit_width}-bit value", range.start, range.end);
    range.end - range.start
}

#[inline(always)]
fn low_u128_mask(width: usize) -> u128 {
    debug_assert!((1..=128).contains(&width));
    if width == 128 { u128::MAX } else { (1u128 << width) - 1 }
}

macro_rules! impl_bit_field_ops {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl BitFieldOps for $ty {
                const BIT_WIDTH: usize = <$ty>::BITS as usize;

                #[inline(always)]
                fn into_bit_pattern(self) -> u128 { self as u128 }

                #[inline(always)]
                fn from_bit_pattern(value: u128) -> Self { value as Self }
            }
        )+
    };
}

impl_bit_field_ops!(
    u8, u16, u32, u64, u128, usize,
    i8, i16, i32, i64, i128, isize,
);


/// Legacy inferred-width constructor retained for compatibility.
///
/// New business code should normally prefer the explicit `x.u12()` style so
/// the requested bit width is visible at the call site.
#[macro_export]
macro_rules! bits {
    ($value:expr) => {{
        ::bilge::arbitrary_int::UInt::new($value)
    }};
}

/// Internal source abstraction for checked `uN()` conversions.
pub trait UnsignedBitSource: Copy {
    #[doc(hidden)]
    fn into_u128(self) -> u128;
}

macro_rules! impl_unsigned_bit_source {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl UnsignedBitSource for $ty {
                #[inline(always)]
                fn into_u128(self) -> u128 { self as u128 }
            }
        )+
    };
}

impl_unsigned_bit_source!(u8, u16, u32, u64, u128, usize);

#[inline(always)]
fn checked_width(value: u128, width: usize) -> u128 {
    debug_assert!((1..=127).contains(&width));
    let max = (1u128 << width) - 1;
    assert!(value <= max, "value {value:#x} does not fit in u{width}");
    value
}

trait CheckedNative: Sized {
    const WIDTH: usize;
    fn from_u128(value: u128) -> Self;
}

macro_rules! impl_checked_native {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl CheckedNative for $ty {
                const WIDTH: usize = <$ty>::BITS as usize;
                #[inline(always)]
                fn from_u128(value: u128) -> Self { value as Self }
            }
        )+
    };
}
impl_checked_native!(u8, u16, u32, u64);

#[inline(always)]
fn checked_native<T: CheckedNative>(value: u128, width: usize) -> T {
    debug_assert_eq!(T::WIDTH, width);
    let max = if width == 128 { u128::MAX } else { (1u128 << width) - 1 };
    assert!(value <= max, "value {value:#x} does not fit in u{width}");
    T::from_u128(value)
}

/// Checked, strongly typed integer-width conversions for register business code.
///
/// Unlike a Rust `as` cast, these methods never truncate. `0x1000u32.u12()`
/// panics because the input does not fit in 12 bits. If explicit bit extraction
/// is intended, slice first. The recommended register style is:
///
/// ```rust,ignore
/// let value: u12 = raw.bits(0..=11).u12();
/// ```
///
/// The old half-open form `raw.bits(0..12).u12()` remains equivalent.
pub trait BitWidthExt: UnsignedBitSource + Sized {
    #[inline(always)]
    fn u1(self) -> u1 {
        { let value = checked_width(self.into_u128(), 1); u1::new(value as u8) }
    }
    #[inline(always)]
    fn u2(self) -> u2 {
        { let value = checked_width(self.into_u128(), 2); u2::new(value as u8) }
    }
    #[inline(always)]
    fn u3(self) -> u3 {
        { let value = checked_width(self.into_u128(), 3); u3::new(value as u8) }
    }
    #[inline(always)]
    fn u4(self) -> u4 {
        { let value = checked_width(self.into_u128(), 4); u4::new(value as u8) }
    }
    #[inline(always)]
    fn u5(self) -> u5 {
        { let value = checked_width(self.into_u128(), 5); u5::new(value as u8) }
    }
    #[inline(always)]
    fn u6(self) -> u6 {
        { let value = checked_width(self.into_u128(), 6); u6::new(value as u8) }
    }
    #[inline(always)]
    fn u7(self) -> u7 {
        { let value = checked_width(self.into_u128(), 7); u7::new(value as u8) }
    }
    #[inline(always)]
    fn u8(self) -> u8 {
        checked_native::<u8>(self.into_u128(), 8)
    }
    #[inline(always)]
    fn u9(self) -> u9 {
        { let value = checked_width(self.into_u128(), 9); u9::new(value as u16) }
    }
    #[inline(always)]
    fn u10(self) -> u10 {
        { let value = checked_width(self.into_u128(), 10); u10::new(value as u16) }
    }
    #[inline(always)]
    fn u11(self) -> u11 {
        { let value = checked_width(self.into_u128(), 11); u11::new(value as u16) }
    }
    #[inline(always)]
    fn u12(self) -> u12 {
        { let value = checked_width(self.into_u128(), 12); u12::new(value as u16) }
    }
    #[inline(always)]
    fn u13(self) -> u13 {
        { let value = checked_width(self.into_u128(), 13); u13::new(value as u16) }
    }
    #[inline(always)]
    fn u14(self) -> u14 {
        { let value = checked_width(self.into_u128(), 14); u14::new(value as u16) }
    }
    #[inline(always)]
    fn u15(self) -> u15 {
        { let value = checked_width(self.into_u128(), 15); u15::new(value as u16) }
    }
    #[inline(always)]
    fn u16(self) -> u16 {
        checked_native::<u16>(self.into_u128(), 16)
    }
    #[inline(always)]
    fn u17(self) -> u17 {
        { let value = checked_width(self.into_u128(), 17); u17::new(value as u32) }
    }
    #[inline(always)]
    fn u18(self) -> u18 {
        { let value = checked_width(self.into_u128(), 18); u18::new(value as u32) }
    }
    #[inline(always)]
    fn u19(self) -> u19 {
        { let value = checked_width(self.into_u128(), 19); u19::new(value as u32) }
    }
    #[inline(always)]
    fn u20(self) -> u20 {
        { let value = checked_width(self.into_u128(), 20); u20::new(value as u32) }
    }
    #[inline(always)]
    fn u21(self) -> u21 {
        { let value = checked_width(self.into_u128(), 21); u21::new(value as u32) }
    }
    #[inline(always)]
    fn u22(self) -> u22 {
        { let value = checked_width(self.into_u128(), 22); u22::new(value as u32) }
    }
    #[inline(always)]
    fn u23(self) -> u23 {
        { let value = checked_width(self.into_u128(), 23); u23::new(value as u32) }
    }
    #[inline(always)]
    fn u24(self) -> u24 {
        { let value = checked_width(self.into_u128(), 24); u24::new(value as u32) }
    }
    #[inline(always)]
    fn u25(self) -> u25 {
        { let value = checked_width(self.into_u128(), 25); u25::new(value as u32) }
    }
    #[inline(always)]
    fn u26(self) -> u26 {
        { let value = checked_width(self.into_u128(), 26); u26::new(value as u32) }
    }
    #[inline(always)]
    fn u27(self) -> u27 {
        { let value = checked_width(self.into_u128(), 27); u27::new(value as u32) }
    }
    #[inline(always)]
    fn u28(self) -> u28 {
        { let value = checked_width(self.into_u128(), 28); u28::new(value as u32) }
    }
    #[inline(always)]
    fn u29(self) -> u29 {
        { let value = checked_width(self.into_u128(), 29); u29::new(value as u32) }
    }
    #[inline(always)]
    fn u30(self) -> u30 {
        { let value = checked_width(self.into_u128(), 30); u30::new(value as u32) }
    }
    #[inline(always)]
    fn u31(self) -> u31 {
        { let value = checked_width(self.into_u128(), 31); u31::new(value as u32) }
    }
    #[inline(always)]
    fn u32(self) -> u32 {
        checked_native::<u32>(self.into_u128(), 32)
    }
    #[inline(always)]
    fn u33(self) -> u33 {
        { let value = checked_width(self.into_u128(), 33); u33::new(value as u64) }
    }
    #[inline(always)]
    fn u34(self) -> u34 {
        { let value = checked_width(self.into_u128(), 34); u34::new(value as u64) }
    }
    #[inline(always)]
    fn u35(self) -> u35 {
        { let value = checked_width(self.into_u128(), 35); u35::new(value as u64) }
    }
    #[inline(always)]
    fn u36(self) -> u36 {
        { let value = checked_width(self.into_u128(), 36); u36::new(value as u64) }
    }
    #[inline(always)]
    fn u37(self) -> u37 {
        { let value = checked_width(self.into_u128(), 37); u37::new(value as u64) }
    }
    #[inline(always)]
    fn u38(self) -> u38 {
        { let value = checked_width(self.into_u128(), 38); u38::new(value as u64) }
    }
    #[inline(always)]
    fn u39(self) -> u39 {
        { let value = checked_width(self.into_u128(), 39); u39::new(value as u64) }
    }
    #[inline(always)]
    fn u40(self) -> u40 {
        { let value = checked_width(self.into_u128(), 40); u40::new(value as u64) }
    }
    #[inline(always)]
    fn u41(self) -> u41 {
        { let value = checked_width(self.into_u128(), 41); u41::new(value as u64) }
    }
    #[inline(always)]
    fn u42(self) -> u42 {
        { let value = checked_width(self.into_u128(), 42); u42::new(value as u64) }
    }
    #[inline(always)]
    fn u43(self) -> u43 {
        { let value = checked_width(self.into_u128(), 43); u43::new(value as u64) }
    }
    #[inline(always)]
    fn u44(self) -> u44 {
        { let value = checked_width(self.into_u128(), 44); u44::new(value as u64) }
    }
    #[inline(always)]
    fn u45(self) -> u45 {
        { let value = checked_width(self.into_u128(), 45); u45::new(value as u64) }
    }
    #[inline(always)]
    fn u46(self) -> u46 {
        { let value = checked_width(self.into_u128(), 46); u46::new(value as u64) }
    }
    #[inline(always)]
    fn u47(self) -> u47 {
        { let value = checked_width(self.into_u128(), 47); u47::new(value as u64) }
    }
    #[inline(always)]
    fn u48(self) -> u48 {
        { let value = checked_width(self.into_u128(), 48); u48::new(value as u64) }
    }
    #[inline(always)]
    fn u49(self) -> u49 {
        { let value = checked_width(self.into_u128(), 49); u49::new(value as u64) }
    }
    #[inline(always)]
    fn u50(self) -> u50 {
        { let value = checked_width(self.into_u128(), 50); u50::new(value as u64) }
    }
    #[inline(always)]
    fn u51(self) -> u51 {
        { let value = checked_width(self.into_u128(), 51); u51::new(value as u64) }
    }
    #[inline(always)]
    fn u52(self) -> u52 {
        { let value = checked_width(self.into_u128(), 52); u52::new(value as u64) }
    }
    #[inline(always)]
    fn u53(self) -> u53 {
        { let value = checked_width(self.into_u128(), 53); u53::new(value as u64) }
    }
    #[inline(always)]
    fn u54(self) -> u54 {
        { let value = checked_width(self.into_u128(), 54); u54::new(value as u64) }
    }
    #[inline(always)]
    fn u55(self) -> u55 {
        { let value = checked_width(self.into_u128(), 55); u55::new(value as u64) }
    }
    #[inline(always)]
    fn u56(self) -> u56 {
        { let value = checked_width(self.into_u128(), 56); u56::new(value as u64) }
    }
    #[inline(always)]
    fn u57(self) -> u57 {
        { let value = checked_width(self.into_u128(), 57); u57::new(value as u64) }
    }
    #[inline(always)]
    fn u58(self) -> u58 {
        { let value = checked_width(self.into_u128(), 58); u58::new(value as u64) }
    }
    #[inline(always)]
    fn u59(self) -> u59 {
        { let value = checked_width(self.into_u128(), 59); u59::new(value as u64) }
    }
    #[inline(always)]
    fn u60(self) -> u60 {
        { let value = checked_width(self.into_u128(), 60); u60::new(value as u64) }
    }
    #[inline(always)]
    fn u61(self) -> u61 {
        { let value = checked_width(self.into_u128(), 61); u61::new(value as u64) }
    }
    #[inline(always)]
    fn u62(self) -> u62 {
        { let value = checked_width(self.into_u128(), 62); u62::new(value as u64) }
    }
    #[inline(always)]
    fn u63(self) -> u63 {
        { let value = checked_width(self.into_u128(), 63); u63::new(value as u64) }
    }
    #[inline(always)]
    fn u64(self) -> u64 {
        checked_native::<u64>(self.into_u128(), 64)
    }
}

impl<T> BitWidthExt for T where T: UnsignedBitSource {}
