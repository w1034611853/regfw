//! Shared value, policy, identity and result types (C++ `include/regfw/types.hpp`).
//!
//! Everything in this module is plain data. The framework is a single-threaded
//! BQL-serialized engine: no type here contains a lock or an atomic.

use core::fmt;
use std::any::TypeId;
use std::marker::PhantomData;
use std::ops::{BitAnd, BitOr, BitXor, Not, Shl, Shr};

pub type RegData = u64;

pub const REGISTER_CALLBACK_API_VERSION: u32 = 4;
pub const SNAPSHOT_FORMAT_VERSION: u32 = 2;
/// Value returned by a failed `on_read`; `on_read_complete` is skipped for that access.
pub const REG_READ_CALLBACK_ERROR_MAGIC: RegData = 0;
/// Value returned by a failed read of the given access size.
pub const INVALID_READ_VALUE: RegData = 0xDEAD_BEEF_DEAD_BEEF;
pub const MAX_REG_DIMS: usize = 8;
pub const MAX_REG_ACCESS_FIELDS: usize = 16;
pub const MAX_REGISTER_BITS: usize = 2048;
pub(crate) const MAX_WORDS: usize = MAX_REGISTER_BITS / 64;

/// Low `width` bits set. Widths of 64 or more select every bit.
#[inline(always)]
pub(crate) const fn low_mask(width: u32) -> RegData {
    if width >= 64 {
        u64::MAX
    } else {
        (1u64 << width) - 1
    }
}

// ---------------------------------------------------------------------------
// Wide values
// ---------------------------------------------------------------------------

/// Wide register value, least significant word at index 0.
///
/// `BITS` is byte aligned and above 64 bits. Unused high words stay zero, so
/// equality and zero tests cover the whole value.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct WideValue<const BITS: usize>(pub [u64; MAX_WORDS]);

/// Runtime value of any register; word-count aware operations are crate private.
pub type WideRegData = WideValue<MAX_REGISTER_BITS>;

impl<const BITS: usize> WideValue<BITS> {
    pub const WIDTH: usize = {
        assert!(BITS % 8 == 0 && BITS > 64 && BITS <= MAX_REGISTER_BITS);
        BITS
    };
    pub const BYTES: usize = Self::WIDTH / 8;
    pub const WORDS: usize = Self::BYTES.div_ceil(8);
    pub const ZERO: Self = Self([0; MAX_WORDS]);
    /// Every value bit set; the padding up to the next word stays clear.
    pub const ALL: Self = {
        let mut words = [0; MAX_WORDS];
        let full = Self::WORDS - 1;
        let mut i = 0;
        while i < full {
            words[i] = u64::MAX;
            i += 1;
        }
        words[full] = low_mask((Self::WIDTH - full * 64) as u32);
        Self(words)
    };

    /// Builds the value from little-endian words; excess words and high bits are dropped.
    pub fn from_words(words: &[u64]) -> Self {
        let mut value = [0; MAX_WORDS];
        let count = Self::WORDS.min(words.len());
        value[..count].copy_from_slice(&words[..count]);
        value[Self::WORDS - 1] &= low_mask((Self::WIDTH - (Self::WORDS - 1) * 64) as u32);
        Self(value)
    }

    pub fn words(&self) -> &[u64] {
        &self.0[..Self::WORDS]
    }

    #[inline(always)]
    pub fn low_u64(&self) -> RegData {
        self.0[0]
    }

    pub fn to_wide(self) -> WideRegData {
        WideRegData::from_words(&self.0)
    }

    /// Upper-case hex digits, most significant word first.
    pub fn hex(&self) -> String {
        let words = &self.0[..Self::WORDS];
        let mut out = format!("{:X}", words[Self::WORDS - 1]);
        for word in words[..Self::WORDS - 1].iter().rev() {
            let _ = fmt::Write::write_fmt(&mut out, format_args!("{word:016X}"));
        }
        out
    }
}

impl<const BITS: usize> Default for WideValue<BITS> {
    fn default() -> Self {
        Self::ZERO
    }
}

impl<const BITS: usize> fmt::Debug for WideValue<BITS> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "u{BITS}(0x{})", self.hex())
    }
}

macro_rules! impl_wide_bitop {
    ($trait:ident, $method:ident, $op:tt) => {
        impl<const BITS: usize> $trait for WideValue<BITS> {
            type Output = Self;
            #[inline(always)]
            fn $method(self, rhs: Self) -> Self {
                let mut out = self;
                for i in 0..Self::WORDS {
                    out.0[i] = out.0[i] $op rhs.0[i];
                }
                out
            }
        }
    };
}
impl_wide_bitop!(BitAnd, bitand, &);
impl_wide_bitop!(BitOr, bitor, |);
impl_wide_bitop!(BitXor, bitxor, ^);

impl<const BITS: usize> Not for WideValue<BITS> {
    type Output = Self;
    #[inline(always)]
    fn not(self) -> Self {
        let mut out = self;
        for word in &mut out.0[..Self::WORDS] {
            *word = !*word;
        }
        out.0[Self::WORDS - 1] &= low_mask((Self::WIDTH - (Self::WORDS - 1) * 64) as u32);
        out
    }
}

