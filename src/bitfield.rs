//! Integer bit helpers for register business logic.
//!
//! Two operations stay separate: [`BitFieldOps::bits`] slices a bit range,
//! [`BitWidthExt`] converts to an explicit width without ever truncating.
//! Register code prefers inclusive ranges, which match the `[msb:lsb]`
//! notation of hardware manuals: `raw.bits(0..=11).u12()` selects `[11:0]`.

use std::ops::{Range, RangeInclusive};

macro_rules! width_types {
    ($($name:ident),+ $(,)?) => {
        /// Strong non-native unsigned integer types used by bilge fields.
        pub mod width_types {
            $( pub use bilge::prelude::$name; )+
        }
        pub use width_types::*;
    };
}

width_types!(
    u1, u2, u3, u4, u5, u6, u7, u9, u10, u11, u12, u13, u14, u15, u17, u18, u19, u20, u21, u22, u23, u24,
    u25, u26, u27, u28, u29, u30, u31, u33, u34, u35, u36, u37, u38, u39, u40, u41, u42, u43, u44, u45,
    u46, u47, u48, u49, u50, u51, u52, u53, u54, u55, u56, u57, u58, u59, u60, u61, u62, u63,
);

/// Inputs accepted by raw bit insertion. The value is truncated to the field.
pub trait EasyFieldInput: Copy {
    fn into_u128(self) -> u128;
}

macro_rules! primitives {
    ($trait:ident::$method:ident for $($ty:ty),+ $(,)?) => {
        $( impl $trait for $ty {
            #[inline(always)]
            fn $method(self) -> u128 { self as u128 }
        } )+
    };
}

primitives!(EasyFieldInput::into_u128 for u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize);
primitives!(UnsignedBitSource::into_u128 for u8, u16, u32, u64, u128, usize);

/// Range accepted by [`BitFieldOps::bits`]: `lsb..msb + 1` or `lsb..=msb`.
pub trait BitRange {
    /// `(lsb, width)` of the range; `None` when it leaves a `bits`-wide value.
    fn resolve(self, bits: usize) -> Option<(usize, usize)>;
}

impl BitRange for Range<usize> {
    #[inline(always)]
    fn resolve(self, bits: usize) -> Option<(usize, usize)> {
        (self.start < self.end && self.end <= bits).then_some((self.start, self.end - self.start))
    }
}

impl BitRange for RangeInclusive<usize> {
    #[inline(always)]
    fn resolve(self, bits: usize) -> Option<(usize, usize)> {
        let (lsb, msb) = self.into_inner();
        (lsb <= msb && msb < bits).then_some((lsb, msb - lsb + 1))
    }
}

#[cold]
#[inline(never)]
fn bad_bit(bit: usize, bits: usize) -> ! {
    panic!("bit index {bit} is outside a {bits}-bit value")
}

#[cold]
#[inline(never)]
fn bad_range(lsb: usize, msb: usize, bits: usize) -> ! {
    panic!("bit range [{msb}:{lsb}] is invalid for a {bits}-bit value")
}

#[cold]
#[inline(never)]
fn bad_range_generic(bits: usize) -> ! {
    panic!("bit range is empty, reversed or outside a {bits}-bit value")
}

#[inline(always)]
fn low_mask(width: usize) -> u128 {
    if width >= 128 {
        u128::MAX
    } else {
        (1u128 << width) - 1
    }
}

/// Primitive integer bit and bit-field operations on the value's bit pattern.
pub trait BitFieldOps: Copy + Sized {
    const BIT_WIDTH: usize;

    #[doc(hidden)]
    fn into_bit_pattern(self) -> u128;

    #[doc(hidden)]
    fn from_bit_pattern(value: u128) -> Self;

    /// Bit `bit`, counting from the least significant one.
    #[inline(always)]
    fn bit(self, bit: usize) -> bool {
        if bit >= Self::BIT_WIDTH {
            bad_bit(bit, Self::BIT_WIDTH);
        }
        self.into_bit_pattern() >> bit & 1 != 0
    }

    #[inline(always)]
    fn get_bit(self, bit: usize) -> bool {
        self.bit(bit)
    }

    /// Bits of `range`, right-aligned. `0..=11` is `[11:0]`; `0..=12` is 13 bits.
    #[inline(always)]
    fn bits<R: BitRange>(self, range: R) -> Self {
        let (lsb, width) = match range.resolve(Self::BIT_WIDTH) {
            Some(range) => range,
            None => bad_range_generic(Self::BIT_WIDTH),
        };
        Self::from_bit_pattern(self.into_bit_pattern() >> lsb & low_mask(width))
    }

    /// Bits `[msb:lsb]`, right-aligned.
    #[inline(always)]
    fn get_bits(self, lsb: usize, msb: usize) -> Self {
        self.bits(lsb..=msb)
    }