impl<const BITS: usize> Shl<usize> for WideValue<BITS> {
    type Output = Self;
    #[inline]
    fn shl(self, bits: usize) -> Self {
        let mut out = self.to_wide();
        out.shift_left(bits as u32, Self::WORDS);
        Self::from_words(&out.0[..Self::WORDS])
    }
}

impl<const BITS: usize> Shr<usize> for WideValue<BITS> {
    type Output = Self;
    #[inline]
    fn shr(self, bits: usize) -> Self {
        let mut out = self.to_wide();
        out.shift_right(bits as u32, Self::WORDS);
        Self::from_words(&out.0[..Self::WORDS])
    }
}

impl WideRegData {
    /// 64-bit limbs that carry value for a register of `bits`.
    #[inline(always)]
    pub(crate) const fn limbs(bits: u32) -> usize {
        (bits as usize + 63) / 64
    }

    #[inline(always)]
    pub(crate) fn from_u64(value: RegData) -> Self {
        let mut out = Self::ZERO;
        out.0[0] = value;
        out
    }

    /// Low `bits` set; `bits` is 1..=2048.
    #[inline(always)]
    pub(crate) fn mask(bits: u32) -> Self {
        debug_assert!((1..=MAX_REGISTER_BITS as u32).contains(&bits));
        let mut out = Self::ZERO;
        let words = Self::limbs(bits);
        for word in &mut out.0[..words - 1] {
            *word = u64::MAX;
        }
        out.0[words - 1] = low_mask(bits - (words as u32 - 1) * 64);
        out
    }

    #[inline(always)]
    pub(crate) fn word(&self, index: usize) -> RegData {
        self.0[index]
    }

    #[inline(always)]
    pub(crate) fn set_word(&mut self, index: usize, value: RegData) {
        self.0[index] = value;
    }

    #[inline(always)]
    pub(crate) fn and(&mut self, other: &Self, words: usize) {
        for i in 0..words {
            self.0[i] &= other.0[i];
        }
    }

    #[inline(always)]
    pub(crate) fn or(&mut self, other: &Self, words: usize) {
        for i in 0..words {
            self.0[i] |= other.0[i];
        }
    }

    #[inline(always)]
    pub(crate) fn and_not(&mut self, other: &Self, words: usize) {
        for i in 0..words {
            self.0[i] &= !other.0[i];
        }
    }

    #[inline(always)]
    pub(crate) fn is_zero(&self, words: usize) -> bool {
        self.0[..words].iter().all(|&w| w == 0)
    }

    pub(crate) fn shift_left(&mut self, bits: u32, words: usize) {
        let (whole, part) = ((bits / 64) as usize, bits % 64);
        for i in (0..words).rev() {
            let high = if i >= whole { self.0[i - whole] << part } else { 0 };
            let low = if part != 0 && i >= whole + 1 {
                self.0[i - whole - 1] >> (64 - part)
            } else {
                0
            };
            self.0[i] = high | low;
        }
    }

    pub(crate) fn shift_right(&mut self, bits: u32, words: usize) {
        let (whole, part) = ((bits / 64) as usize, bits % 64);
        for i in 0..words {
            let low = if i + whole < words { self.0[i + whole] >> part } else { 0 };
            let high = if part != 0 && i + whole + 1 < words {
                self.0[i + whole + 1] << (64 - part)
            } else {
                0
            };
            self.0[i] = low | high;
        }
    }
}

// ---------------------------------------------------------------------------
// Register values
// ---------------------------------------------------------------------------

/// End of the top 8-byte word of a register of `bytes` bytes: the value
/// itself, or its padding when the register is wider than 64 bits.
pub(crate) const fn word_end(bytes: u32) -> u32 {
    if bytes > 8 { bytes.next_multiple_of(8) } else { bytes }
}

/// Raw storage type of a register value.
pub trait RegisterRaw: Copy + 'static {
    const BITS: usize;
    fn from_reg_data(value: RegData) -> Self;
    fn into_reg_data(self) -> RegData;
    /// Register of up to 64 bits seen as a wide value; wider raw types
    /// override both.
    #[inline(always)]
    fn from_wide(value: &WideRegData) -> Self {
        Self::from_reg_data(value.low_u64())
    }

    #[inline(always)]
    fn into_wide(self) -> WideRegData {
        WideRegData::from_u64(self.into_reg_data())
    }
}

macro_rules! impl_raw_scalar {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl RegisterRaw for $ty {
                const BITS: usize = <$ty>::BITS as usize;
                #[inline(always)] fn from_reg_data(value: RegData) -> Self { value as $ty }
                #[inline(always)] fn into_reg_data(self) -> RegData { self as RegData }
            }
        )+
    };
}
impl_raw_scalar!(u8, u16, u32, u64);

macro_rules! impl_raw_bilge {
    ($($ty:ident => $base:ty),+ $(,)?) => {
        $(
            impl RegisterRaw for bilge::prelude::$ty {
                const BITS: usize = <bilge::prelude::$ty as bilge::Bitsized>::BITS;
                #[inline(always)] fn from_reg_data(value: RegData) -> Self { Self::new(value as $base) }
                #[inline(always)] fn into_reg_data(self) -> RegData { self.value() as RegData }
            }
        )+
    };
}
impl_raw_bilge!(
    u1 => u8, u2 => u8, u3 => u8, u4 => u8, u5 => u8, u6 => u8, u7 => u8,
u9 => u16, u10 => u16, u11 => u16, u12 => u16, u13 => u16, u14 => u16, u15 => u16,
u17 => u32, u18 => u32, u19 => u32, u20 => u32, u21 => u32, u22 => u32, u23 => u32,
    u24 => u32, u25 => u32, u26 => u32, u27 => u32, u28 => u32, u29 => u32, u30 => u32, u31 => u32,
u33 => u64, u34 => u64, u35 => u64, u36 => u64, u37 => u64, u38 => u64, u39 => u64,
    u40 => u64, u41 => u64, u42 => u64, u43 => u64, u44 => u64, u45 => u64, u46 => u64, u47 => u64,
    u48 => u64, u49 => u64, u50 => u64, u51 => u64, u52 => u64, u53 => u64, u54 => u64, u55 => u64,
    u56 => u64, u57 => u64, u58 => u64, u59 => u64, u60 => u64, u61 => u64, u62 => u64, u63 => u64,
);

impl<const BITS: usize> RegisterRaw for WideValue<BITS> {
    const BITS: usize = Self::WIDTH;
    #[inline(always)]
    fn from_reg_data(value: RegData) -> Self {
        Self::from_words(&[value])
    }
    #[inline(always)]
    fn into_reg_data(self) -> RegData {
        self.low_u64()
    }
    #[inline]
    fn from_wide(value: &WideRegData) -> Self {
        Self::from_words(&value.0[..Self::WORDS])
    }
    #[inline]
    fn into_wide(self) -> WideRegData {
        WideRegData::from_words(&self.0)
    }
}

/// Typed value stored in one register element: a bilge bitfield, a native
/// unsigned integer, or a [`WideValue`].
pub trait RegisterValue: Copy + Sized + 'static {
    type Raw: RegisterRaw;
    const BITS: usize;
    fn from_raw(raw: Self::Raw) -> Self;
    fn into_raw(self) -> Self::Raw;

    #[inline(always)]
    fn from_reg_data(value: RegData) -> Self {
        Self::from_raw(<Self::Raw as RegisterRaw>::from_reg_data(value))
    }

    #[inline(always)]
    fn into_reg_data(self) -> RegData {
        <Self::Raw as RegisterRaw>::into_reg_data(self.into_raw())
    }
}

impl<T> RegisterValue for T
where
    T: bilge::Bitsized
        + From<<T as bilge::Bitsized>::ArbitraryInt>
        + Into<<T as bilge::Bitsized>::ArbitraryInt>
        + Copy
        + 'static,
    <T as bilge::Bitsized>::ArbitraryInt: RegisterRaw,
{
    type Raw = <T as bilge::Bitsized>::ArbitraryInt;
    const BITS: usize = <Self::Raw as RegisterRaw>::BITS;
    #[inline(always)]
    fn from_raw(raw: Self::Raw) -> Self {
        Self::from(raw)
    }
    #[inline(always)]
    fn into_raw(self) -> Self::Raw {
        self.into()
    }
}

impl<const BITS: usize> RegisterValue for WideValue<BITS> {
    type Raw = Self;
    const BITS: usize = Self::WIDTH;
    #[inline(always)]
    fn from_raw(raw: Self::Raw) -> Self {
        raw
    }
    #[inline(always)]
    fn into_raw(self) -> Self::Raw {
        self
    }
}

// ---------------------------------------------------------------------------
// MMIO results, errors
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegTransactionKind {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RegMemTxResult {
    #[default]
    Ok,
    Ignored,
    DecodeError,
    AccessError,
    Unsupported,
    DeviceError,
}

impl RegMemTxResult {
    /// `Ok` and `Ignored` complete the transaction.
    #[inline(always)]
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Ok | Self::Ignored)
    }

    /// `MemTxResult` codes expected by the QEMU MMIO bridge.
    #[inline(always)]
    pub const fn qemu_bits(self) -> u32 {
        match self {
            Self::Ok | Self::Ignored => 0,
            Self::DecodeError => 2,
            Self::AccessError => 4,
            Self::Unsupported | Self::DeviceError => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RegMmioReadResult {
    pub value: RegData,
    pub result: RegMemTxResult,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RegMmioWriteResult {
    pub result: RegMemTxResult,
}

macro_rules! impl_mmio_result {
    ($ty:ident) => {
        impl $ty {
            #[inline(always)]
            pub const fn success(self) -> bool {
                self.result.is_success()
            }

            #[inline(always)]
            pub const fn qemu_bits(self) -> u32 {
                self.result.qemu_bits()
            }
        }
        impl From<RegMemTxResult> for $ty {
            #[inline(always)]
            fn from(result: RegMemTxResult) -> Self {
                Self {
                    result,
                    ..$ty::default()
                }
            }
        }
    };
}
impl_mmio_result!(RegMmioReadResult);
impl_mmio_result!(RegMmioWriteResult);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    Configuration,
    Decode,
    Unsupported,
    Access,
    Device,
    Identity,
    Callback,
    Snapshot,
}

impl ErrorKind {
    /// MMIO status reported for a failure of this category.
    pub(crate) const fn access_status(self) -> RegMemTxResult {
        match self {
            Self::Decode => RegMemTxResult::DecodeError,
            Self::Unsupported => RegMemTxResult::Unsupported,
            Self::Access | Self::Identity => RegMemTxResult::AccessError,
            Self::Configuration | Self::Device | Self::Callback | Self::Snapshot => {
                RegMemTxResult::DeviceError
            }
        }
    }
}

/// Error returned by a user callback or resolver (C++ `reg::Error`).
///
/// `result` is the MMIO status reported for the access. It defaults to the
/// status of [`kind`](Error::kind) and may be overridden with
/// [`with_result`](Error::with_result).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub result: RegMemTxResult,
    pub message: String,
}

pub type RegCallbackError = Error;
pub type IdentityResolveError = Error;

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            result: kind.access_status(),
            message: message.into(),
        }
    }

    pub fn configuration(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Configuration, message)
    }

    pub fn snapshot(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Snapshot, message)
    }

    pub fn device(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Device, message)
    }

    /// Read/write callbacks may select a narrower failure status than their category.
    pub fn with_result(mut self, result: RegMemTxResult) -> Self {
        self.result = result;
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.kind_name(), self.message)
    }
}