    #[inline(always)]
    fn set_bit(&mut self, bit: usize, value: bool) {
        if bit >= Self::BIT_WIDTH {
            bad_bit(bit, Self::BIT_WIDTH);
        }
        let mask = 1u128 << bit;
        let old = self.into_bit_pattern();
        *self = Self::from_bit_pattern(if value { old | mask } else { old & !mask });
    }

    /// Replaces bits `[msb:lsb]`; high bits of `value` are truncated.
    #[inline(always)]
    fn set_bits<V: EasyFieldInput>(&mut self, lsb: usize, msb: usize, value: V) {
        let width = match (lsb <= msb && msb < Self::BIT_WIDTH).then_some(msb - lsb + 1) {
            Some(width) => width,
            None => bad_range(lsb, msb, Self::BIT_WIDTH),
        };
        let field = low_mask(width) << lsb;
        let new = self.into_bit_pattern() & !field | (value.into_u128() << lsb & field);
        *self = Self::from_bit_pattern(new);
    }
}

macro_rules! bit_field_ops {
    ($($ty:ty),+ $(,)?) => {
        $( impl BitFieldOps for $ty {
            const BIT_WIDTH: usize = <$ty>::BITS as usize;
            #[inline(always)]
            fn into_bit_pattern(self) -> u128 { self as u128 }
            #[inline(always)]
            fn from_bit_pattern(value: u128) -> Self { value as Self }
        } )+
    };
}

bit_field_ops!(u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize);

/// Legacy inferred-width constructor: `bits!(value)`.
#[macro_export]
macro_rules! bits {
    ($value:expr) => {
        ::bilge::arbitrary_int::UInt::new($value)
    };
}

/// Sources of the checked `uN()` conversions.
pub trait UnsignedBitSource: Copy {
    #[doc(hidden)]
    fn into_u128(self) -> u128;
}

#[cold]
#[inline(never)]
fn overflow(value: u128, width: usize) -> ! {
    panic!("value {value:#x} does not fit in u{width}")
}

/// One checked conversion per width that bilge names `uN` below 64.
macro_rules! checked {
    ($(($name:ident, $width:literal, $base:ty)),* $(,)?) => {
        $(
            #[doc = concat!("Checked conversion to `", stringify!($name), "`; it never truncates.")]
            #[inline(always)]
            fn $name(self) -> $name {
                <$name>::new(self.fits($width) as $base)
            }
        )*
    };
}

/// Checked, strongly typed integer-width conversions. Unlike a cast, `x.u12()`
/// panics when `x` does not fit in 12 bits: slice with `bits` first.
pub trait BitWidthExt: UnsignedBitSource + Sized {
    /// The value, or a panic when it needs more than `width` bits.
    #[inline(always)]
    fn fits(self, width: usize) -> u128 {
        let value = self.into_u128();
        if value > low_mask(width) {
            overflow(value, width);
        }
        value
    }

    checked! {
        (u1, 1, u8), (u2, 2, u8), (u3, 3, u8), (u4, 4, u8), (u5, 5, u8), (u6, 6, u8), (u7, 7, u8),
        (u9, 9, u16), (u10, 10, u16), (u11, 11, u16), (u12, 12, u16), (u13, 13, u16), (u14, 14, u16),
        (u15, 15, u16),
        (u17, 17, u32), (u18, 18, u32), (u19, 19, u32), (u20, 20, u32), (u21, 21, u32), (u22, 22, u32),
        (u23, 23, u32), (u24, 24, u32), (u25, 25, u32), (u26, 26, u32), (u27, 27, u32), (u28, 28, u32),
        (u29, 29, u32), (u30, 30, u32), (u31, 31, u32),
        (u33, 33, u64), (u34, 34, u64), (u35, 35, u64), (u36, 36, u64), (u37, 37, u64), (u38, 38, u64),
        (u39, 39, u64), (u40, 40, u64), (u41, 41, u64), (u42, 42, u64), (u43, 43, u64), (u44, 44, u64),
        (u45, 45, u64), (u46, 46, u64), (u47, 47, u64), (u48, 48, u64), (u49, 49, u64), (u50, 50, u64),
        (u51, 51, u64), (u52, 52, u64), (u53, 53, u64), (u54, 54, u64), (u55, 55, u64), (u56, 56, u64),
        (u57, 57, u64), (u58, 58, u64), (u59, 59, u64), (u60, 60, u64), (u61, 61, u64), (u62, 62, u64),
        (u63, 63, u64),
    }

    #[inline(always)]
    fn u8(self) -> u8 {
        self.fits(8) as u8
    }

    #[inline(always)]
    fn u16(self) -> u16 {
        self.fits(16) as u16
    }

    #[inline(always)]
    fn u32(self) -> u32 {
        self.fits(32) as u32
    }

    #[inline(always)]
    fn u64(self) -> u64 {
        self.fits(64) as u64
    }
}

impl<T: UnsignedBitSource> BitWidthExt for T {}