impl std::error::Error for Error {}

impl ErrorKind {
    pub const fn kind_name(self) -> &'static str {
        match self {
            Self::Configuration => "configuration",
            Self::Decode => "decode",
            Self::Unsupported => "unsupported",
            Self::Access => "access",
            Self::Device => "device",
            Self::Identity => "identity",
            Self::Callback => "callback",
            Self::Snapshot => "snapshot",
        }
    }
}

/// Internal access failure. Framework reasons are static, so a denied or
/// unmapped access never allocates; a user error is kept as its cause.
#[derive(Clone, Debug)]
pub(crate) struct Failure {
    pub kind: ErrorKind,
    pub result: RegMemTxResult,
    pub message: &'static str,
    pub subject: Option<&'static str>,
    pub cause: Option<Error>,
}

impl Failure {
    pub(crate) const fn new(kind: ErrorKind, message: &'static str) -> Self {
        Self {
            kind,
            result: kind.access_status(),
            message,
            subject: None,
            cause: None,
        }
    }

    pub(crate) fn with_subject(mut self, subject: &'static str) -> Self {
        self.subject = Some(subject);
        self
    }

    pub(crate) fn from_error(error: Error) -> Self {
        Self {
            kind: error.kind,
            result: error.result,
            message: "",
            subject: None,
            cause: Some(error),
        }
    }

    /// Text used by diagnostics; never called on an unbudgeted path.
    #[cold]
    pub(crate) fn text(&self) -> String {
        match (&self.cause, self.subject) {
            (Some(error), _) => error.to_string(),
            (None, Some(subject)) => format!("{}{}", self.message, subject),
            (None, None) => self.message.to_owned(),
        }
    }

    #[cold]
    pub(crate) fn into_error(self) -> Error {
        self.cause.unwrap_or_else(|| {
            Error::new(self.kind, match self.subject {
                Some(subject) => format!("{}{}", self.message, subject),
                None => self.message.to_owned(),
            })
        })
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::from_error(error)
    }
}

// ---------------------------------------------------------------------------
// Element indices
// ---------------------------------------------------------------------------

/// Coordinates of one array element. A scalar register has rank 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegElementIndex {
    pub(crate) linear_value: u32,
    pub(crate) rank_value: u8,
    pub values: [u32; MAX_REG_DIMS],
}

impl RegElementIndex {
    pub const SCALAR: Self = Self {
        linear_value: 0,
        rank_value: 0,
        values: [0; MAX_REG_DIMS],
    };

    pub fn from_dims(dims: &[u32], linear: usize) -> Result<Self, Error> {
        if dims.is_empty() || dims.len() > MAX_REG_DIMS {
            return Err(Error::configuration("invalid register rank"));
        }
        let mut total: usize = 1;
        for &d in dims {
            if d == 0 || total > u32::MAX as usize / d as usize {
                return Err(Error::configuration("invalid/overflowing register dimensions"));
            }
            total *= d as usize;
        }
        if linear >= total {
            return Err(Error::new(ErrorKind::Access, "element index out of range"));
        }
        Ok(Self::from_dims_unchecked(dims, linear as u32))
    }

    /// `dims` was validated when the register was created and `linear` is in range.
    #[inline(always)]
    pub(crate) fn from_dims_unchecked(dims: &[u32], linear: u32) -> Self {
        let mut out = Self {
            linear_value: linear,
            rank_value: dims.len() as u8,
            values: [0; MAX_REG_DIMS],
        };
        let mut rest = linear;
        for i in (0..dims.len()).rev() {
            out.values[i] = rest % dims[i];
            rest /= dims[i];
        }
        out
    }

    #[inline(always)]
    pub const fn linear(&self) -> u32 {
        self.linear_value
    }

    #[inline(always)]
    pub const fn rank(&self) -> usize {
        self.rank_value as usize
    }

    #[inline(always)]
    pub fn coordinates(&self) -> &[u32] {
        &self.values[..self.rank_value as usize]
    }

    #[inline(always)]
    pub fn dimension(&self, i: usize) -> Option<u32> {
        (i < self.rank_value as usize).then(|| self.values[i])
    }

    pub(crate) fn set_coordinate(&mut self, dimension: u8, value: u32) {
        self.values[dimension as usize] = value;
    }
}

/// Rank checked view of a [`RegElementIndex`]. `get()` returns the coordinate
/// for rank 1 and a tuple beyond that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypedRegElementIndex<'a, const RANK: usize> {
    pub raw: &'a RegElementIndex,
}

impl<'a, const RANK: usize> TypedRegElementIndex<'a, RANK> {
    pub fn new(raw: &'a RegElementIndex) -> Result<Self, Error> {
        if raw.rank() != RANK {
            return Err(Error::configuration("typed index rank mismatch"));
        }
        Ok(Self { raw })
    }

    #[inline(always)]
    pub(crate) const fn trusted(raw: &'a RegElementIndex) -> Self {
        Self { raw }
    }

    #[inline(always)]
    pub const fn linear(&self) -> u32 {
        self.raw.linear()
    }

    #[inline(always)]
    pub const fn rank(&self) -> usize {
        self.raw.rank()
    }

    #[inline(always)]
    pub fn coordinates(&self) -> &[u32] {
        self.raw.coordinates()
    }

    #[inline(always)]
    pub fn dimension(&self, i: usize) -> Option<u32> {
        self.raw.dimension(i)
    }
}

macro_rules! impl_typed_get {
    ($rank:literal => ($($ty:ty),+)) => {
        impl TypedRegElementIndex<'_, $rank> {
            /// Coordinates of the element as a tuple.
            #[inline(always)]
            pub fn get(&self) -> ($($ty,)+) {
                let mut index = 0;
                ($( {
                    index += 1;
                    self.raw.values[index - 1] as $ty
                }, )+)
            }
        }
    };
}
impl TypedRegElementIndex<'_, 1> {
    /// The coordinate of the element.
    #[inline(always)]
    pub fn get(&self) -> u32 {
        self.raw.values[0]
    }
}
impl_typed_get!(2 => (u32, u32));
impl_typed_get!(3 => (u32, u32, u32));
impl_typed_get!(4 => (u32, u32, u32, u32));
impl_typed_get!(5 => (u32, u32, u32, u32, u32));
impl_typed_get!(6 => (u32, u32, u32, u32, u32, u32));
impl_typed_get!(7 => (u32, u32, u32, u32, u32, u32, u32));
impl_typed_get!(8 => (u32, u32, u32, u32, u32, u32, u32, u32));

// ---------------------------------------------------------------------------
// Typed keys
// ---------------------------------------------------------------------------

/// Identity of a typed key: the tag type, so two keys never share an identity.
pub type FieldKeyId = TypeId;

/// Zero-sized typed key for an access field. Create keys with [`reg_access_fields!`](crate::reg_access_fields).
///
/// `V` is the field's value type: a key narrower than `u32` truncates the
/// value published under it.
pub struct FieldKey<Tag, V: RegisterRaw = u32> {
    pub name: &'static str,
    marker: PhantomData<fn() -> (Tag, V)>,
}

impl<Tag: 'static, V: RegisterRaw> FieldKey<Tag, V> {
    /// Value width of the key.
    pub const BITS: usize = V::BITS;

    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            marker: PhantomData,
        }
    }

    pub const fn id(&self) -> FieldKeyId {
        TypeId::of::<Tag>()
    }
}

impl<Tag, V: RegisterRaw> Clone for FieldKey<Tag, V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<Tag, V: RegisterRaw> Copy for FieldKey<Tag, V> {}
impl<Tag, V: RegisterRaw> fmt::Debug for FieldKey<Tag, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name)
    }
}

/// Zero-sized typed key for a `pre_access` hook. Create keys with [`reg_pre_access_keys!`](crate::reg_pre_access_keys).
pub struct PreAccessKey<Tag> {
    pub name: &'static str,
    marker: PhantomData<fn() -> Tag>,
}

impl<Tag: 'static> PreAccessKey<Tag> {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            marker: PhantomData,
        }
    }

    pub const fn id(&self) -> FieldKeyId {
        TypeId::of::<Tag>()
    }
}

impl<Tag> Clone for PreAccessKey<Tag> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<Tag> Copy for PreAccessKey<Tag> {}
impl<Tag> fmt::Debug for PreAccessKey<Tag> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name)
    }
}

// ---------------------------------------------------------------------------
// Routes, alias policy, identity
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum AccessRouteKind {
    #[default]
    Direct = 0,
    Alias = 1,
    VfToPf = 0x100,
    PfToVf = 0x101,
    VfToVf = 0x102,
    PfToPf = 0x103,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct AccessRoute {
    pub kind: AccessRouteKind,
    pub instance: u32,
}

impl AccessRoute {
    pub const DIRECT: Self = Self {
        kind: AccessRouteKind::Direct,
        instance: 0,
    };
    pub const ALIAS: Self = Self {
        kind: AccessRouteKind::Alias,
        instance: 0,
    };

    pub const fn vf_to_pf(instance: u32) -> Self {
        Self {
            kind: AccessRouteKind::VfToPf,
            instance,
        }
    }

    pub const fn pf_to_vf(instance: u32) -> Self {
        Self {
            kind: AccessRouteKind::PfToVf,
            instance,
        }
    }

    pub const fn vf_to_vf(instance: u32) -> Self {
        Self {
            kind: AccessRouteKind::VfToVf,
            instance,
        }
    }

    pub const fn pf_to_pf(instance: u32) -> Self {
        Self {
            kind: AccessRouteKind::PfToPf,
            instance,
        }
    }

    #[inline(always)]
    pub const fn is_direct(&self) -> bool {
        matches!(self.kind, AccessRouteKind::Direct)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum DeniedAccessAction {
    #[default]
    Ignore,
    Error,
}

/// Read/write permission of a mapped view. Denials follow the selected action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AliasAccessPolicy {
    pub allow_read: bool,
    pub allow_write: bool,
    pub denied_read: DeniedAccessAction,
    pub denied_write: DeniedAccessAction,
}

impl AliasAccessPolicy {
    pub const READ_WRITE: Self = Self {
        allow_read: true,
        allow_write: true,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Error,
    };
    pub const READ_ONLY_IGNORE_WRITES: Self = Self {
        allow_read: true,
        allow_write: false,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Ignore,
    };
    pub const READ_ONLY_ERROR_WRITES: Self = Self {
        allow_read: true,
        allow_write: false,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Error,
    };
    pub const WRITE_ONLY_IGNORE_READS: Self = Self {
        allow_read: false,
        allow_write: true,
        denied_read: DeniedAccessAction::Ignore,
        denied_write: DeniedAccessAction::Error,
    };
    pub const WRITE_ONLY_ERROR_READS: Self = Self {
        allow_read: false,
        allow_write: true,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Error,
    };
    pub const NO_ACCESS: Self = Self {
        allow_read: false,
        allow_write: false,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Error,
    };

    /// A view nested in another keeps only what both allow.
    pub(crate) const fn intersect(self, b: Self) -> Self {
        const fn action(a_allow: bool, a: DeniedAccessAction, b_allow: bool, c: DeniedAccessAction) -> DeniedAccessAction {
            if !a_allow && !b_allow {
                if matches!(a, DeniedAccessAction::Error) || matches!(c, DeniedAccessAction::Error) {
                    DeniedAccessAction::Error
                } else {
                    DeniedAccessAction::Ignore
                }
            } else if !a_allow {
                a
            } else {
                c
            }
        }
        Self {
            allow_read: self.allow_read && b.allow_read,
            allow_write: self.allow_write && b.allow_write,
            denied_read: action(self.allow_read, self.denied_read, b.allow_read, b.denied_read),
            denied_write: action(
                self.allow_write,
                self.denied_write,
                b.allow_write,
                b.denied_write,
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum IdentityRemapMode {
    /// The resolved identity is reported to callbacks; storage stays in place.
    #[default]
    IdentityOnly,
    /// The access continues in the instance's own bank.
    RedirectBank,
}

/// Applies only to explicit identity rejections, never to resolver bugs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum IdentityRejectionPolicy {
    #[default]
    AccessError,
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum IdentityAddressSource {
    #[default]
    Bus,
    Canonical,
}

pub const IDENTITY_TRACE_REQUEST: &str = "reqid";
pub const IDENTITY_TRACE_RESOLVED: &str = "resid";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityResolveRequest {
    pub domain: u32,
    pub request_id: u32,
    pub bus_offset: u64,
    pub canonical_offset: u64,
    pub offset_in_instance: u64,
    pub access_size: u8,
    pub route: AccessRoute,
    pub source: IdentityAddressSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessIdentity {
    pub domain: u32,
    pub request_id: u32,
    pub resolved_id: u32,
    pub mode: IdentityRemapMode,
    pub source: IdentityAddressSource,
}

impl AccessIdentity {
    #[inline(always)]
    pub const fn was_remapped(&self) -> bool {
        self.request_id != self.resolved_id
    }
}

/// Full values of one access to a wide register. The scalar fields of
/// [`RegAccessInfo`] hold the low 64 bits of the same data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WideAccessValues {
    pub raw_data: WideRegData,
    pub bus_data: WideRegData,
    pub bus_mask: WideRegData,
    pub stored_before: WideRegData,
    pub stored_after: WideRegData,
}

impl Default for WideAccessValues {
    fn default() -> Self {
        Self {
            raw_data: WideRegData::ZERO,
            bus_data: WideRegData::ZERO,
            bus_mask: WideRegData::ZERO,
            stored_before: WideRegData::ZERO,
            stored_after: WideRegData::ZERO,
        }
    }
}

// ---------------------------------------------------------------------------
// Reset
// ---------------------------------------------------------------------------

/// Reset domains a register belongs to, combinable with `|`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ResetDomains(pub u32);

impl ResetDomains {
    pub const NONE: Self = Self(0);
    pub const POWER_ON: Self = Self(1);
    pub const COLD: Self = Self(2);
    pub const WARM: Self = Self(4);
    pub const FUNCTION: Self = Self(8);
    pub const VF_FLR: Self = Self(16);
    pub const SOFTWARE: Self = Self(32);
    pub const STANDARD: Self = Self(63);
    pub const ALL: Self = Self(63);

    #[inline(always)]
    pub const fn contains(self, b: Self) -> bool {
        self.0 & b.0 == b.0
    }
}

impl core::ops::BitOr for ResetDomains {
    type Output = Self;
    #[inline(always)]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ResetScopeKind {
    #[default]
    Global,
    Pf,
    Vf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ResetScope {
    pub kind: ResetScopeKind,
    pub vf_id: u32,
}

impl ResetScope {
    pub const GLOBAL: Self = Self {
        kind: ResetScopeKind::Global,
        vf_id: 0,
    };
    pub const PF: Self = Self {
        kind: ResetScopeKind::Pf,
        vf_id: 0,
    };

    pub const fn vf(vf_id: u32) -> Self {
        Self {
            kind: ResetScopeKind::Vf,
            vf_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResetRequestKind {
    PowerOn,
    Cold,
    Warm,
    PfFunction,
    VfFlr,
    Software,
}

/// Selects the registers matched by one reset request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResetRequest {
    pub kind: ResetRequestKind,
    pub vf_id: u32,
}

impl ResetRequest {
    pub const POWER_ON: Self = Self::power_on();
    pub const COLD: Self = Self::cold();
    pub const WARM: Self = Self::warm();
    pub const PF_FUNCTION: Self = Self::pf_function();
    pub const SOFTWARE: Self = Self::software();

    pub const fn power_on() -> Self {
        Self::of(ResetRequestKind::PowerOn)
    }
    pub const fn cold() -> Self {
        Self::of(ResetRequestKind::Cold)
    }
    pub const fn warm() -> Self {
        Self::of(ResetRequestKind::Warm)
    }
    pub const fn pf_function() -> Self {
        Self::of(ResetRequestKind::PfFunction)
    }
    pub const fn software() -> Self {
        Self::of(ResetRequestKind::Software)
    }
    pub const fn vf_flr(vf_id: u32) -> Self {
        Self {
            kind: ResetRequestKind::VfFlr,
            vf_id,
        }
    }
    const fn of(kind: ResetRequestKind) -> Self {
        Self { kind, vf_id: 0 }
    }

    pub(crate) const fn domain(&self) -> ResetDomains {
        match self.kind {
            ResetRequestKind::PowerOn => ResetDomains::POWER_ON,
            ResetRequestKind::Cold => ResetDomains::COLD,
            ResetRequestKind::Warm => ResetDomains::WARM,
            ResetRequestKind::PfFunction => ResetDomains::FUNCTION,
            ResetRequestKind::VfFlr => ResetDomains::VF_FLR,
            ResetRequestKind::Software => ResetDomains::SOFTWARE,
        }
    }

    pub(crate) const fn matches_scope(&self, s: ResetScope) -> bool {
        match self.kind {
            ResetRequestKind::PfFunction => {
                matches!(s.kind, ResetScopeKind::Global | ResetScopeKind::Pf)
            }
            ResetRequestKind::VfFlr => {
                matches!(s.kind, ResetScopeKind::Vf) && s.vf_id == self.vf_id
            }
            _ => true,
        }
    }
}

// ---------------------------------------------------------------------------
// Access widths and transactions
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RegisterAlignment {
    #[default]
    Natural,
    RegisterBase,
}

/// Access sizes a register accepts, and whether sub-register accesses must
/// start at the register base.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RegisterAccessWidthPolicy {
    /// Bit set per allowed size: 1 → 1, 2 → 2, 4 → 4, 8 → 8.
    pub allowed: u8,
    pub alignment: RegisterAlignment,
}

impl Default for RegisterAccessWidthPolicy {
    fn default() -> Self {
        Self::LEGACY
    }
}

impl RegisterAccessWidthPolicy {
    pub const LEGACY: Self = Self {
        allowed: 15,
        alignment: RegisterAlignment::Natural,
    };
    pub const U8_ONLY: Self = Self::only(1);
    pub const U16_ONLY: Self = Self::only(2);
    pub const U32_ONLY: Self = Self::only(4);
    pub const U64_ONLY: Self = Self::only(8);

    /// One size, and only at the register base.
    pub const fn only(size: u8) -> Self {
        Self {
            allowed: Self::size_bit(size),
            alignment: RegisterAlignment::RegisterBase,
        }
    }

    pub const fn sizes_1_2_4() -> Self {
        Self {
            allowed: 7,
            alignment: RegisterAlignment::Natural,
        }
    }

    pub const fn sizes_4_8() -> Self {
        Self {
            allowed: 12,
            alignment: RegisterAlignment::Natural,
        }
    }

    pub const fn with_alignment(self, alignment: RegisterAlignment) -> Self {
        Self { alignment, ..self }
    }

    /// Bit selecting `size`, or 0 for a size that is not 1, 2, 4 or 8.
    #[inline(always)]
    pub const fn size_bit(size: u8) -> u8 {
        match size {
            1 => 1,
            2 => 2,
            4 => 4,
            8 => 8,
            _ => 0,
        }
    }

    #[inline(always)]
    pub const fn allows(&self, size: u8) -> bool {
        self.allowed & Self::size_bit(size) != 0
    }
}

/// Multi-beat read protocol of one register.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ReadMode {
    /// Every beat reads the register on its own.
    #[default]
    Independent,
    /// Only whole 8-byte words at their natural alignment are legal; other beats are `Unsupported`.
    NativeOnly,
    /// The first beat must cover the low byte and snapshots the whole value; the beat covering the top byte completes.
    LowToHigh,
    /// The first beat must cover the top byte and snapshots the whole value; the beat covering the low byte completes.
    HighToLow,
    /// Each beat reads on its own and latches the value of the window directly above it for the next beat.
    LatchHighOnLowRead,
    /// Each beat reads on its own and latches the value of the window directly below it for the next beat.
    LatchLowOnHighRead,
}

/// Multi-beat write protocol of one register.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum WriteMode {
    /// Every beat writes the register on its own.
    #[default]
    Independent,
    /// Only whole 8-byte words at their natural alignment are legal; other beats are `Unsupported`.
    NativeOnly,
    /// Beats are staged and committed together by the beat covering the top byte.
    LowToHigh,
    /// Beats are staged and committed together by the beat covering the low byte.
    HighToLow,
}

/// Read and write protocol of one register, shared by 64-bit and wide registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TransactionPolicy {
    pub read: ReadMode,
    pub write: WriteMode,
}

impl TransactionPolicy {
    pub const INDEPENDENT: Self = Self {
        read: ReadMode::Independent,
        write: WriteMode::Independent,
    };
    pub const NATIVE_ONLY: Self = Self {
        read: ReadMode::NativeOnly,
        write: WriteMode::NativeOnly,
    };
    pub const LOW_TO_HIGH: Self = Self {
        read: ReadMode::LowToHigh,
        write: WriteMode::LowToHigh,
    };
    pub const HIGH_TO_LOW: Self = Self {
        read: ReadMode::HighToLow,
        write: WriteMode::HighToLow,
    };
    pub const LATCH_HIGH_ON_LOW_READ: Self = Self {
        read: ReadMode::LatchHighOnLowRead,
        write: WriteMode::Independent,
    };
    pub const LATCH_LOW_ON_HIGH_READ: Self = Self {
        read: ReadMode::LatchLowOnHighRead,
        write: WriteMode::Independent,
    };

    pub const fn new(read: ReadMode, write: WriteMode) -> Self {
        Self { read, write }
    }

    /// True when neither direction keeps state between beats.
    #[inline(always)]
    pub const fn independent(&self) -> bool {
        matches!(self.read, ReadMode::Independent) && matches!(self.write, WriteMode::Independent)
    }
}

impl Default for TransactionPolicy {
    fn default() -> Self {
        Self::INDEPENDENT
    }
}

// ---------------------------------------------------------------------------
// Logging and snapshot metadata
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum LogPolicy {
    #[default]
    Normal,
    Trace,
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum SnapshotKind {
    #[default]
    Migratable,
    Derived,
    Transient,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SnapshotMeta {
    pub stable_id: String,
    pub order: Option<u32>,
    pub kind: SnapshotKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutWarning {
    pub code: &'static str,
    pub subject: String,
    pub message: String,
}

/// Serialized layout of one register. Policy and shape checks prevent restoring
/// pending traffic into a register with a different width or protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotLayoutDesc {
    pub stable_id: String,
    pub order: Option<u32>,
    pub start_word: usize,
    pub len_words: usize,
    pub wide_width_bits: u32,
    pub value_width_bits: u32,
    pub dimensions: Vec<u32>,
    pub strides: Vec<u64>,
    pub transaction_read: u32,
    pub transaction_write: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SnapshotSchema {
    pub format_version: u32,
    pub layout_hash: u64,
    pub total_words: usize,
    pub slots: Vec<SnapshotLayoutDesc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SnapshotTransactionState {
    pub element: u64,
    pub has_read_snapshot: bool,
    pub read_source_ok: bool,
    /// Little-limb order. Absent state uses empty vectors; present payloads
    /// hold exactly ceil(register_bits/64) words.
    pub read_snapshot: Vec<RegData>,
    pub write_pending: Vec<RegData>,
    pub write_mask: Vec<RegData>,
    /// Byte window `(offset, size)` a latching read mode armed for the next
    /// beat; its bits are in `read_snapshot`.
    pub latch: Option<(u32, u8)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SnapshotEntityRuntime {
    /// Sparse, ascending element indices. One runtime entry per schema slot.
    pub transactions: Vec<SnapshotTransactionState>,
}

/// Complete register checkpoint: values plus in-flight read/write state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionedSnapshot {
    pub schema: SnapshotSchema,
    pub data: Vec<RegData>,
    pub runtime: Vec<SnapshotEntityRuntime>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisterMetadata {
    pub name: String,
    pub address: u64,
    pub width_bits: u32,
    pub reset_value: RegData,
    pub writable_mask: RegData,
    pub dimensions: Vec<u32>,
    pub strides: Vec<u64>,
    pub reset_domains: ResetDomains,
    pub reset_scope: ResetScope,
    pub access_widths: RegisterAccessWidthPolicy,
    pub log_policy: LogPolicy,
    pub snapshot: SnapshotMeta,
    pub wide_reset_value: WideRegData,
    pub wide_writable_mask: WideRegData,
    pub transaction_policy: TransactionPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LayoutDetail {
    Summary,
    Full,
}
