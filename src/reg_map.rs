//! QEMU Rust 设备寄存器框架。
//!
//! 运行时设计：
//!
//! - 地址通过两级数组页表 O(1) 查找；
//! - 多维 [`RegElementIndex`]、repeat instance 和静态 alias 在初始化阶段预计算；
//! - 动态 identity resolver 只计算运行期确实可能变化的映射；
//! - [`RegNode`] 使用零锁 [`RegisterCell`]，并要求 QEMU BQL 或设备层外部串行化；
//! - 用户回调在节点借用释放后执行，可以 backdoor 访问当前或其他寄存器。
//!
//! 公开回调统一为 `ctx, value, info`：
//!
//! ```rust,ignore
//! regs.CONFIG.on_write(|ctx, old_value, info| {
//!     let vf_id = info.request_id_or_instance();
//!     let array_index = info.index;
//!     let new_value = ctx.regs.CONFIG.at_element(array_index).read();
//!     ctx.handle_config(vf_id, old_value, new_value);
//!     Ok(())
//! });
//! ```
//!
//! [`RegAccessInfo`] 包含原始/解析后地址、size、原始数据、bus data/mask、
//! behavior 前后值、数组坐标、repeat/alias instance 以及 identity 映射信息。
//!
//! [`BitFieldOps`] 为普通整数提供 `get_bit/get_bits/set_bit/set_bits`；
//! [`TypedReg`] 提供对应的 `read_bit/read_bits/write_bit/write_bits` backdoor API。
//!
//! # Safety
//!
//! [`RegisterCell`] 本身不提供线程同步。同一份 [`RegisterMap`] 和寄存器节点的
//! 所有访问必须由 BQL、单设备执行线程或其他外部同步机制串行化。

use std::any::{type_name, TypeId};
use std::cell::{Ref, RefCell, RefMut};
use std::cmp;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::marker::PhantomData;
use std::mem::{self, MaybeUninit};
use std::sync::{Arc, OnceLock, Weak};

pub use hlog::SharedLogger;
use hlog::*;

// [PART 0] 基础设施 & 宏定义 (Infrastructure & Macros)

pub type RegData = u64;

/// 当前公开回调 API 版本。
pub const REGISTER_CALLBACK_API_VERSION: u32 = 8;

pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;
const NAME_CACHE_LIMIT: usize = 4096;

/// `on_read` callback 返回 `Err` 时给 guest 的诊断 magic value。
///
/// 框架不会因为 callback 业务错误向 guest 注入 MMIO fault，以避免 guest 因设备
/// 访问异常直接挂死。magic 在完整寄存器值层生成，再按寄存器宽度和本次访问 lane
/// 自动截取：64-bit 为 `0xDEAD_BEEF_DEAD_BEEF`，32-bit 为 `0xDEAD_BEEF`。
pub const REG_READ_CALLBACK_ERROR_MAGIC: RegData = 0x0;

/// 由 QEMU BQL 或设备层外部串行化保护的零锁可变容器。
///
/// 该类型不执行 OS mutex、原子加锁或 poisoning 处理。它只使用 [`RefCell`] 的
/// 非原子动态借用检查，帮助在开发阶段发现同一寄存器节点的重入可变访问。
///
/// # Safety contract
///
/// 对同一实例的所有访问必须由 QEMU BQL、设备执行线程或其他外部机制串行化。
/// 不允许多个 host 线程在没有外部同步的情况下同时访问同一个实例。
///
/// `Send`/`Sync` 的 unsafe 实现仅用于满足 QEMU 设备对象和回调保存要求，
/// 不代表该类型自身提供线程同步。
#[repr(transparent)]
pub struct RegisterCell<T> {
    inner: RefCell<T>,
}

impl<T> RegisterCell<T> {
    #[inline]
    pub fn new(value: T) -> Self {
        Self {
            inner: RefCell::new(value),
        }
    }

    #[inline]
    pub fn borrow(&self) -> std::cell::Ref<'_, T> {
        self.inner.borrow()
    }

    #[inline]
    pub fn borrow_mut(&self) -> RefMut<'_, T> {
        self.inner.borrow_mut()
    }
}

unsafe impl<T: Send> Send for RegisterCell<T> {}
unsafe impl<T: Send> Sync for RegisterCell<T> {}

#[inline]
fn borrow_node<T>(cell: &RegisterCell<T>) -> Ref<'_, T> {
    cell.borrow()
}

#[inline]
fn borrow_node_mut<T>(cell: &RegisterCell<T>) -> RefMut<'_, T> {
    cell.borrow_mut()
}

/// 寄存器原始整数类型。
///
/// 对 `#[bitsize(32)]` 的 bilge bitfield，`Raw` 是 `u32`；
/// 对 `#[bitsize(64)]`，`Raw` 是 `u64`。框架内部仍统一保存为 [`RegData`]，
/// 但用户 API 不再暴露无意义的 `u64` 强制转换。
pub trait RegisterRaw:
    Copy + Clone + Send + Sync + fmt::Debug + PartialEq + Eq + 'static
{
    const BITS: usize;
    const BYTES: usize;

    fn from_reg_data(value: RegData) -> Self;
    fn into_reg_data(self) -> RegData;

    /// 按当前 raw 类型位宽执行 wrapping 加法。
    ///
    /// 运算先在框架统一的 [`RegData`] 上完成，再经 [`RegisterRaw::from_reg_data`]
    /// 转回实际 raw 类型。对 `u8/u16/u32/u64`（以及对应 signed raw）而言，转换
    /// 会自然保留该类型的低位，从而得到硬件寄存器所需的 modulo `2^N` 语义。
    #[inline]
    fn wrapping_add_u64(self, rhs: u64) -> Self {
        Self::from_reg_data(self.into_reg_data().wrapping_add(rhs))
    }

    /// 按当前 raw 类型位宽执行 wrapping 减法。
    #[inline]
    fn wrapping_sub_u64(self, rhs: u64) -> Self {
        Self::from_reg_data(self.into_reg_data().wrapping_sub(rhs))
    }
}

macro_rules! impl_register_raw_unsigned {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl RegisterRaw for $ty {
                const BITS: usize = <$ty>::BITS as usize;
                const BYTES: usize = mem::size_of::<$ty>();

                #[inline]
                fn from_reg_data(value: RegData) -> Self {
                    value as $ty
                }

                #[inline]
                fn into_reg_data(self) -> RegData {
                    self as RegData
                }
            }
        )+
    };
}

macro_rules! impl_register_raw_signed {
    ($(($signed:ty, $unsigned:ty)),+ $(,)?) => {
        $(
            impl RegisterRaw for $signed {
                const BITS: usize = <$signed>::BITS as usize;
                const BYTES: usize = mem::size_of::<$signed>();

                #[inline]
                fn from_reg_data(value: RegData) -> Self {
                    (value as $unsigned) as $signed
                }

                #[inline]
                fn into_reg_data(self) -> RegData {
                    (self as $unsigned) as RegData
                }
            }
        )+
    };
}

impl_register_raw_unsigned!(u8, u16, u32, u64);
impl_register_raw_signed!((i8, u8), (i16, u16), (i32, u32), (i64, u64));

/// 所有可作为寄存器值的强类型。
///
/// 本 trait 对 bilge 的 [`bilge::Bitsized`] 类型提供 blanket implementation，
/// 因而 `#[bitsize(32)] #[derive(FromBits)] struct Foo { ... }` 无需手写实现：
///
/// - `Foo::Raw == u32`
/// - `<Foo as bilge::Bitsized>::BITS == 32`
/// - `foo.raw()` 返回 `u32`
/// - `Foo::from_raw(raw_u32)` 构造强类型
///
/// 32/64 位原生整数本身也自动满足该 trait。
pub trait RegisterValue:
    bilge::Bitsized + Copy + Clone + Send + Sync + fmt::Debug + 'static
{
    type Raw: RegisterRaw;

    const BYTES: usize;

    fn from_raw(raw: Self::Raw) -> Self;
    fn raw(self) -> Self::Raw;

    #[inline]
    fn from_reg_data(value: RegData) -> Self {
        Self::from_raw(Self::Raw::from_reg_data(value))
    }

    #[inline]
    fn into_reg_data(self) -> RegData {
        self.raw().into_reg_data()
    }
}

impl<T> RegisterValue for T
where
    T: bilge::Bitsized
        + From<<T as bilge::Bitsized>::ArbitraryInt>
        + Into<<T as bilge::Bitsized>::ArbitraryInt>
        + Copy
        + Clone
        + Send
        + Sync
        + fmt::Debug
        + 'static,
    <T as bilge::Bitsized>::ArbitraryInt: RegisterRaw,
{
    type Raw = <T as bilge::Bitsized>::ArbitraryInt;

    const BYTES: usize = <<T as bilge::Bitsized>::ArbitraryInt as RegisterRaw>::BYTES;

    #[inline]
    fn from_raw(raw: Self::Raw) -> Self {
        Self::from(raw)
    }

    #[inline]
    fn raw(self) -> Self::Raw {
        self.into()
    }
}


// [PART 0.3] Framework-native register diagnostics / RegDump

/// 一个寄存器 bitfield 的诊断值。
///
/// `Unsigned` 用于 `bool/uN/u8/u16/u32/u64` 等可稳定转成整数的字段；
/// `Debug` 为自定义字段类型提供兜底显示。该结构只在显式构造 [`RegDump`] 时创建，
/// 不进入正常 MMIO 热路径。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegDumpFieldValue {
    Unsigned { value: u64, width_bits: u8 },
    Debug(String),
}

impl RegDumpFieldValue {
    #[inline]
    pub const fn unsigned(value: u64, width_bits: u8) -> Self {
        Self::Unsigned { value, width_bits }
    }

    #[inline]
    pub const fn boolean(value: bool) -> Self {
        Self::Unsigned {
            value: value as u64,
            width_bits: 1,
        }
    }

    #[inline]
    pub fn debug(value: impl Into<String>) -> Self {
        Self::Debug(value.into())
    }
}

impl fmt::Display for RegDumpFieldValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // 0/1 按硬件寄存器习惯直接打印十进制；其它整数统一用 hex。
            Self::Unsigned { value, .. } if *value <= 1 => write!(f, "{value}"),
            Self::Unsigned { value, .. } => write!(f, "{value:#x}"),
            Self::Debug(value) => f.write_str(value),
        }
    }
}

/// 一个由 `#[easy_regs]` 自动生成的 bitfield 诊断项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegDumpField {
    pub name: &'static str,
    pub value: RegDumpFieldValue,
}

impl RegDumpField {
    #[inline]
    pub const fn unsigned(name: &'static str, value: u64, width_bits: u8) -> Self {
        Self {
            name,
            value: RegDumpFieldValue::unsigned(value, width_bits),
        }
    }

    #[inline]
    pub const fn boolean(name: &'static str, value: bool) -> Self {
        Self {
            name,
            value: RegDumpFieldValue::boolean(value),
        }
    }

    #[inline]
    pub fn debug(name: &'static str, value: impl Into<String>) -> Self {
        Self {
            name,
            value: RegDumpFieldValue::debug(value),
        }
    }
}

/// 寄存器值到字段诊断信息的转换。
///
/// - `#[easy_regs]` 会为每个 `#[bitsize]` register struct 自动实现本 trait；
/// - 原生整数寄存器实现为空字段列表，因此仍可以放入 [`RegDump`]；
/// - 设备代码不应手工实现本 trait。
pub trait RegDumpFields: RegisterValue {
    fn reg_dump_fields(self) -> Vec<RegDumpField>;
}

macro_rules! impl_empty_reg_dump_fields {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl RegDumpFields for $ty {
                #[inline]
                fn reg_dump_fields(self) -> Vec<RegDumpField> {
                    Vec::new()
                }
            }
        )+
    };
}

impl_empty_reg_dump_fields!(u8, u16, u32, u64);
// Non-native `uN` values normally appear as fields inside an `#[easy_regs]`
// register struct; the proc macro handles them there. Top-level raw registers
// use the native unsigned implementations above.

/// 一条已经拍下来的寄存器现场。
///
/// 只保存 owned value，不保存 `&TypedReg` / `&Ctx`，因此可以安全地放进
/// `thiserror` error 并穿过 callback / identity source chain。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegDumpEntry {
    pub name: String,
    pub raw: RegData,
    pub width_bits: u8,
    pub fields: Vec<RegDumpField>,
}

impl RegDumpEntry {
    fn fmt_raw(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.width_bits {
            0..=8 => write!(f, "0x{:02x}", self.raw & 0xff),
            9..=16 => write!(f, "0x{:04x}", self.raw & 0xffff),
            17..=32 => write!(f, "0x{:08x}", self.raw & 0xffff_ffff),
            _ => write!(f, "0x{:016x}", self.raw),
        }
    }
}

/// 框架原生寄存器错误现场。
///
/// 推荐只在错误分支创建，因此 `Vec/String` 分配不会进入正常 MMIO 热路径。
/// `#[easy_regs]` 定义的寄存器会自动展开 bitfield：
///
/// ```text
/// SR_IOV_VF_EN_CTL_OFFSET[3] = 0x00000201 {rsv=0, vf_en_bitmap=1, vfn_offset=0x2}
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegDump {
    entries: Vec<RegDumpEntry>,
}

impl RegDump {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn entries(&self) -> &[RegDumpEntry] {
        &self.entries
    }

    /// 立即抓取一个寄存器 element 的 raw value + typed bitfields。
    ///
    /// `reg.at(i)` / `reg.at_nd(..)` 的 element 坐标会自动体现在名字里。
    pub fn push<T, Ctx, I>(&mut self, reg: &TypedReg<T, Ctx, I>) -> &mut Self
    where
        T: RegisterValue + RegDumpFields,
        I: RegIndexShape,
    {
        let value = reg.backdoor_read();
        self.entries.push(RegDumpEntry {
            name: reg.diagnostic_name(),
            raw: value.into_reg_data(),
            width_bits: <T as bilge::Bitsized>::BITS as u8,
            fields: value.reg_dump_fields(),
        });
        self
    }

    #[inline]
    pub fn with<T, Ctx, I>(mut self, reg: &TypedReg<T, Ctx, I>) -> Self
    where
        T: RegisterValue + RegDumpFields,
        I: RegIndexShape,
    {
        self.push(reg);
        self
    }

    /// 抓取一个数组寄存器的全部 element。标量寄存器等价于抓取自身。
    pub fn push_all<T, Ctx, I>(&mut self, reg: &TypedReg<T, Ctx, I>) -> &mut Self
    where
        T: RegisterValue + RegDumpFields,
        I: RegIndexShape,
    {
        let len = borrow_node(&reg.node).data.len();
        self.push_range(reg, 0..len)
    }

    #[inline]
    pub fn with_all<T, Ctx, I>(mut self, reg: &TypedReg<T, Ctx, I>) -> Self
    where
        T: RegisterValue + RegDumpFields,
        I: RegIndexShape,
    {
        self.push_all(reg);
        self
    }

    /// 批量抓取一个数组寄存器的指定 element range。
    pub fn push_range<T, Ctx, I, R>(&mut self, reg: &TypedReg<T, Ctx, I>, range: R) -> &mut Self
    where
        T: RegisterValue + RegDumpFields,
        I: RegIndexShape,
        R: IntoIterator<Item = usize>,
    {
        for index in range {
            self.push(&reg.at(index));
        }
        self
    }

    #[inline]
    pub fn with_range<T, Ctx, I, R>(mut self, reg: &TypedReg<T, Ctx, I>, range: R) -> Self
    where
        T: RegisterValue + RegDumpFields,
        I: RegIndexShape,
        R: IntoIterator<Item = usize>,
    {
        self.push_range(reg, range);
        self
    }
}

impl fmt::Display for RegDump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.entries.is_empty() {
            return f.write_str("  <no registers>");
        }

        for entry in &self.entries {
            write!(f, "  {} = ", entry.name)?;
            entry.fmt_raw(f)?;

            if !entry.fields.is_empty() {
                f.write_str(" {")?;
                for (index, field) in entry.fields.iter().enumerate() {
                    if index != 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}={}", field.name, field.value)?;
                }
                f.write_str("}")?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

/// 一次性抓取若干 typed register element。
///
/// ```ignore
/// let dump = reg_dump!(
///     state.regs.pf_regs.SR_IOV_CTRL,
///     state.regs.pf_regs.SR_IOV_VF_EN_CTL_OFFSET.at(vf_idx),
/// );
/// ```
#[macro_export]
macro_rules! reg_dump {
    () => {
        $crate::reg_map::RegDump::new()
    };
    ($($reg:expr),+ $(,)?) => {{
        let mut __reg_dump = $crate::reg_map::RegDump::new();
        $(
            __reg_dump.push(&$reg);
        )+
        __reg_dump
    }};
}

// Bit helpers are implemented in `src/bitfield.rs` and re-exported here for
// compatibility with existing `register_framework::reg_map::*` imports.
pub use crate::bitfield::{BitFieldOps, BitWidthExt, EasyFieldInput};

/// 验证并返回寄存器 raw storage 字节宽度。
#[inline]
fn validate_register_value_type<T: RegisterValue>() -> usize {
    let size = T::BYTES;
    let name = type_name::<T>();

    assert!(
        matches!(size, 1 | 2 | 4 | 8),
        "Register value type {name} must use an 8/16/32/64-bit raw type; actual size is {size}"
    );
    assert!(
        <T as bilge::Bitsized>::BITS <= 64,
        "Register value type {name} has {} bits; maximum supported width is 64",
        <T as bilge::Bitsized>::BITS
    );
    size
}

#[inline]
fn regdata_to_value<T: RegisterValue>(raw: RegData) -> T {
    T::from_reg_data(raw)
}

#[inline]
fn value_to_regdata<T: RegisterValue>(value: &T) -> RegData {
    (*value).into_reg_data()
}

#[inline]
fn mask_for_bytes(size: usize) -> RegData {
    match size {
        0 => 0,
        1..=7 => (1u64 << (size * 8)) - 1,
        8 => !0,
        _ => !0,
    }
}

#[inline]
fn checked_dims_product(dims: &[usize]) -> Option<usize> {
    dims.iter().try_fold(1usize, |acc, &dim| acc.checked_mul(dim))
}

/// 事件中内联保存的最大寄存器数组维数。
///
/// 实际硬件寄存器通常不超过 2～4 维。固定数组让读写事件继续保持 `Copy`，
/// 避免每次 MMIO 为坐标分配堆内存。创建超过该维数的节点会立即报错。
pub const MAX_REG_DIMS: usize = 8;

/// 一个寄存器数组元素的完整逻辑索引。
///
/// `linear()` 返回线性索引；`coordinates()` 返回声明 `multistride` 时的真实
/// 多维坐标。外层 repeat/aperture 实例号位于 [`RegAccessInfo::source_instance`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RegElementIndex {
    linear: u32,
    rank: u8,
    coordinates: [u32; MAX_REG_DIMS],
}

impl RegElementIndex {
    pub fn from_dims(dims: &[usize], linear: usize) -> Self {
        assert!(!dims.is_empty(), "register dimensions must not be empty");
        assert!(dims.len() <= MAX_REG_DIMS, "register rank exceeds MAX_REG_DIMS");
        assert!(dims.iter().all(|&dim| dim != 0), "register dimensions must not contain zero");
        let total = checked_dims_product(dims).expect("register dimension product overflow");
        assert!(linear < total, "register linear index exceeds declared dimensions");

        let mut coordinates = [0u32; MAX_REG_DIMS];
        let mut remainder = linear;
        for dimension in (0..dims.len()).rev() {
            coordinates[dimension] = u32::try_from(remainder % dims[dimension])
                .expect("register coordinate exceeds u32");
            remainder /= dims[dimension];
        }

        Self {
            linear: u32::try_from(linear).expect("register linear index exceeds u32"),
            rank: dims.len() as u8,
            coordinates,
        }
    }

    pub fn linear(self) -> u32 {
        self.linear
    }

    pub fn rank(self) -> usize {
        self.rank as usize
    }

    pub fn coordinates(&self) -> &[u32] {
        &self.coordinates[..self.rank()]
    }

    pub fn dimension(self, dimension: usize) -> Option<u32> {
        if dimension < self.rank() {
            Some(self.coordinates[dimension])
        } else {
            None
        }
    }

    pub fn as_1d(self) -> Option<u32> {
        if self.rank == 1 {
            Some(self.coordinates[0])
        } else {
            None
        }
    }

    pub fn as_2d(self) -> Option<(u32, u32)> {
        if self.rank == 2 {
            Some((self.coordinates[0], self.coordinates[1]))
        } else {
            None
        }
    }

    pub fn as_3d(self) -> Option<(u32, u32, u32)> {
        if self.rank == 3 {
            Some((
                self.coordinates[0],
                self.coordinates[1],
                self.coordinates[2],
            ))
        } else {
            None
        }
    }
}

/// 编译期寄存器数组维度标记。
///
/// 新属性式 `register_bundle!` 会根据 `array.dimensions` 的元素个数自动选择
/// `Index1D`～`Index8D`。底层 `RegAccessInfo` 仍保存统一的
/// [`RegElementIndex`]，只有进入强类型 [`TypedReg`] 回调时才包装成对应维度视图。
pub trait RegIndexShape: Clone + Copy + Send + Sync + 'static {
    /// `Some(rank)` 表示编译期固定维数；`None` 仅供旧/动态 API 使用。
    const RANK: Option<usize>;
}

macro_rules! define_reg_index_shapes {
    ($(($name:ident, $rank:expr)),+ $(,)?) => {
        $(
            #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
            pub struct $name;

            impl RegIndexShape for $name {
                const RANK: Option<usize> = Some($rank);
            }
        )+
    };
}

define_reg_index_shapes!(
    (Index1D, 1),
    (Index2D, 2),
    (Index3D, 3),
    (Index4D, 4),
    (Index5D, 5),
    (Index6D, 6),
    (Index7D, 7),
    (Index8D, 8),
);

/// 旧式表达式 DSL / 手工动态 multistride API 的维度标记。
///
/// 新代码优先使用编译期固定的 `Index1D`～`Index8D`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DynamicIndex;

impl RegIndexShape for DynamicIndex {
    const RANK: Option<usize> = None;
}

/// `RegElementIndex` 的零成本强类型视图。
///
/// 对编译期固定维数的寄存器，`get()` 的返回类型由寄存器声明决定，而不是由业务
/// callback 再做运行时选择。
#[derive(Clone, Copy)]
pub struct TypedRegElementIndex<'a, I: RegIndexShape> {
    raw: &'a RegElementIndex,
    _marker: PhantomData<I>,
}

impl<'a, I: RegIndexShape> TypedRegElementIndex<'a, I> {
    #[inline(always)]
    const fn new(raw: &'a RegElementIndex) -> Self {
        Self {
            raw,
            _marker: PhantomData,
        }
    }

    #[inline(always)]
    pub fn raw(self) -> RegElementIndex {
        *self.raw
    }

    #[inline(always)]
    pub fn linear(self) -> u32 {
        self.raw.linear()
    }

    #[inline(always)]
    pub fn rank(self) -> usize {
        self.raw.rank()
    }

    #[inline(always)]
    pub fn coordinates(self) -> &'a [u32] {
        self.raw.coordinates()
    }

    #[inline(always)]
    pub fn dimension(self, dimension: usize) -> Option<u32> {
        self.raw.dimension(dimension)
    }

    // 兼容旧业务代码；新代码优先使用静态维度 `get()`。
    #[inline(always)]
    pub fn as_1d(self) -> Option<u32> {
        self.raw.as_1d()
    }

    #[inline(always)]
    pub fn as_2d(self) -> Option<(u32, u32)> {
        self.raw.as_2d()
    }

    #[inline(always)]
    pub fn as_3d(self) -> Option<(u32, u32, u32)> {
        self.raw.as_3d()
    }
}

impl<'a, I: RegIndexShape> From<TypedRegElementIndex<'a, I>> for RegElementIndex {
    #[inline(always)]
    fn from(value: TypedRegElementIndex<'a, I>) -> Self {
        value.raw()
    }
}

macro_rules! impl_typed_index_get {
    ($shape:ty, $ret:ty, $body:expr) => {
        impl<'a> TypedRegElementIndex<'a, $shape> {
            #[inline(always)]
            pub fn get(self) -> $ret {
                debug_assert_eq!(
                    self.raw.rank(),
                    <$shape as RegIndexShape>::RANK.unwrap(),
                    "typed register index rank invariant violated",
                );
                ($body)(self.raw)
            }
        }
    };
}

impl_typed_index_get!(Index1D, u32, |raw: &RegElementIndex| raw.coordinates[0]);
impl_typed_index_get!(Index2D, (u32, u32), |raw: &RegElementIndex| (
    raw.coordinates[0], raw.coordinates[1]
));
impl_typed_index_get!(Index3D, (u32, u32, u32), |raw: &RegElementIndex| (
    raw.coordinates[0], raw.coordinates[1], raw.coordinates[2]
));
impl_typed_index_get!(Index4D, (u32, u32, u32, u32), |raw: &RegElementIndex| (
    raw.coordinates[0], raw.coordinates[1], raw.coordinates[2], raw.coordinates[3]
));
impl_typed_index_get!(Index5D, (u32, u32, u32, u32, u32), |raw: &RegElementIndex| (
    raw.coordinates[0], raw.coordinates[1], raw.coordinates[2], raw.coordinates[3],
    raw.coordinates[4]
));
impl_typed_index_get!(Index6D, (u32, u32, u32, u32, u32, u32), |raw: &RegElementIndex| (
    raw.coordinates[0], raw.coordinates[1], raw.coordinates[2], raw.coordinates[3],
    raw.coordinates[4], raw.coordinates[5]
));
impl_typed_index_get!(Index7D, (u32, u32, u32, u32, u32, u32, u32), |raw: &RegElementIndex| (
    raw.coordinates[0], raw.coordinates[1], raw.coordinates[2], raw.coordinates[3],
    raw.coordinates[4], raw.coordinates[5], raw.coordinates[6]
));
impl_typed_index_get!(Index8D, (u32, u32, u32, u32, u32, u32, u32, u32), |raw: &RegElementIndex| (
    raw.coordinates[0], raw.coordinates[1], raw.coordinates[2], raw.coordinates[3],
    raw.coordinates[4], raw.coordinates[5], raw.coordinates[6], raw.coordinates[7]
));

#[macro_export]
macro_rules! modify_reg {
    // 连招模式：保持原调用形式，但内部变为真正的单次可变借用 read-modify-write。
    ($reg:expr, $( $method:ident ( $($arg:expr),* ) ),+ $(,)? ) => {{
        let _r = &$reg;
        _r.backdoor_modify(|_val| {
            $(
                _val.$method($($arg),*);
            )+
        });
    }};

    // 代码块模式。
    ($reg:expr, $var:ident => $body:block) => {{
        let _r = &$reg;
        _r.backdoor_modify(|$var| $body);
    }};
}

// [PART 1] 核心行为定义 (Register Behaviors)

pub type WriteBehavior = Arc<dyn Fn(RegData, RegData, RegData) -> RegData + Send + Sync>;
pub type ReadBehavior = Arc<dyn Fn(&mut RegData, RegData) -> RegData + Send + Sync>;

/// 一次访问最多保存的具名 coordinate/derived 字段数量。
///
/// 字段存储在固定数组中，不会在 MMIO 热路径上分配堆内存。一个访问组通常只需要
/// 1～4 个字段；16 个槽位足以覆盖多级 queue/pool/core 等映射。
pub const MAX_REG_ACCESS_FIELDS: usize = 16;

/// `RegAccessInfo` 中具名访问字段的类型标记。
///
/// 标记类型本身是零大小类型；实际值类型由 [`Value`](RegAccessField::Value) 指定。
/// 推荐通过 [`register_access_fields!`](crate::register_access_fields) 声明：
///
/// ```rust,ignore
/// register_access_fields! {
///     pub VlPool: u32;
///     pub LPool: u32;
/// }
/// ```
pub trait RegAccessField: 'static {
    type Value: RegisterRaw;
    const NAME: &'static str;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RegAccessStoredField {
    type_id: TypeId,
    /// 由 `RegAccessField::NAME` 提供的稳定诊断名称。
    name: &'static str,
    value: RegData,
    /// 当该字段来自某个寄存器数组 coordinate，记录它对应的维度。
    ///
    /// `access_groups` 的 derive 结果会继承 passthrough coordinate 的维度，
    /// 从而可以在 callback/read/write 之前真正重定向到映射后的物理 element。
    source_dimension: Option<u8>,
}

/// `RegAccessInfo` 内部使用的固定容量具名字段集合。
#[derive(Clone, Copy)]
pub struct RegAccessFieldSet {
    entries: [MaybeUninit<RegAccessStoredField>; MAX_REG_ACCESS_FIELDS],
    len: usize,
}

impl Default for RegAccessFieldSet {
    #[inline]
    fn default() -> Self {
        Self {
            entries: [MaybeUninit::uninit(); MAX_REG_ACCESS_FIELDS],
            len: 0,
        }
    }
}

impl fmt::Debug for RegAccessFieldSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entries: [Option<RegAccessStoredField>; MAX_REG_ACCESS_FIELDS] =
            std::array::from_fn(|index| self.initialized().get(index).copied());
        f.debug_struct("RegAccessFieldSet").field("entries", &entries).finish()
    }
}

impl PartialEq for RegAccessFieldSet {
    fn eq(&self, other: &Self) -> bool {
        self.initialized() == other.initialized()
    }
}

impl Eq for RegAccessFieldSet {}

impl RegAccessFieldSet {
    #[inline]
    fn initialized(&self) -> &[RegAccessStoredField] {
        // Each insertion writes the next slot before incrementing len. No slots are removed.
        unsafe { std::slice::from_raw_parts(self.entries.as_ptr().cast(), self.len) }
    }

    #[inline]
    fn initialized_mut(&mut self) -> &mut [RegAccessStoredField] {
        // The same initialized prefix is exclusively borrowed through &mut self.
        unsafe { std::slice::from_raw_parts_mut(self.entries.as_mut_ptr().cast(), self.len) }
    }

    #[inline]
    fn get_raw<F: RegAccessField>(&self) -> Option<RegData> {
        let type_id = TypeId::of::<F>();
        self.initialized()
            .iter()
            .find(|entry| entry.type_id == type_id)
            .map(|entry| entry.value)
    }

    #[inline]
    fn source_dimension<F: RegAccessField>(&self) -> Option<u8> {
        let type_id = TypeId::of::<F>();
        self.initialized()
            .iter()
            .find(|entry| entry.type_id == type_id)
            .and_then(|entry| entry.source_dimension)
    }

    fn insert_raw<F: RegAccessField>(
        &mut self,
        value: RegData,
        category: &'static str,
    ) -> RegAccessDeriveResult<()> {
        self.insert_raw_with_dimension::<F>(value, category, None)
    }

    fn insert_raw_with_dimension<F: RegAccessField>(
        &mut self,
        value: RegData,
        category: &'static str,
        source_dimension: Option<u8>,
    ) -> RegAccessDeriveResult<()> {
        let type_id = TypeId::of::<F>();

        if let Some(existing) = self
            .initialized_mut()
            .iter_mut()
            .find(|entry| entry.type_id == type_id)
        {
            if existing.value != value {
                return Err(RegAccessDeriveError::device_error(format!(
                    "{category} field {} received conflicting values {:#x} and {:#x}",
                    F::NAME,
                    existing.value,
                    value,
                )));
            }
            if let (Some(old_dimension), Some(new_dimension)) =
                (existing.source_dimension, source_dimension)
            {
                if old_dimension != new_dimension {
                    return Err(RegAccessDeriveError::device_error(format!(
                        "{category} field {} was bound to conflicting dimensions {} and {}",
                        F::NAME,
                        old_dimension,
                        new_dimension,
                    )));
                }
            }
            if existing.source_dimension.is_none() {
                existing.source_dimension = source_dimension;
            }
            return Ok(());
        }

        let Some(slot) = self.entries.get_mut(self.len) else {
            return Err(RegAccessDeriveError::device_error(format!(
                "{category} field capacity {} exceeded while inserting {}",
                MAX_REG_ACCESS_FIELDS,
                F::NAME,
            )));
        };

        slot.write(RegAccessStoredField {
            type_id,
            name: F::NAME,
            value,
            source_dimension,
        });
        self.len += 1;
        Ok(())
    }
}

/// 访问字段派生失败。
///
/// `result` 会直接映射成结构化 MMIO/QEMU `MemTxResult`，因此映射表缺项通常应返回
/// [`AccessError`](RegMemTxResult::AccessError)，而 DSL 配置错误应返回
/// [`DeviceError`](RegMemTxResult::DeviceError)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegAccessDeriveError {
    pub result: RegMemTxResult,
    pub message: String,
}

impl RegAccessDeriveError {
    pub fn new(result: RegMemTxResult, message: impl Into<String>) -> Self {
        Self {
            result,
            message: message.into(),
        }
    }

    pub fn access_error(message: impl Into<String>) -> Self {
        Self::new(RegMemTxResult::AccessError, message)
    }

    pub fn device_error(message: impl Into<String>) -> Self {
        Self::new(RegMemTxResult::DeviceError, message)
    }

    fn with_rule(mut self, rule: &str) -> Self {
        self.message = format!("access derivation {rule} failed: {}", self.message);
        self
    }
}

impl fmt::Display for RegAccessDeriveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RegAccessDeriveError {}

pub type RegAccessDeriveResult<T> = Result<T, RegAccessDeriveError>;

/// 一次寄存器 MMIO 访问的完整上下文。
///
/// 该结构只包含定长、无堆分配的运行时数据，并通过引用传入用户回调。地址解析、
/// 数组坐标和静态 alias 信息均复用框架已有结果，不会为了构造 `RegAccessInfo`
/// 再次执行地址查找或坐标除法。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegAccessInfo {
    /// 本次事务方向。
    pub kind: RegTransactionKind,
    /// 软件发起访问时传给 RegisterMap 的原始地址。
    pub address: u64,
    /// 完成静态 alias、但尚未执行动态 identity redirect 时的中间地址。
    pub alias_resolved_address: u64,
    /// 完成静态 alias 和动态 identity redirect 后的最终目标地址。
    pub resolved_address: u64,
    /// 访问大小，单位为字节。有效值为 1、2、4、8。
    pub size: u8,
    /// 当前访问在完整寄存器中的 byte offset。
    pub internal_byte_offset: u8,
    /// 软件原始地址命中的寄存器数组 element。access-group 映射不会修改它。
    pub request_index: RegElementIndex,
    /// 最终实际访问的物理寄存器 element。
    ///
    /// 未发生 access-group element remap 时等于 `request_index`；例如
    /// `VlPool -> LPool` 后，这里会指向实际的 `LPool` element。
    pub index: RegElementIndex,

    /// 写事务入口收到的、尚未平移到完整寄存器 lane 的原始数据；读事务为 0。
    pub raw_data: RegData,
    /// 平移到完整寄存器 bit 位置后的总线数据；读事务为 0。
    pub bus_data: RegData,
    /// 本次事务覆盖的完整寄存器 bit mask。
    pub bus_mask: RegData,
    /// behavior 执行前 backing storage 中的完整寄存器值。
    pub stored_before: RegData,
    /// behavior 执行后 backing storage 中的完整寄存器值。
    pub stored_after: RegData,

    /// 静态 alias/routed-alias 路径；直接访问为 [`AccessRoute::DIRECT`]。
    pub route: AccessRoute,
    /// 本次静态 alias 路径最终生效的访问策略。
    pub alias_access_policy: AliasAccessPolicy,
    /// routed alias 或 repeat aperture 在布局中携带的静态实例号。
    pub source_instance: Option<u32>,
    /// 软件发起访问时由 identity window 解码出的原始 ID。
    /// 对 VF aperture，通常就是软件访问的 `sys_vf`。
    pub request_id: Option<u32>,
    /// identity resolver remap 后设备内部最终使用的 ID。
    /// resolver 成功后设备内部最终使用的 ID；对 VF 通常就是 `my_vf`。
    pub resolved_id: Option<u32>,
    /// identity domain；未命中 identity window 时为 None。
    pub identity_domain: Option<u32>,
    /// identity remap 模式。
    pub identity_mode: Option<IdentityRemapMode>,
    /// identity 是从原始 bus 地址还是静态 alias 后地址命中的。
    pub identity_source: Option<IdentityAddressSource>,
    /// 当前为本次访问生成 index/mapped 语义的 access group 名称。
    ///
    /// 该字段由 DSL 自动填写，仅用于诊断；业务回调不需要手工传入规则名。
    pub access_group: Option<&'static str>,
    /// 由 access group 为寄存器数组下标赋予的具名语义。
    pub index_fields: RegAccessFieldSet,
    /// 根据 identity、coordinate 和设备运行时状态派生出的具名字段。
    pub mapped_fields: RegAccessFieldSet,

    /// 本次访问是否经过静态 alias。
    pub is_alias: bool,
}

impl RegAccessInfo {

    /// 获取地址路径中最适合作为“来源实例”的 ID。
    ///
    /// identity ID 的语义比静态 routed-alias instance 更明确，因此优先返回
    /// `request_id`；未命中 identity 时再返回 `source_instance`。
    #[inline]
    pub const fn request_id_or_instance(&self) -> Option<u32> {
        match self.request_id {
            Some(id) => Some(id),
            None => self.source_instance,
        }
    }

    #[inline]
    pub const fn was_identity_remapped(&self) -> bool {
        match (self.request_id, self.resolved_id) {
            (Some(source), Some(effective)) => source != effective,
            _ => false,
        }
    }

    /// 读取当前访问中由 DSL `coordinates { ... }` 命名的寄存器数组下标。
    ///
    /// 例如 DSL 中声明 `VlPool = index[0]` 后，业务回调可直接：
    /// `let vl_pool = info.index_as::<VlPool>()?;`。
    ///
    /// 调用方不需要传 access-group 名称；失败诊断会自动使用 `access_group`。
    #[inline]
    pub fn index_as<F: RegAccessField>(&self) -> RegAccessDeriveResult<F::Value> {
        self.index_fields
            .get_raw::<F>()
            .map(F::Value::from_reg_data)
            .ok_or_else(|| {
                RegAccessDeriveError::device_error(format!(
                    "access group {} did not provide index field {} (bus={:#x}, resolved={:#x})",
                    self.access_group.unwrap_or("<none>"),
                    F::NAME,
                    self.address,
                    self.resolved_address,
                ))
            })
    }

    /// 读取当前访问中由 DSL `derive { ... }` / resolver 产生的映射结果。
    ///
    /// 例如 `VlPool -> LPool` 映射完成后：
    /// `let l_pool = info.mapped_as::<LPool>()?;`。
    ///
    /// DSL `derive` 的 mapped 字段同时用于 callback 语义和物理 element 路由。
    /// 例如 `VlPool -> LPool` 会让后续 backing/read/write 实际访问 `LPool` 对应 element。
    /// 它不是静态 MMIO alias 地址转换；原始软件 coordinate 仍可通过 `index_as` 获取。
    #[inline]
    pub fn mapped_as<F: RegAccessField>(&self) -> RegAccessDeriveResult<F::Value> {
        self.mapped_fields
            .get_raw::<F>()
            .map(F::Value::from_reg_data)
            .ok_or_else(|| {
                RegAccessDeriveError::device_error(format!(
                    "access group {} did not provide mapped field {} (bus={:#x}, resolved={:#x})",
                    self.access_group.unwrap_or("<none>"),
                    F::NAME,
                    self.address,
                    self.resolved_address,
                ))
            })
    }

    /// 返回软件发起访问时携带的原始 identity ID。
    ///
    /// 对 VF aperture，最常见的语义就是软件访问的 `sys_vf`。
    /// 例如软件访问 VF3，则 `request_id() == Ok(3)`。
    #[inline]
    pub fn request_id(&self) -> RegAccessDeriveResult<u32> {
        self.request_id.ok_or_else(|| {
            RegAccessDeriveError::device_error(format!(
                "access has no request identity id (bus={:#x}, route={:?})",
                self.address,
                self.route,
            ))
        })
    }

    /// 返回 identity remap 后设备内部最终使用的 ID。
    ///
    /// - 无 remap：软件访问 VF3，则 `request_id=3, resolved_id=3`；
    /// - 有 remap：若 `sys_vf3 -> my_vf6`，则 `request_id=3, resolved_id=6`。
    ///
    /// 因此业务逻辑通常应使用 `resolved_id()`，只有需要知道软件原始访问
    /// 哪个 VF 时才使用 `request_id()`。
    #[inline]
    pub fn resolved_id(&self) -> RegAccessDeriveResult<u32> {
        self.resolved_id.ok_or_else(|| {
            RegAccessDeriveError::device_error(format!(
                "access has no resolved identity id (bus={:#x}, route={:?})",
                self.address,
                self.route,
            ))
        })
    }

    /// 当前访问是否命中了任意 identity window。
    ///
    /// 框架本身不把 identity domain 强行命名为 VF；设备若把某个 domain 定义为 VF，
    /// 应优先使用 `is_identity_domain(IDENTITY_DOMAIN_VF)` 判断来源。
    #[inline]
    pub const fn has_identity(&self) -> bool {
        self.identity_domain.is_some()
    }

    #[inline]
    pub fn is_identity_domain(&self, domain: u32) -> bool {
        self.identity_domain == Some(domain)
    }

    /// DSL/runtime 内部接口：写入具名 coordinate。
    #[doc(hidden)]
    pub fn set_index_field<F: RegAccessField>(
        &mut self,
        value: F::Value,
    ) -> RegAccessDeriveResult<()> {
        self.index_fields
            .insert_raw::<F>(value.into_reg_data(), "coordinate")
    }

    /// DSL/runtime 内部接口：写入具名 coordinate，并记录它对应的数组维度。
    #[doc(hidden)]
    pub fn set_index_field_at_dimension<F: RegAccessField>(
        &mut self,
        value: F::Value,
        dimension: usize,
    ) -> RegAccessDeriveResult<()> {
        if dimension >= MAX_REG_DIMS {
            return Err(RegAccessDeriveError::device_error(format!(
                "coordinate field {} uses dimension {}, exceeding MAX_REG_DIMS {}",
                F::NAME,
                dimension,
                MAX_REG_DIMS,
            )));
        }
        self.index_fields.insert_raw_with_dimension::<F>(
            value.into_reg_data(),
            "coordinate",
            Some(dimension as u8),
        )
    }

    /// DSL/runtime 内部接口：写入仅作为 metadata 使用的派生字段。
    ///
    /// 直接调用该接口不会改变最终物理 element；DSL `derive` 使用
    /// `set_mapped_field_from_coordinate`，会自动继承源 coordinate 维度并参与路由。
    #[doc(hidden)]
    pub fn set_mapped_field<F: RegAccessField>(
        &mut self,
        value: F::Value,
    ) -> RegAccessDeriveResult<()> {
        self.mapped_fields
            .insert_raw::<F>(value.into_reg_data(), "derived")
    }

    /// DSL/runtime 内部接口：写入派生字段，并声明它替换哪个源 coordinate。
    #[doc(hidden)]
    pub fn set_mapped_field_from_coordinate<Output, Source>(
        &mut self,
        value: Output::Value,
    ) -> RegAccessDeriveResult<()>
    where
        Output: RegAccessField,
        Source: RegAccessField,
    {
        let dimension = self
            .index_fields
            .source_dimension::<Source>()
            .ok_or_else(|| {
                RegAccessDeriveError::device_error(format!(
                    "mapped field {} cannot route from coordinate {} because its source dimension is unknown",
                    Output::NAME,
                    Source::NAME,
                ))
            })?;

        self.mapped_fields.insert_raw_with_dimension::<Output>(
            value.into_reg_data(),
            "derived",
            Some(dimension),
        )
    }

    #[inline]
    pub const fn is_read(&self) -> bool {
        matches!(self.kind, RegTransactionKind::Read)
    }

    #[inline]
    pub const fn is_write(&self) -> bool {
        matches!(self.kind, RegTransactionKind::Write)
    }
}

/// 传给强类型寄存器 callback 的访问上下文视图。
///
/// 除 `index/request_index` 外，其余字段和方法通过 `Deref<Target = RegAccessInfo>`
/// 原样暴露，因此现有的 `info.resolved_id()?`、`info.mapped_as::<T>()?` 等调用
/// 不需要改写。
#[derive(Clone, Copy)]
pub struct TypedRegAccessInfo<'a, I: RegIndexShape> {
    pub request_index: TypedRegElementIndex<'a, I>,
    pub index: TypedRegElementIndex<'a, I>,
    raw: &'a RegAccessInfo,
}

impl<'a, I: RegIndexShape> TypedRegAccessInfo<'a, I> {
    #[inline(always)]
    pub fn new(raw: &'a RegAccessInfo) -> Self {
        Self {
            request_index: TypedRegElementIndex::new(&raw.request_index),
            index: TypedRegElementIndex::new(&raw.index),
            raw,
        }
    }

    #[inline(always)]
    pub fn raw(&self) -> &'a RegAccessInfo {
        self.raw
    }
}

impl<I: RegIndexShape> std::ops::Deref for TypedRegAccessInfo<'_, I> {
    type Target = RegAccessInfo;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.raw
    }
}

/// 用户读回调。
///
/// `value` 是 behavior 计算出的完整寄存器返回值；回调返回值就是当前 MMIO read
/// 的完整返回值。`info` 的生命周期仅覆盖这次同步回调。
pub type ReadCallback<Ctx> = Arc<
    dyn Fn(
            &mut Ctx,
            RegData,
            &RegAccessInfo,
        ) -> Result<RegData, RegCallbackError>
        + Send
        + Sync,
>;

type ReadValueCallback<Ctx> = Arc<dyn Fn(&mut Ctx, RegData) -> RegCallbackResult<RegData> + Send + Sync>;
type ReadScalarCallback<Ctx> =
    Arc<dyn Fn(&mut Ctx, RegData, ScalarReadContext) -> RegCallbackResult<RegData> + Send + Sync>;

/// 只包含常用标量回调字段的访问上下文。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarReadContext {
    pub address: u64,
    pub resolved_address: u64,
    pub linear_index: u32,
    pub stored_before: u64,
}

enum ReadShortcut<Ctx> {
    Value(ReadValueCallback<Ctx>),
    Scalar(ReadScalarCallback<Ctx>),
}

impl<Ctx> Clone for ReadShortcut<Ctx> {
    fn clone(&self) -> Self {
        match self {
            Self::Value(call) => Self::Value(Arc::clone(call)),
            Self::Scalar(call) => Self::Scalar(Arc::clone(call)),
        }
    }
}

struct ReadShortcutBinding<Ctx> {
    owner: ReadCallback<Ctx>,
    call: ReadShortcut<Ctx>,
}

struct FrozenReadBindings<Ctx> {
    read: Option<ReadCallback<Ctx>>,
    shortcut: Option<ReadShortcut<Ctx>>,
    complete: Option<WriteCallback<Ctx>>,
}

/// 框架内部写回调。
///
/// `RegAccessInfo` 通过引用传递，避免在每次写回调前复制完整访问上下文。
#[doc(hidden)]
pub type WriteCallback<Ctx> = Arc<
    dyn Fn(
            &mut Ctx,
            RegData,
            &RegAccessInfo,
        ) -> Result<(), RegCallbackError>
        + Send
        + Sync,
>;

/// 全局 MMIO 访问前置检查回调。
///
/// 执行时机固定为：
///
/// `decode -> alias/identity/route -> access-group mapping -> pre_access -> real access -> on_read/on_write`
///
/// 因此回调看到的 [`RegAccessInfo`] 已经包含最终 route、`request_id` / `resolved_id`
/// 以及映射后的 `index`，但此时尚未执行寄存器 read/write behavior，也没有提交
/// backing-store 修改。
///
/// `Err` 表示本次设备语义上的访问被拒绝：
/// - read：不产生 MMIO fault，返回 [`REG_READ_CALLBACK_ERROR_MAGIC`] 对应访问宽度的值；
/// - write：忽略本次写入，并向 QEMU 返回成功事务。
pub type PreAccessCallback<Ctx> = Arc<
    dyn Fn(&mut Ctx, &RegAccessInfo) -> RegCallbackResult<()> + Send + Sync,
>;


/// 在寄存器 behavior 和 backing-store 修改前执行的访问字段派生回调。
pub type AccessDerivationCallback<Ctx> = Arc<
    dyn Fn(&mut Ctx, &mut RegAccessInfo) -> RegAccessDeriveResult<()> + Send + Sync,
>;

struct AccessDerivationRule<Ctx> {
    name: String,
    /// DSL 安装的静态 access-group 名称，用于写入 RegAccessInfo 供错误诊断。
    diagnostic_name: Option<&'static str>,
    callback: AccessDerivationCallback<Ctx>,
}

impl<Ctx> Clone for AccessDerivationRule<Ctx> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            diagnostic_name: self.diagnostic_name,
            callback: Arc::clone(&self.callback),
        }
    }
}

/// 动态访问身份解析回调。
///
/// 回调在任何目标节点可变借用之前执行，因此可以安全地通过 [`TypedReg::backdoor_read_raw`]
/// 读取 PF 中的 VF 映射寄存器。不要在回调中递归调用同一个 [`RegisterMap`] 的
/// `mmio_read*` / `mmio_write*`，否则会形成访问递归。
pub type IdentityResolverCallback<Ctx> = Arc<
    dyn Fn(&mut Ctx, IdentityResolveRequest) -> IdentityResolveResult + Send + Sync,
>;


// [PART 1.1] 事务型访问、结构化 MMIO 结果与 QEMU MemTxResult 适配

/// 一次寄存器总线事务的方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegTransactionKind {
    Read,
    Write,
}

/// 框架内部的结构化 MMIO 结果。
///
/// 该枚举可以无依赖地映射到 QEMU `MemTxResult`：
///
/// - [`RegMemTxResult::Ok`] / [`RegMemTxResult::Ignored`] -> `MEMTX_OK`；
/// - [`RegMemTxResult::DecodeError`] -> `MEMTX_DECODE_ERROR`；
/// - [`RegMemTxResult::AccessError`] -> `MEMTX_ACCESS_ERROR`；
/// - [`RegMemTxResult::Unsupported`] / [`RegMemTxResult::DeviceError`] -> `MEMTX_ERROR`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegMemTxResult {
    Ok,
    /// 硬件定义为成功接收但不产生状态变化，例如写只读 alias。
    Ignored,
    DecodeError,
    AccessError,
    Unsupported,
    DeviceError,
}

/// QEMU `MemTxResult` 的稳定 bit 值。
///
/// 框架不直接依赖某个 QEMU Rust binding crate，因此暴露 bit 值和泛型映射函数。
/// 设备侧可把返回值转换成自己绑定中的 `MemTxResult`。
pub const QEMU_MEMTX_OK: u32 = 0;
pub const QEMU_MEMTX_ERROR: u32 = 1;
pub const QEMU_MEMTX_DECODE_ERROR: u32 = 2;
pub const QEMU_MEMTX_ACCESS_ERROR: u32 = 4;

impl RegMemTxResult {
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Ok | Self::Ignored)
    }

    pub const fn qemu_memtx_result_bits(self) -> u32 {
        match self {
            Self::Ok | Self::Ignored => QEMU_MEMTX_OK,
            Self::DecodeError => QEMU_MEMTX_DECODE_ERROR,
            Self::AccessError => QEMU_MEMTX_ACCESS_ERROR,
            Self::Unsupported | Self::DeviceError => QEMU_MEMTX_ERROR,
        }
    }

    /// 不要求 QEMU binding 提供特定构造函数的泛型映射器。
    pub fn map_qemu<T>(self, ok: T, error: T, decode_error: T, access_error: T) -> T {
        match self {
            Self::Ok | Self::Ignored => ok,
            Self::DecodeError => decode_error,
            Self::AccessError => access_error,
            Self::Unsupported | Self::DeviceError => error,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegMmioReadResult {
    pub value: RegData,
    pub result: RegMemTxResult,
}

impl RegMmioReadResult {
    pub const fn ok(value: RegData) -> Self {
        Self {
            value,
            result: RegMemTxResult::Ok,
        }
    }

    pub const fn failed(value: RegData, result: RegMemTxResult) -> Self {
        Self { value, result }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegMmioWriteResult {
    pub result: RegMemTxResult,
}

impl RegMmioWriteResult {
    pub const fn ok() -> Self {
        Self {
            result: RegMemTxResult::Ok,
        }
    }

    pub const fn ignored() -> Self {
        Self {
            result: RegMemTxResult::Ignored,
        }
    }

    pub const fn failed(result: RegMemTxResult) -> Self {
        Self { result }
    }
}

/// `on_read` / `on_write` 业务回调返回的错误。
///
/// 业务模块推荐使用 `#[register_error] + SNAFU`；同时仍兼容任意实现了
/// `std::error::Error` 的错误类型。callback 中可以继续直接使用 `?`。
/// 框架保留最外层错误以及完整标准 `source()` 因果链。
///
/// 该错误只表示 callback 业务执行失败，不代表事务回滚：
/// - `on_write` 执行前，正常寄存器写语义已经提交；
/// - `on_read` 失败时，不向 guest 返回 MMIO fault，而返回
///   [`REG_READ_CALLBACK_ERROR_MAGIC`] 对应宽度的 magic value。
///
/// 注意：本类型有意不实现 `std::error::Error`。这样可以提供通用的
/// `From<E: Error + Send + Sync + 'static>`，让任意业务错误都能通过 `?`
/// 自动提升为 callback error，而不会与标准库 `From<T> for T` 冲突。
pub type RegCallbackSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// 给没有源码位置元数据的 foreign/legacy error 增加一个 located terminal cause。
///
/// `std::io::Error`、FFI wrapper、旧 C/Rust glue error 等通常只有 message/source，
/// 没有稳定的 file/line。若最终日志要求**每一个打印出来的 caused-by 都有位置**，
/// 在进入 SNAFU context 前调用 [`RegResultLocationExt::located`]。
///
/// 本 wrapper 故意不继续暴露原始 error 的 `source()`；否则链尾会再次出现一个
/// 无法携带 Location 的 raw foreign cause。原始 error 的 Display 与具体 Rust type name
/// 已保存在当前 terminal cause 中。
#[derive(Debug, Clone)]
pub struct RegLocatedError {
    message: String,
    error_type: &'static str,
    location: &'static std::panic::Location<'static>,
}

impl RegLocatedError {
    #[track_caller]
    pub fn new<E>(error: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        Self {
            message: error.to_string(),
            error_type: std::any::type_name::<E>(),
            location: std::panic::Location::caller(),
        }
    }

    #[inline]
    pub fn location(&self) -> &'static std::panic::Location<'static> {
        self.location
    }

    #[inline]
    pub fn error_type(&self) -> &'static str {
        self.error_type
    }
}

impl fmt::Display for RegLocatedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}\n  at {}:{}:{} [foreign={}]",
            self.message,
            self.location.file(),
            self.location.line(),
            self.location.column(),
            self.error_type,
        )
    }
}

impl std::error::Error for RegLocatedError {}

/// Error-cold-path adapter for foreign errors without their own Location.
pub trait RegResultLocationExt<T> {
    #[track_caller]
    fn located(self) -> Result<T, RegLocatedError>;
}

impl<T, E> RegResultLocationExt<T> for Result<T, E>
where
    E: std::error::Error + Send + Sync + 'static,
{
    #[track_caller]
    fn located(self) -> Result<T, RegLocatedError> {
        match self {
            Ok(value) => Ok(value),
            Err(error) => Err(RegLocatedError {
                message: error.to_string(),
                error_type: std::any::type_name::<E>(),
                location: std::panic::Location::caller(),
            }),
        }
    }
}

#[derive(Debug)]
pub struct RegCallbackError {
    pub message: String,
    source: Option<RegCallbackSource>,
    /// 业务错误进入 `RegCallbackError` 的源码位置。
    ///
    /// 对 callback 中通过 `?` 自动提升的业务 error，这通常就是 `?` 所在的业务代码行；
    /// 对直接 `RegCallbackError::new/from_error`，则是对应构造调用点。
    /// 标准 `std::error::Error` 本身不携带“最深层 variant 构造位置”，因此这里记录的是
    /// callback error 的转换/构造边界，而不是伪造一个无法可靠得到的底层位置。
    location: &'static std::panic::Location<'static>,
}

impl RegCallbackError {
    /// 创建只有文本、没有下层 source 的 callback error，并记录调用点。
    #[track_caller]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
            location: std::panic::Location::caller(),
        }
    }

    /// 显式用一个标准 Rust error 创建 callback error，并保留其 source chain 与调用点。
    #[track_caller]
    pub fn from_error<E>(error: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        Self::from_error_at(error, std::panic::Location::caller())
    }

    fn from_error_at<E>(
        error: E,
        location: &'static std::panic::Location<'static>,
    ) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        let source: RegCallbackSource = Box::new(error);
        let message = if let Some(error) = source.downcast_ref::<RegAccessDeriveError>() {
            format!(
                "access metadata error ({:?}): {}",
                error.result, error.message
            )
        } else {
            source.to_string()
        };

        Self {
            message,
            source: Some(source),
            location,
        }
    }

    /// 返回 callback error 的转换/构造源码位置。
    #[inline]
    pub fn location(&self) -> &'static std::panic::Location<'static> {
        self.location
    }

    /// 返回 callback 最外层业务 error。
    ///
    /// `message` 已经包含该 error 的 Display 文本；调用方若要打印因果链，
    /// 应从 `source().source()` 开始，避免重复打印最外层错误。
    #[inline]
    pub fn source(&self) -> Option<&(dyn std::error::Error + Send + Sync + 'static)> {
        self.source.as_deref()
    }
}

impl fmt::Display for RegCallbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// 用户回调统一返回类型。
pub type RegCallbackResult<T> = Result<T, RegCallbackError>;

/// 允许任意业务 error（推荐 `#[register_error] + SNAFU`，同时兼容 thiserror/手写 Error）
/// 在 callback 中直接使用 `?`，并完整保留标准 `source()` 链。
impl<E> From<E> for RegCallbackError
where
    E: std::error::Error + Send + Sync + 'static,
{
    #[track_caller]
    fn from(error: E) -> Self {
        Self::from_error_at(error, std::panic::Location::caller())
    }
}

/// 同一个物理 `RegNode` 重复注册 `on_read` 或 `on_write` 时返回。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegCallbackRegistrationError {
    pub message: String,
}

impl RegCallbackRegistrationError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn already_registered(register: &str, kind: &str) -> Self {
        Self::new(format!(
            "register {register} already has an {kind} callback; only one callback is allowed"
        ))
    }
}

impl fmt::Display for RegCallbackRegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RegCallbackRegistrationError {}

// [PART 1.2] Reset domain 与访问宽度/64 位拆分策略

/// 寄存器参与哪些 reset 类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResetDomains(u32);

impl ResetDomains {
    pub const NONE: Self = Self(0);
    pub const POWER_ON: Self = Self(1 << 0);
    pub const COLD: Self = Self(1 << 1);
    pub const WARM: Self = Self(1 << 2);
    pub const FUNCTION: Self = Self(1 << 3);
    pub const VF_FLR: Self = Self(1 << 4);
    pub const SOFTWARE: Self = Self(1 << 5);

    /// 默认兼容策略：寄存器参与常见 reset；具体实例由 [`ResetScope`] 限制。
    pub const STANDARD: Self = Self(
        Self::POWER_ON.0
            | Self::COLD.0
            | Self::WARM.0
            | Self::FUNCTION.0
            | Self::VF_FLR.0
            | Self::SOFTWARE.0,
    );
    pub const ALL: Self = Self::STANDARD;

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOr for ResetDomains {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl std::ops::BitOrAssign for ResetDomains {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// 寄存器所属的 reset 实例范围。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResetScope {
    /// 全设备共享寄存器。PF function reset 会重置它，VF FLR 不会。
    Global,
    Pf,
    Vf(u32),
}

/// 设备层发起的一次 reset。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResetRequest {
    PowerOn,
    Cold,
    Warm,
    PfFunction,
    VfFlr { vf_id: u32 },
    Software,
}

impl ResetRequest {
    pub const fn domain(self) -> ResetDomains {
        match self {
            Self::PowerOn => ResetDomains::POWER_ON,
            Self::Cold => ResetDomains::COLD,
            Self::Warm => ResetDomains::WARM,
            Self::PfFunction => ResetDomains::FUNCTION,
            Self::VfFlr { .. } => ResetDomains::VF_FLR,
            Self::Software => ResetDomains::SOFTWARE,
        }
    }

    pub const fn matches_scope(self, scope: ResetScope) -> bool {
        match self {
            Self::PowerOn | Self::Cold | Self::Warm | Self::Software => true,
            Self::PfFunction => matches!(scope, ResetScope::Global | ResetScope::Pf),
            Self::VfFlr { vf_id } => matches!(scope, ResetScope::Vf(id) if id == vf_id),
        }
    }
}

/// 单个寄存器允许的总线访问宽度和对齐方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegisterAlignment {
    /// 地址必须按本次访问大小自然对齐。与旧框架一致。
    Natural,
    /// 地址必须从寄存器最低地址开始，适合只能整寄存器访问的 CSR。
    RegisterBase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RegisterAccessWidthPolicy {
    allowed: u8,
    pub alignment: RegisterAlignment,
}

impl RegisterAccessWidthPolicy {
    const SIZE_1: u8 = 1 << 0;
    const SIZE_2: u8 = 1 << 1;
    const SIZE_4: u8 = 1 << 2;
    const SIZE_8: u8 = 1 << 3;

    /// 保持旧行为：允许 1/2/4/8，最终仍受寄存器自身宽度限制。
    pub const LEGACY: Self = Self {
        allowed: Self::SIZE_1 | Self::SIZE_2 | Self::SIZE_4 | Self::SIZE_8,
        alignment: RegisterAlignment::Natural,
    };
    pub const U8_ONLY: Self = Self::only(1);
    pub const U16_ONLY: Self = Self::only(2);
    pub const U32_ONLY: Self = Self::only(4);
    pub const U64_ONLY: Self = Self::only(8);

    pub const fn only(size: u8) -> Self {
        Self {
            allowed: Self::size_bit(size),
            alignment: RegisterAlignment::RegisterBase,
        }
    }

    pub const fn sizes_1_2_4() -> Self {
        Self {
            allowed: Self::SIZE_1 | Self::SIZE_2 | Self::SIZE_4,
            alignment: RegisterAlignment::Natural,
        }
    }

    pub const fn sizes_4_8() -> Self {
        Self {
            allowed: Self::SIZE_4 | Self::SIZE_8,
            alignment: RegisterAlignment::Natural,
        }
    }

    pub const fn with_alignment(mut self, alignment: RegisterAlignment) -> Self {
        self.alignment = alignment;
        self
    }

    pub const fn allows(self, size: u8) -> bool {
        self.allowed & Self::size_bit(size) != 0
    }

    pub const fn allowed_bits(self) -> u8 {
        self.allowed
    }

    const fn size_bit(size: u8) -> u8 {
        match size {
            1 => Self::SIZE_1,
            2 => Self::SIZE_2,
            4 => Self::SIZE_4,
            8 => Self::SIZE_8,
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Split64ReadPolicy {
    /// 每个 32 位 read beat 都独立执行 read behavior 和 `on_read`。
    Independent,
    /// 只允许一次原生 8 字节读取；32 位拆分读取返回 Unsupported。
    Native64Only,
    /// 读低 32 位时锁存高 32 位，随后读高 32 位返回锁存值。
    ///
    /// 该策略只保证两个 read beat 的数据一致性；两个 beat 仍分别触发读路径。
    LatchHighOnLowRead,
    /// 读高 32 位时锁存低 32 位，随后读低 32 位返回锁存值。
    ///
    /// 该策略只保证两个 read beat 的数据一致性；两个 beat 仍分别触发读路径。
    LatchLowOnHighRead,
    /// 以高 32 位 read beat 作为一次 split 64-bit read 的“完成拍”。
    ///
    /// 为支持 lazy `on_read` 生成返回值，低 32 位作为第一拍时会执行一次 read behavior
    /// 和 `on_read`，得到完整 64 位返回值并建立 snapshot；随后高 32 位只消费 snapshot
    /// 的高半部，不再次执行 read behavior / `on_read`。因此 `OnHigh` 表示“高位完成这次
    /// split read”，而不是“高位才调用 callback”。原生 8-byte read 仍直接执行一次
    /// read behavior / `on_read`。
    CompleteOnHighRead,
    /// 与 [`Split64ReadPolicy::CompleteOnHighRead`] 对称：高 32 位作为第一拍时执行
    /// read behavior / `on_read` 并建立完整 snapshot，低 32 位消费 snapshot 并完成
    /// split read。`OnLow` 表示“低位完成”，不是“低位才调用 callback”。
    CompleteOnLowRead,
}

impl Split64ReadPolicy {
    /// 拆分读取中执行 lazy read behavior / `on_read` 并建立完整返回值 snapshot 的第一拍偏移。
    pub const fn staging_offset(self) -> Option<u8> {
        match self {
            Self::CompleteOnHighRead => Some(0),
            Self::CompleteOnLowRead => Some(4),
            _ => None,
        }
    }

    /// 拆分读取中直接消费 snapshot、完成这次逻辑 split read 的第二拍偏移。
    pub const fn completion_offset(self) -> Option<u8> {
        match self {
            Self::CompleteOnHighRead => Some(4),
            Self::CompleteOnLowRead => Some(0),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Split64WritePolicy {
    Independent,
    Native64Only,
    /// 低 32 位先暂存，写高 32 位时一次性提交完整 64 位值。
    CommitOnHighWrite,
    /// 高 32 位先暂存，写低 32 位时一次性提交完整 64 位值。
    CommitOnLowWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Split64Policy {
    pub read: Split64ReadPolicy,
    pub write: Split64WritePolicy,
}

impl Split64Policy {
    pub const INDEPENDENT: Self = Self {
        read: Split64ReadPolicy::Independent,
        write: Split64WritePolicy::Independent,
    };
    pub const NATIVE64_ONLY: Self = Self {
        read: Split64ReadPolicy::Native64Only,
        write: Split64WritePolicy::Native64Only,
    };
    pub const LATCH_HIGH_ON_LOW_READ: Self = Self {
        read: Split64ReadPolicy::LatchHighOnLowRead,
        write: Split64WritePolicy::Independent,
    };
    pub const LATCH_LOW_ON_HIGH_READ: Self = Self {
        read: Split64ReadPolicy::LatchLowOnHighRead,
        write: Split64WritePolicy::Independent,
    };
    pub const COMPLETE_ON_HIGH_READ: Self = Self {
        read: Split64ReadPolicy::CompleteOnHighRead,
        write: Split64WritePolicy::Independent,
    };
    pub const COMPLETE_ON_LOW_READ: Self = Self {
        read: Split64ReadPolicy::CompleteOnLowRead,
        write: Split64WritePolicy::Independent,
    };
    pub const COMMIT_ON_HIGH_WRITE: Self = Self {
        read: Split64ReadPolicy::Independent,
        write: Split64WritePolicy::CommitOnHighWrite,
    };
    pub const COMMIT_ON_LOW_WRITE: Self = Self {
        read: Split64ReadPolicy::Independent,
        write: Split64WritePolicy::CommitOnLowWrite,
    };
    /// 低位执行 lazy read 并建立完整 snapshot，高位消费 snapshot 完成 split read；拆分写在高位提交。
    pub const COMPLETE_ON_HIGH: Self = Self {
        read: Split64ReadPolicy::CompleteOnHighRead,
        write: Split64WritePolicy::CommitOnHighWrite,
    };
    /// 高位执行 lazy read 并建立完整 snapshot，低位消费 snapshot 完成 split read；拆分写在低位提交。
    pub const COMPLETE_ON_LOW: Self = Self {
        read: Split64ReadPolicy::CompleteOnLowRead,
        write: Split64WritePolicy::CommitOnLowWrite,
    };

    pub const fn new(read: Split64ReadPolicy, write: Split64WritePolicy) -> Self {
        Self { read, write }
    }
}

#[derive(Clone, Copy, Debug)]
struct Split64ReadStage {
    returned_value: RegData,
    source_ok: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct Split64State {
    /// LatchHighOnLowRead/LatchLowOnHighRead 使用的单半部锁存。
    read_latch: Option<u32>,
    /// CompleteOnHighRead/CompleteOnLowRead 使用的完整 64 位快照。
    read_stage: Option<Split64ReadStage>,
    write_latch: Option<u32>,
}

/// 动态 identity 重映射作用于寄存器 bank 的方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IdentityRemapMode {
    /// 只计算并附带 `request_id/resolved_id`，真实寄存器 bank 仍由原地址决定。
    IdentityOnly,
    /// 用 `resolved_id` 替换重复 aperture 的实例编号，访问对应的寄存器 bank。
    RedirectBank,
}

/// 对 resolver 拒绝的可选总线处理，默认沿用 Rust 旧版的软件拒绝语义。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IdentityRejectionPolicy {
    #[default]
    Ignore,
    AccessError,
}

/// identity window 是通过 bus 地址还是 alias 后 canonical 地址命中的。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IdentityAddressSource {
    Bus,
    Canonical,
}

/// identity resolver 业务错误的 source。
///
/// 和 [`RegCallbackError`] 一样，框架保留设备自己的 SNAFU/标准 Error 以及完整因果链，
/// 但不要求设备错误类型依赖 register-framework。
pub type IdentityResolveSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// 注册 identity resolver 时框架内部使用的统一错误。
///
/// 设备侧可以直接让 resolver 返回自己的 `Result<u32, DeviceError>`。
/// [`RegisterMap::set_identity_resolver`] 会在注册边界把设备错误转换成该类型，
/// 同时保留最外层错误对象和它的 `source()` 链。
///
/// 注意：本类型有意不实现 `std::error::Error`。这样可以安全提供
/// `From<E: Error + Send + Sync + 'static>`，同时不会和标准库的
/// `From<T> for T` 产生 blanket-impl 冲突。
#[derive(Debug)]
pub struct IdentityResolveError {
    pub message: String,
    source: Option<IdentityResolveSource>,
}

impl IdentityResolveError {
    /// 创建只有文本、没有下层 source 的 identity error。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
        }
    }

    /// 从任意标准 Rust error 创建 identity error，并保留完整 source chain。
    pub fn from_error<E>(error: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        let source: IdentityResolveSource = Box::new(error);
        let message = source.to_string();
        Self {
            message,
            source: Some(source),
        }
    }

    /// 返回设备 resolver 的最外层业务 error。
    #[inline]
    pub fn source(&self) -> Option<&(dyn std::error::Error + Send + Sync + 'static)> {
        self.source.as_deref()
    }
}

impl fmt::Display for IdentityResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// 允许任意 SNAFU / `std::error::Error` 设备错误在 identity resolver
/// 注册边界自动提升为框架错误。
impl<E> From<E> for IdentityResolveError
where
    E: std::error::Error + Send + Sync + 'static,
{
    fn from(error: E) -> Self {
        Self::from_error(error)
    }
}

pub type IdentityResolveResult = Result<u32, IdentityResolveError>;

/// 把 identity resolver 的设备错误及其 `source()` 链格式化为多行诊断文本。
///
/// 正常 MMIO 热路径不会调用；只有 resolver 真正返回错误时才分配字符串。
fn format_identity_resolve_error_chain(error: &IdentityResolveError) -> String {
    let mut text = error.message.clone();

    // message 已经是最外层设备错误的 Display，从它的 source() 开始展开，避免重复。
    let mut source = error.source().and_then(|source| source.source());
    let mut depth = 0usize;
    while let Some(cause) = source {
        depth += 1;
        text.push_str(&format!("\n  caused by[{depth}]: {cause}"));
        source = cause.source();
    }

    text
}

/// 传给动态 identity resolver 的完整请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityResolveRequest {
    /// identity 域，由设备布局指定。例如可以用常量表示 VF 域。
    pub domain: u32,
    /// 软件发起访问时由 identity window 解码出的原始 ID。
    /// 对 VF repeat aperture，通常就是软件访问的 `sys_vf`。
    pub request_id: u32,
    /// 软件最初访问的地址。
    pub bus_offset: u32,
    /// 静态 alias 解析后的地址；identity redirect 尚未应用。
    pub canonical_offset: u32,
    /// 当前访问在一个实例 aperture 内的偏移。
    pub offset_in_instance: u32,
    pub access_size: u8,
    pub route: AccessRoute,
    /// 当前 identity window 是由 bus 地址还是 canonical 地址命中的。
    pub source: IdentityAddressSource,
}

/// 一次显式 identity window 访问解析得到的软件请求 ID 和 remap 后 ID。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AccessIdentity {
    pub domain: u32,
    pub request_id: u32,
    pub resolved_id: u32,
    pub mode: IdentityRemapMode,
    pub source: IdentityAddressSource,
    /// 仅用于 Trace 展示，不参与 identity 语义。
    pub trace_labels: Option<IdentityTraceLabels>,
}

impl AccessIdentity {
    /// `request_id != resolved_id` 时说明本次访问发生了 identity remap。
    pub const fn was_remapped(self) -> bool {
        self.request_id != self.resolved_id
    }
}

#[derive(Clone)]
pub struct FieldBehavior {
    pub write: WriteBehavior,
    pub read: ReadBehavior,
}

pub trait RegisterBehavior<Ctx> {
    fn apply_to_node(self, node: &mut RegNode<Ctx>);
}

impl<Ctx> RegisterBehavior<Ctx> for FieldBehavior {
    fn apply_to_node(self, node: &mut RegNode<Ctx>) {
        node.write_behavior = self.write;
        node.read_behavior = self.read;
    }
}

impl<Ctx> RegisterBehavior<Ctx> for WriteBehavior {
    fn apply_to_node(self, node: &mut RegNode<Ctx>) {
        node.write_behavior = self;
    }
}

impl<Ctx> RegisterBehavior<Ctx> for ReadBehavior {
    fn apply_to_node(self, node: &mut RegNode<Ctx>) {
        node.read_behavior = self;
    }
}

pub mod behaviors {
    use super::*;

    pub(super) fn plain_write() -> &'static WriteBehavior {
        static WRITE: OnceLock<WriteBehavior> = OnceLock::new();
        WRITE.get_or_init(|| Arc::new(|current, value, mask| (current & !mask) | (value & mask)))
    }

    pub(super) fn plain_read() -> &'static ReadBehavior {
        static READ: OnceLock<ReadBehavior> = OnceLock::new();
        READ.get_or_init(|| Arc::new(|stored, mask| *stored & mask))
    }

    pub fn rw() -> FieldBehavior {
        FieldBehavior {
            write: Arc::clone(plain_write()),
            read: Arc::clone(plain_read()),
        }
    }

    pub fn ro() -> FieldBehavior {
        FieldBehavior {
            write: Arc::new(|current, _, _| current),
            read: Arc::new(|stored, mask| *stored & mask),
        }
    }

    pub fn wc() -> FieldBehavior {
        w1c()
    }

    pub fn w1c() -> FieldBehavior {
        FieldBehavior {
            write: Arc::new(|current, value, mask| current & !(value & mask)),
            read: Arc::new(|stored, mask| *stored & mask),
        }
    }

    pub fn w1s() -> FieldBehavior {
        FieldBehavior {
            write: Arc::new(|current, value, mask| current | (value & mask)),
            read: Arc::new(|stored, mask| *stored & mask),
        }
    }

    pub fn w0c() -> FieldBehavior {
        FieldBehavior {
            write: Arc::new(|current, value, mask| current & (value | !mask)),
            read: Arc::new(|stored, mask| *stored & mask),
        }
    }

    pub fn w0s() -> FieldBehavior {
        FieldBehavior {
            write: Arc::new(|current, value, mask| current | ((!value) & mask)),
            read: Arc::new(|stored, mask| *stored & mask),
        }
    }

    pub fn rc() -> FieldBehavior {
        FieldBehavior {
            write: Arc::new(|current, _, _| current),
            read: Arc::new(|stored, mask| {
                let returned = *stored & mask;
                *stored &= !mask;
                returned
            }),
        }
    }

    pub fn write_only() -> FieldBehavior {
        FieldBehavior {
            write: rw().write,
            read: Arc::new(|_, _| 0),
        }
    }

    pub fn normal_read() -> FieldBehavior {
        rw()
    }

    pub fn cnt_cyc() -> FieldBehavior {
        ro()
    }

    /// 写 1 只产生事件，不在寄存器存储中保持该 1。
    /// 脉冲类寄存器可在 `on_write` 中根据 behavior 后的新值执行设备逻辑。
    pub fn w1_pulse() -> FieldBehavior {
        FieldBehavior {
            write: Arc::new(|current, _, _| current),
            read: Arc::new(|stored, mask| *stored & mask),
        }
    }

    /// 保留原来的“写入后可见”语义；真正的延时 self-clear 需要设备层 timer/BH。
    pub fn rwsc() -> FieldBehavior {
        rw()
    }

    /// 立即自清版本：总线写入后 backing storage 保持清零，`on_write` 收到清零后的值。
    pub fn rwsc_immediate() -> FieldBehavior {
        FieldBehavior {
            write: Arc::new(|current, _, mask| current & !mask),
            read: Arc::new(|stored, mask| *stored & mask),
        }
    }

    /// 中断状态清除寄存器按 W1C 处理；IRQ 电平重算应放在节点借用释放后的 `on_write` 中。
    pub fn int_wc() -> FieldBehavior {
        w1c()
    }

    pub struct Rule {
        pub mask: RegData,
        pub behavior: FieldBehavior,
    }

    pub fn mixed(rules: Vec<Rule>) -> FieldBehavior {
        let mut covered = 0u64;
        for rule in &rules {
            assert_eq!(
                covered & rule.mask,
                0,
                "Overlapping masks are not allowed in behaviors::mixed"
            );
            covered |= rule.mask;
        }

        let rules_w = Arc::new(rules);
        let rules_r = Arc::clone(&rules_w);

        FieldBehavior {
            write: Arc::new(move |current, write_val, bus_mask| {
                let mut final_result = current;
                for rule in rules_w.iter() {
                    let effective_mask = rule.mask & bus_mask;
                    if effective_mask != 0 {
                        let new_part = (rule.behavior.write)(current, write_val, effective_mask);
                        final_result =
                            (final_result & !effective_mask) | (new_part & effective_mask);
                    }
                }
                final_result
            }),
            read: Arc::new(move |stored, bus_mask| {
                let mut final_read = 0;
                let mut covered_mask = 0;
                for rule in rules_r.iter() {
                    let effective_mask = rule.mask & bus_mask;
                    if effective_mask != 0 {
                        let read_part = (rule.behavior.read)(stored, effective_mask);
                        final_read |= read_part & effective_mask;
                    }
                    covered_mask |= rule.mask;
                }

                let uncovered_mask = bus_mask & !covered_mask;
                if uncovered_mask != 0 {
                    final_read |= *stored & uncovered_mask;
                }
                final_read
            }),
        }
    }
}


#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LogPolicy {
    Normal,
    Trace,
    Hidden,
}

// [PART 1.5] 稳定快照布局 (Stable Snapshot Layout)

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SnapshotKind {
    Migratable,
    Derived,
    Transient,
}

#[derive(Clone, Debug)]
pub struct SnapshotMeta {
    pub stable_id: String,
    pub order: Option<u32>,
    pub kind: SnapshotKind,
}

impl SnapshotMeta {
    pub fn new(default_id: &str) -> Self {
        Self {
            stable_id: default_id.to_string(),
            order: None,
            kind: SnapshotKind::Migratable,
        }
    }
}

pub struct SnapshotSlot<Ctx> {
    pub stable_id: String,
    pub order: Option<u32>,
    pub start_word: usize,
    pub len_words: usize,
    pub node: Arc<RegisterCell<RegNode<Ctx>>>,
}

impl<Ctx> Clone for SnapshotSlot<Ctx> {
    fn clone(&self) -> Self {
        Self {
            stable_id: self.stable_id.clone(),
            order: self.order,
            start_word: self.start_word,
            len_words: self.len_words,
            node: self.node.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotLayoutDesc {
    pub stable_id: String,
    pub order: Option<u32>,
    pub start_word: usize,
    pub len_words: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotSchema {
    pub format_version: u32,
    pub total_words: usize,
    pub layout_hash: u64,
    pub slots: Vec<SnapshotLayoutDesc>,
}

#[derive(Clone, Debug)]
pub struct VersionedSnapshot {
    pub schema: SnapshotSchema,
    pub data: Vec<u64>,
}

#[derive(Debug)]
pub enum SnapshotError {
    EmptyStableId,
    DuplicateStableId(String),
    DuplicateOrder(u32),
    BufferTooSmall { expected: usize, actual: usize },
    SizeMismatch { expected: usize, actual: usize },
    UnsupportedFormatVersion { expected: u32, actual: u32 },
    SchemaHashMismatch { expected: u64, actual: u64 },
    SchemaLayoutMismatch,
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SnapshotError::EmptyStableId => write!(f, "Snapshot stable_id must not be empty"),
            SnapshotError::DuplicateStableId(id) => {
                write!(f, "Duplicate snapshot stable_id detected: {id}")
            }
            SnapshotError::DuplicateOrder(order) => {
                write!(f, "Duplicate snapshot explicit order detected: {order}")
            }
            SnapshotError::BufferTooSmall { expected, actual } => {
                write!(f, "Snapshot buffer too small: expected {expected}, actual {actual}")
            }
            SnapshotError::SizeMismatch { expected, actual } => {
                write!(f, "Snapshot restore size mismatch: expected {expected}, actual {actual}")
            }
            SnapshotError::UnsupportedFormatVersion { expected, actual } => {
                write!(f, "Unsupported snapshot format version: expected {expected}, actual {actual}")
            }
            SnapshotError::SchemaHashMismatch { expected, actual } => {
                write!(f, "Snapshot schema hash mismatch: expected {expected:#x}, actual {actual:#x}")
            }
            SnapshotError::SchemaLayoutMismatch => {
                write!(f, "Snapshot schema layout does not match the current register map")
            }
        }
    }
}

impl std::error::Error for SnapshotError {}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn snapshot_layout_hash(slots: &[SnapshotLayoutDesc]) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325u64;
    hash = fnv1a_update(hash, &SNAPSHOT_FORMAT_VERSION.to_le_bytes());

    for slot in slots {
        hash = fnv1a_update(hash, slot.stable_id.as_bytes());
        hash = fnv1a_update(hash, &[0]);
        hash = fnv1a_update(hash, &slot.order.unwrap_or(u32::MAX).to_le_bytes());
        hash = fnv1a_update(hash, &(slot.start_word as u64).to_le_bytes());
        hash = fnv1a_update(hash, &(slot.len_words as u64).to_le_bytes());
    }

    hash
}

// [PART 2] 数据存储节点 (RegNode)

pub struct RegNode<Ctx> {
    pub raw_name: String,
    pub data: Vec<RegData>,
    pub dims: Vec<usize>,
    pub writable_mask: RegData,
    pub reset_val: RegData,

    pub write_behavior: WriteBehavior,
    pub read_behavior: ReadBehavior,
    pub log_policy: LogPolicy,

    pub snapshot: SnapshotMeta,

    /// 一个物理 RegNode 最多注册一个用户写回调。
    pub write_callback: Option<WriteCallback<Ctx>>,
    /// 一个物理 RegNode 最多注册一个用户读回调。
    pub read_callback: Option<ReadCallback<Ctx>>,
    read_complete_callback: Option<WriteCallback<Ctx>>,
    read_shortcut_binding: Option<ReadShortcutBinding<Ctx>>,
    read_bindings_frozen: bool,
    /// 初始化阶段由 DSL access_groups 附加的访问字段派生规则。
    access_derivations: Arc<Vec<AccessDerivationRule<Ctx>>>,

    pub reset_domains: ResetDomains,
    pub reset_scope: ResetScope,
    pub access_width_policy: RegisterAccessWidthPolicy,
    pub split64_policy: Split64Policy,
    split64_state: Vec<Split64State>,

    pub name_cache: Vec<String>,
    pub is_64bit: bool,
    /// 实际强类型值宽度。通过旧 `RegNode::new` 创建时默认为 4/8；create_reg 会精确设置。
    pub value_size: u8,
    wide: Option<Box<WideNode<Ctx>>>,
}

impl<Ctx> RegNode<Ctx> {
    pub fn new(
        name: String,
        mut dims: Vec<usize>,
        mask: RegData,
        rst: RegData,
        is_64bit: bool,
    ) -> Self {
        if dims.is_empty() {
            dims = vec![1];
        }
        assert!(dims.iter().all(|&dim| dim != 0), "Register dimensions must not contain zero");
        assert!(dims.len() <= MAX_REG_DIMS, "Register dimensions exceed MAX_REG_DIMS");
        let total = checked_dims_product(&dims).expect("Register dimension product overflow");

        let mut name_cache = Vec::new();
        if total <= NAME_CACHE_LIMIT {
            name_cache.reserve(total);
            for i in 0..total {
                name_cache.push(Self::generate_name(&name, &dims, i));
            }
        }

        Self {
            raw_name: name.clone(),
            data: vec![rst; total],
            dims,
            writable_mask: mask,
            reset_val: rst,
            write_behavior: Arc::clone(behaviors::plain_write()),
            read_behavior: Arc::clone(behaviors::plain_read()),
            log_policy: LogPolicy::Normal,
            snapshot: SnapshotMeta::new(&name),
            write_callback: None,
            read_callback: None,
            read_complete_callback: None,
            read_shortcut_binding: None,
            read_bindings_frozen: false,
            access_derivations: Arc::new(Vec::new()),
            reset_domains: ResetDomains::STANDARD,
            reset_scope: ResetScope::Global,
            access_width_policy: RegisterAccessWidthPolicy::LEGACY,
            split64_policy: Split64Policy::INDEPENDENT,
            split64_state: vec![Split64State::default(); total],
            name_cache,
            is_64bit,
            value_size: if is_64bit { 8 } else { 4 },
            wide: None,
        }
    }

    pub fn reset(&mut self) {
        if let Some(wide) = &mut self.wide {
            wide.reset();
            self.data.fill(wide.values[0]);
        } else {
            self.data.fill(self.reset_val);
        }
        self.split64_state.fill(Split64State::default());
    }

    fn snapshot_values(&self) -> &[u64] {
        self.wide.as_ref().map_or(self.data.as_slice(), |wide| wide.values.as_slice())
    }

    fn restore_snapshot_values(&mut self, source: &[u64]) {
        if let Some(wide) = &mut self.wide {
            wide.values.copy_from_slice(source);
            let width = wide.word_count();
            let high_mask = mask_for_bytes((wide.bytes - 1) % 8 + 1);
            for (low, words) in self.data.iter_mut().zip(wide.values.chunks_exact_mut(width)) {
                words[width - 1] &= high_mask;
                *low = words[0];
            }
            wide.clear_pending();
        } else {
            self.data.copy_from_slice(source);
        }
        self.split64_state.fill(Split64State::default());
    }

    pub fn reset_if_matches(&mut self, request: ResetRequest) -> bool {
        if self.reset_domains.contains(request.domain())
            && request.matches_scope(self.reset_scope)
        {
            self.reset();
            true
        } else {
            false
        }
    }

    pub fn backdoor_write(&mut self, val: RegData, index: usize) {
        if let Some(elem) = self.data.get_mut(index) {
            *elem = val;
        }
    }

    pub fn backdoor_read(&self, index: usize) -> RegData {
        self.data.get(index).copied().unwrap_or(0)
    }

    pub fn write_as<T: RegisterValue>(&mut self, val: T, index: usize) {
        let temp = value_to_regdata(&val);
        self.backdoor_write(temp, index);
    }

    pub fn read_as<T: RegisterValue>(&self, index: usize) -> T {
        regdata_to_value(self.backdoor_read(index))
    }

    fn generate_name(raw_name: &str, dims: &[usize], index: usize) -> String {
        if dims.len() == 1 && dims[0] == 1 {
            return raw_name.to_string();
        }

        let mut name = raw_name.to_string();
        let mut rem = index;
        let mut strides = vec![0usize; dims.len()];
        let mut current = 1usize;

        for k in (0..dims.len()).rev() {
            strides[k] = current;
            current = current
                .checked_mul(dims[k])
                .expect("Register name stride overflow");
        }

        for k in 0..dims.len() {
            name.push_str(&format!("[{}]", rem / strides[k]));
            rem %= strides[k];
        }
        name
    }
}

// [PART 3] TypedReg 用户句柄 (Typed Handle)

pub struct TypedReg<T, Ctx, I: RegIndexShape = Index1D> {
    pub node: Arc<RegisterCell<RegNode<Ctx>>>,
    pub base_index: usize,
    pub _marker: PhantomData<(T, I)>,
}

impl<T, Ctx, I: RegIndexShape> Clone for TypedReg<T, Ctx, I> {
    fn clone(&self) -> Self {
        Self {
            node: Arc::clone(&self.node),
            base_index: self.base_index,
            _marker: PhantomData,
        }
    }
}

/// 直接向物理寄存器节点安装已经类型擦除的访问字段派生规则。
///
/// 该入口供声明式 DSL 使用。它只依赖 `Ctx`，不经过 `TypedReg<T, Ctx>` 的 `T`
/// 方法解析，从而避免大型 bundle 中成员寄存器值类型参与无意义的类型推断。
#[doc(hidden)]
pub fn try_add_access_derivation_to_node<Ctx>(
    node: &Arc<RegisterCell<RegNode<Ctx>>>,
    name: &'static str,
    callback: AccessDerivationCallback<Ctx>,
) -> Result<(), RegCallbackRegistrationError> {
    let mut node = borrow_node_mut(node);
    if node
        .access_derivations
        .iter()
        .any(|rule| rule.name == name)
    {
        return Err(RegCallbackRegistrationError::new(format!(
            "register {} already has access derivation group {name}",
            node.raw_name,
        )));
    }

    Arc::make_mut(&mut node.access_derivations).push(AccessDerivationRule {
        name: name.to_string(),
        diagnostic_name: Some(name),
        callback,
    });
    Ok(())
}

impl<T: RegisterValue, Ctx, I: RegIndexShape> TypedReg<T, Ctx, I> {
    pub fn new(node: Arc<RegisterCell<RegNode<Ctx>>>, idx: usize) -> Self {
        Self {
            node,
            base_index: idx,
            _marker: PhantomData,
        }
    }


    /// 返回当前 typed handle 所指 element 的稳定诊断名。
    ///
    /// 数组寄存器会自动得到 `REG[i]` / `REG[i][j]` 形式，不需要设备侧手工拼接。
    pub fn diagnostic_name(&self) -> String {
        let node = borrow_node(&self.node);
        if node.name_cache.is_empty() {
            RegNode::<Ctx>::generate_name(&node.raw_name, &node.dims, self.base_index)
        } else {
            node.name_cache
                .get(self.base_index)
                .cloned()
                .unwrap_or_else(|| {
                    RegNode::<Ctx>::generate_name(&node.raw_name, &node.dims, self.base_index)
                })
        }
    }

    /// 仅改变句柄携带的编译期 index shape，不改变物理节点或当前 element。
    ///
    /// DSL 在构建阶段已经验证声明维数与 `J::RANK` 一致，因此运行时访问路径不
    /// 需要额外分支。
    #[inline(always)]
    pub fn retype_index<J: RegIndexShape>(self) -> TypedReg<T, Ctx, J> {
        TypedReg {
            node: self.node,
            base_index: self.base_index,
            _marker: PhantomData,
        }
    }

    pub fn at(&self, index: usize) -> Self {
        let total_size = borrow_node(&self.node).data.len();
        assert!(
            index < total_size,
            "Index out of bounds: attempted {index}, register array has {total_size} elements"
        );
        let mut new_reg = self.clone();
        new_reg.base_index = index;
        new_reg
    }

    pub fn at_nd(&self, coords: &[usize]) -> Self {
        let node = borrow_node(&self.node);
        assert_eq!(coords.len(), node.dims.len(), "Dimension mismatch");

        let mut flat_idx = 0usize;
        let mut multiplier = 1usize;
        for i in (0..coords.len()).rev() {
            assert!(coords[i] < node.dims[i], "Coordinate out of bounds");
            flat_idx = flat_idx
                .checked_add(
                    coords[i]
                        .checked_mul(multiplier)
                        .expect("Coordinate multiplication overflow"),
                )
                .expect("Flat index overflow");
            multiplier = multiplier
                .checked_mul(node.dims[i])
                .expect("Dimension multiplication overflow");
        }
        drop(node);

        let mut new_reg = self.clone();
        new_reg.base_index = flat_idx;
        new_reg
    }

    /// 根据回调提供的多维元素索引取得同一数组元素的强类型句柄。
    pub fn at_element<E>(&self, element_index: E) -> Self
    where
        E: Into<RegElementIndex>,
    {
        self.at(element_index.into().linear() as usize)
    }

    /// 将当前 typed register 对应的整个物理寄存器节点恢复为 reset value。
    ///
    /// 对数组寄存器，该操作复位整个数组，而不是仅复位 `base_index` 指向的 element。
    /// reset 只修改 backing storage 并清空 split64 latch/stage，不执行 MMIO behavior、
    /// `pre_access`、`on_read` 或 `on_write` callback。
    #[inline]
    pub fn reset(&self) -> usize {
        borrow_node_mut(&self.node).reset();
        1
    }

    pub fn with_mask(self, mask: RegData) -> Self {
        borrow_node_mut(&self.node).writable_mask = mask;
        self
    }

    /// 保持旧语义：只更新“下一次 reset 使用的值”，不立即覆盖当前寄存器数据。
    pub fn with_reset(self, rst: RegData) -> Self {
        borrow_node_mut(&self.node).reset_val = rst;
        self
    }

    /// 新增兼容 API：设置 reset value，并立即将整个节点应用为该值。
    pub fn with_reset_and_apply(self, rst: RegData) -> Self {
        let mut node = borrow_node_mut(&self.node);
        node.reset_val = rst;
        node.reset();
        drop(node);
        self
    }

    pub fn with_behavior<B: RegisterBehavior<Ctx>>(self, beh: B) -> Self {
        beh.apply_to_node(&mut borrow_node_mut(&self.node));
        self
    }


    /// 配置当前寄存器参与的 reset domain。
    pub fn with_reset_domains(self, domains: ResetDomains) -> Self {
        borrow_node_mut(&self.node).reset_domains = domains;
        self
    }

    /// 配置当前寄存器所属的 PF/VF reset 实例范围。
    pub fn with_reset_scope(self, scope: ResetScope) -> Self {
        borrow_node_mut(&self.node).reset_scope = scope;
        self
    }

    /// 配置允许的 MMIO 访问宽度。
    pub fn with_access_width_policy(self, policy: RegisterAccessWidthPolicy) -> Self {
        borrow_node_mut(&self.node).access_width_policy = policy;
        self
    }

    /// 配置 64 位寄存器的拆分读写策略。
    pub fn with_split64_policy(self, policy: Split64Policy) -> Self {
        let mut node = borrow_node_mut(&self.node);
        assert!(node.is_64bit, "split64 policy can only be applied to 64-bit registers");
        node.split64_policy = policy;
        node.split64_state.fill(Split64State::default());
        drop(node);
        self
    }

    pub fn set_custom_behavior(&self, beh: FieldBehavior) -> &Self {
        let mut node = borrow_node_mut(&self.node);
        node.write_behavior = beh.write;
        node.read_behavior = beh.read;
        self
    }

    /// Backdoor 强类型写：只修改 backing storage。
    ///
    /// 不经过 MMIO 地址解析、访问权限、behavior、alias、split64、日志或回调。
    #[inline]
    pub fn backdoor_write(&self, val: T) {
        borrow_node_mut(&self.node).write_as::<T>(val, self.base_index);
    }

    /// Backdoor 强类型读：只读取 backing storage。
    #[inline]
    pub fn backdoor_read(&self) -> T {
        borrow_node(&self.node).read_as::<T>(self.base_index)
    }

    /// 底层 raw backdoor 写。只有框架适配或调试工具通常需要它。
    #[inline]
    pub fn backdoor_write_raw(&self, val: RegData) {
        borrow_node_mut(&self.node).backdoor_write(val, self.base_index);
    }

    /// 底层 raw backdoor 读。只有框架适配或调试工具通常需要它。
    #[inline]
    pub fn backdoor_read_raw(&self) -> RegData {
        borrow_node(&self.node).backdoor_read(self.base_index)
    }

    #[inline]
    pub fn clear(&self) -> &Self {
        self.backdoor_write_raw(0);
        self
    }

    pub fn no_log(self) -> Self {
        borrow_node_mut(&self.node).log_policy = LogPolicy::Hidden;
        self
    }

    pub fn log_on_trace(self) -> Self {
        borrow_node_mut(&self.node).log_policy = LogPolicy::Trace;
        self
    }

    pub fn with_snapshot_stable_id<S: Into<String>>(self, stable_id: S) -> Self {
        borrow_node_mut(&self.node).snapshot.stable_id = stable_id.into();
        self
    }

    pub fn with_snapshot_order(self, order: u32) -> Self {
        borrow_node_mut(&self.node).snapshot.order = Some(order);
        self
    }

    pub fn clear_snapshot_order(self) -> Self {
        borrow_node_mut(&self.node).snapshot.order = None;
        self
    }

    pub fn snapshot_migratable(self) -> Self {
        borrow_node_mut(&self.node).snapshot.kind = SnapshotKind::Migratable;
        self
    }

    pub fn snapshot_derived(self) -> Self {
        borrow_node_mut(&self.node).snapshot.kind = SnapshotKind::Derived;
        self
    }

    pub fn snapshot_transient(self) -> Self {
        borrow_node_mut(&self.node).snapshot.kind = SnapshotKind::Transient;
        self
    }

    /// Backdoor 强类型读。
    #[inline]
    pub fn read(&self) -> T {
        self.backdoor_read()
    }

    /// Backdoor 强类型写。
    #[inline]
    pub fn write(&self, val: T) {
        self.backdoor_write(val);
    }

    /// 读取与寄存器声明宽度一致的 raw 类型。
    ///
    /// `#[bitsize(32)]` 返回 `u32`，`#[bitsize(64)]` 返回 `u64`。
    #[inline]
    pub fn raw(&self) -> T::Raw {
        self.read().raw()
    }

    /// 以与寄存器声明宽度一致的 raw 类型执行 backdoor 写。
    #[inline]
    pub fn write_raw(&self, raw: T::Raw) -> &Self {
        self.write(T::from_raw(raw));
        self
    }

    /// 单次外部串行化借用内完成的 raw backdoor read-modify-write。
    ///
    /// 闭包接收与寄存器声明宽度一致的 raw 类型：
    ///
    /// - 32 位寄存器为 `u32`；
    /// - 64 位寄存器为 `u64`。
    ///
    /// 本操作不经过 MMIO、权限、behavior、alias、split64、日志或用户回调。
    /// 闭包执行期间持有当前寄存器节点的可变借用，因此闭包中不得再次访问同一 [`RegNode`]。
    #[inline]
    pub fn modify_raw<F>(&self, update: F) -> &Self
    where
        F: FnOnce(&mut T::Raw),
    {
        self.backdoor_modify(|value| {
            let mut raw = value.raw();
            update(&mut raw);
            *value = T::from_raw(raw);
        })
    }

    /// 读取寄存器 raw 值中的指定 bit。
    ///
    /// `bit = 0` 表示最低位。该操作是 backdoor 读取，不触发 `on_read` 或 read behavior。
    #[inline]
    pub fn read_bit(&self, bit: usize) -> bool
    where
        T::Raw: BitFieldOps,
    {
        self.raw().get_bit(bit)
    }

/// 读取寄存器 raw 值的闭区间 `[lsb, msb]`，结果右对齐到最低位。
    ///
    /// 例如 `read_bits(4, 7)` 读取硬件文档中的 `bit[7:4]`。
    /// 返回类型与寄存器 raw 宽度一致：32 位寄存器返回 `u32`，64 位返回 `u64`。
    /// 该操作是 backdoor 读取，不触发 `on_read` 或 read behavior。
    #[inline]
    pub fn read_bits(&self, lsb: usize, msb: usize) -> T::Raw
    where
        T::Raw: BitFieldOps,
    {
        self.raw().get_bits(lsb, msb)
    }

    /// 修改寄存器 raw 值中的指定 bit，其他 bit 保持不变。
    ///
    /// `bit = 0` 表示最低位。本操作在单次节点可变借用中完成 read-modify-write，属于
    /// backdoor 写，不触发 MMIO behavior、`on_write`、alias、split64 或权限检查。
    #[inline]
    pub fn write_bit(&self, bit: usize, value: bool) -> &Self
    where
        T::Raw: BitFieldOps,
    {
        self.modify_raw(|raw| raw.set_bit(bit, value))
    }

    /// 修改寄存器 raw 值的闭区间 `[lsb, msb]`，其他 bit 保持不变。
    ///
    /// 例如 `write_bits(4, 7, 0x5a_u32)` 只修改 `bit[7:4]`，并将 `0x5a`
    /// 自动截断为低 4 bit 的 `0xa`。本操作在单次节点可变借用中完成 read-modify-write，
    /// 属于 backdoor 写，不触发 MMIO behavior、`on_write`、alias、split64 或权限检查。
    #[inline]
    pub fn write_bits<V>(&self, lsb: usize, msb: usize, value: V) -> &Self
    where
        T::Raw: BitFieldOps,
        V: EasyFieldInput,
    {
        self.modify_raw(|raw| raw.set_bits(lsb, msb, value))
    }

    /// 返回寄存器声明位宽。
    #[inline]
    pub const fn width_bits(&self) -> usize {
        <T as bilge::Bitsized>::BITS
    }

    // ---------------------------------------------------------------------
    // 硬件内部寄存器 mutation API
    // ---------------------------------------------------------------------
    // 这些操作只修改当前 TypedReg element 的 backing storage。它们不经过
    // MMIO 地址解析、权限检查、read/write behavior、alias/identity、split64
    // bus path、日志或用户 callback。

    /// 硬件内部自增 1，溢出时按寄存器 raw 位宽自动回卷。
    #[inline]
    pub fn inc(&self) -> &Self {
        self.inc_by(1)
    }

    /// 硬件内部自增 `n`，溢出时按寄存器 raw 位宽自动回卷。
    #[inline]
    pub fn inc_by(&self, n: u64) -> &Self {
        self.modify_raw(|raw| {
            *raw = (*raw).wrapping_add_u64(n);
        })
    }

    /// 硬件内部自减 1，下溢时按寄存器 raw 位宽自动回卷。
    #[inline]
    pub fn dec(&self) -> &Self {
        self.dec_by(1)
    }

    /// 硬件内部自减 `n`，下溢时按寄存器 raw 位宽自动回卷。
    #[inline]
    pub fn dec_by(&self, n: u64) -> &Self {
        self.modify_raw(|raw| {
            *raw = (*raw).wrapping_sub_u64(n);
        })
    }

    /// 尝试注册唯一的强类型读回调。
    ///
    /// `value` 是 read behavior 产生的默认强类型值；回调返回的 `T` 会直接
    /// 成为当前这次 MMIO read 的完整返回值。
    pub fn try_on_read<F>(
        &self,
        callback: F,
    ) -> Result<&Self, RegCallbackRegistrationError>
    where
        Ctx: 'static,
        F: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<T, RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        let mut node = borrow_node_mut(&self.node);
        if node.read_bindings_frozen {
            return Err(RegCallbackRegistrationError::new(
                "read callbacks are frozen on this register",
            ));
        }
        if node.read_callback.is_some() {
            return Err(RegCallbackRegistrationError::already_registered(
                &node.raw_name,
                "on_read",
            ));
        }

        node.read_callback = Some(Arc::new(move |ctx, raw_value, info| {
            let typed_value = regdata_to_value::<T>(raw_value);
            let typed_info = TypedRegAccessInfo::<I>::new(info);
            callback(ctx, typed_value, &typed_info)
                .map(|value| value.into_reg_data())
        }));
        Ok(self)
    }

    /// 单线程设备可以为仅使用预读值的回调选用较短的签名。
    pub fn try_on_read_value<F>(&self, callback: F) -> Result<&Self, RegCallbackRegistrationError>
    where
        Ctx: 'static,
        F: Fn(&mut Ctx, T) -> RegCallbackResult<T> + Send + Sync + 'static,
    {
        let mut node = borrow_node_mut(&self.node);
        if node.read_bindings_frozen {
            return Err(RegCallbackRegistrationError::new(
                "read callbacks are frozen on this register",
            ));
        }
        if node.read_callback.is_some() {
            return Err(RegCallbackRegistrationError::already_registered(&node.raw_name, "on_read"));
        }
        let call: ReadValueCallback<Ctx> = Arc::new(move |ctx, value| {
            callback(ctx, regdata_to_value::<T>(value)).map(|result| result.into_reg_data())
        });
        let from_full_context = Arc::clone(&call);
        let owner: ReadCallback<Ctx> = Arc::new(move |ctx, value, _| from_full_context(ctx, value));
        node.read_callback = Some(Arc::clone(&owner));
        node.read_shortcut_binding = Some(ReadShortcutBinding { owner, call: ReadShortcut::Value(call) });
        Ok(self)
    }

    pub fn on_read_value<F>(&self, callback: F) -> &Self
    where
        Ctx: 'static,
        F: Fn(&mut Ctx, T) -> RegCallbackResult<T> + Send + Sync + 'static,
    {
        self.try_on_read_value(callback)
            .unwrap_or_else(|error| panic!("failed to register on_read_value: {error}"))
    }

    pub fn try_on_read_scalar<F>(&self, callback: F) -> Result<&Self, RegCallbackRegistrationError>
    where
        Ctx: 'static,
        F: Fn(&mut Ctx, T, ScalarReadContext) -> RegCallbackResult<T> + Send + Sync + 'static,
    {
        let mut node = borrow_node_mut(&self.node);
        if node.read_bindings_frozen {
            return Err(RegCallbackRegistrationError::new(
                "read callbacks are frozen on this register",
            ));
        }
        if node.read_callback.is_some() {
            return Err(RegCallbackRegistrationError::already_registered(&node.raw_name, "on_read"));
        }
        let call: ReadScalarCallback<Ctx> = Arc::new(move |ctx, value, info| {
            callback(ctx, regdata_to_value::<T>(value), info).map(|result| result.into_reg_data())
        });
        let from_full_context = Arc::clone(&call);
        let owner: ReadCallback<Ctx> = Arc::new(move |ctx, value, info| {
            from_full_context(ctx, value, ScalarReadContext {
                address: info.address,
                resolved_address: info.resolved_address,
                linear_index: info.index.linear(),
                stored_before: info.stored_before,
            })
        });
        node.read_callback = Some(Arc::clone(&owner));
        node.read_shortcut_binding = Some(ReadShortcutBinding { owner, call: ReadShortcut::Scalar(call) });
        Ok(self)
    }

    /// 保留地址、元素编号和访问前值，避免组装完整字段映射。
    pub fn on_read_scalar<F>(&self, callback: F) -> &Self
    where
        Ctx: 'static,
        F: Fn(&mut Ctx, T, ScalarReadContext) -> RegCallbackResult<T> + Send + Sync + 'static,
    {
        self.try_on_read_scalar(callback)
            .unwrap_or_else(|error| panic!("failed to register on_read_scalar: {error}"))
    }

    /// 注册唯一的强类型读回调。重复注册属于初始化代码错误，会直接 panic。
    pub fn on_read<F>(&self, callback: F) -> &Self
    where
        Ctx: 'static,
        F: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<T, RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        self.try_on_read(callback)
            .unwrap_or_else(|error| panic!("failed to register on_read: {error}"))
    }

    /// 底层内部写回调注册。
    fn try_register_internal_write_callback(
        &self,
        callback: WriteCallback<Ctx>,
    ) -> Result<&Self, RegCallbackRegistrationError>
    where
        Ctx: 'static,
    {
        let mut node = borrow_node_mut(&self.node);
        if node.write_callback.is_some() {
            return Err(RegCallbackRegistrationError::already_registered(
                &node.raw_name,
                "on_write",
            ));
        }
        node.write_callback = Some(callback);
        Ok(self)
    }

    /// 内部写回调注册；重复注册直接 panic。
    fn register_internal_write_callback(
        &self,
        callback: WriteCallback<Ctx>,
    ) -> &Self
    where
        Ctx: 'static,
    {
        self.try_register_internal_write_callback(callback)
            .unwrap_or_else(|error| panic!("failed to register on_write: {error}"))
    }

    /// 注册读完成后执行的回调。分拍读取在完成拍传入整份响应。
    pub fn try_on_read_complete<F>(
        &self,
        callback: F,
    ) -> Result<&Self, RegCallbackRegistrationError>
    where
        Ctx: 'static,
        F: for<'info> Fn(&mut Ctx, T, &TypedRegAccessInfo<'info, I>) -> RegCallbackResult<()>
            + Send + Sync + 'static,
    {
        let mut node = borrow_node_mut(&self.node);
        if node.read_bindings_frozen {
            return Err(RegCallbackRegistrationError::new(
                "read callbacks are frozen on this register",
            ));
        }
        if node.read_complete_callback.is_some() {
            return Err(RegCallbackRegistrationError::already_registered(
                &node.raw_name, "on_read_complete",
            ));
        }
        node.read_complete_callback = Some(Arc::new(move |ctx, value, info| {
            callback(ctx, regdata_to_value::<T>(value), &TypedRegAccessInfo::<I>::new(info))
        }));
        Ok(self)
    }

    pub fn on_read_complete<F>(&self, callback: F) -> &Self
    where
        Ctx: 'static,
        F: for<'info> Fn(&mut Ctx, T, &TypedRegAccessInfo<'info, I>) -> RegCallbackResult<()>
            + Send + Sync + 'static,
    {
        self.try_on_read_complete(callback).unwrap_or_else(|error| {
            panic!("failed to register on_read_complete: {error}")
        })
    }

    /// 尝试注册唯一的强类型写回调。
    ///
    /// `old_value` 是本次 MMIO 写入前的完整强类型旧值。
    ///
    /// 回调执行时 write behavior 已经完成，新值已经写入 backing storage。需要新值时，
    /// 通过设备上下文中的对应 [`TypedReg`] 调用强类型 [`TypedReg::read`] 获取。
    pub fn try_on_write<F>(
        &self,
        callback: F,
    ) -> Result<&Self, RegCallbackRegistrationError>
    where
        Ctx: 'static,
        F: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<(), RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        let callback: WriteCallback<Ctx> = Arc::new(move |ctx, old_value, info| {
            let typed_info = TypedRegAccessInfo::<I>::new(info);
            callback(ctx, regdata_to_value::<T>(old_value), &typed_info)
        });
        self.try_register_internal_write_callback(callback)
    }

    /// 注册唯一的强类型写回调。重复注册属于初始化代码错误，会直接 panic。
    pub fn on_write<F>(&self, callback: F) -> &Self
    where
        Ctx: 'static,
        F: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<(), RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        self.try_on_write(callback)
            .unwrap_or_else(|error| panic!("failed to register on_write: {error}"))
    }

    /// 为当前物理寄存器节点追加一个已经类型擦除的访问字段派生规则。
    ///
    /// 该接口主要供 DSL 宏使用。宏先把生成闭包显式转换为
    /// [`AccessDerivationCallback<Ctx>`]，避免大型 bundle 展开时 rustc 无法从
    /// 泛型 `F` 反推出闭包的完整类型。
    #[doc(hidden)]
    pub fn try_add_access_derivation_callback(
        &self,
        name: impl Into<String>,
        callback: AccessDerivationCallback<Ctx>,
    ) -> Result<&Self, RegCallbackRegistrationError> {
        let name: String = name.into();
        // 公共兼容接口仍接受动态名称；DSL 使用下面的 node-level 静态名称入口。
        let mut node = borrow_node_mut(&self.node);
        if node
            .access_derivations
            .iter()
            .any(|rule| rule.name == name)
        {
            return Err(RegCallbackRegistrationError::new(format!(
                "register {} already has access derivation group {name}",
                node.raw_name,
            )));
        }
        Arc::make_mut(&mut node.access_derivations).push(AccessDerivationRule {
            name,
            diagnostic_name: None,
            callback,
        });
        Ok(self)
    }

    /// 为当前物理寄存器节点追加一个访问字段派生规则。
    ///
    /// 同名规则重复注册通常表示同一个 access group 被错误安装两次。
    pub fn try_add_access_derivation<F>(
        &self,
        name: impl Into<String>,
        callback: F,
    ) -> Result<&Self, RegCallbackRegistrationError>
    where
        F: Fn(&mut Ctx, &mut RegAccessInfo) -> RegAccessDeriveResult<()>
            + Send
            + Sync
            + 'static,
    {
        let callback: AccessDerivationCallback<Ctx> = Arc::new(callback);
        self.try_add_access_derivation_callback(name, callback)
    }

    pub fn add_access_derivation<F>(
        &self,
        name: impl Into<String>,
        callback: F,
    ) -> &Self
    where
        F: Fn(&mut Ctx, &mut RegAccessInfo) -> RegAccessDeriveResult<()>
            + Send
            + Sync
            + 'static,
    {
        self.try_add_access_derivation(name, callback)
            .unwrap_or_else(|error| panic!("failed to register access derivation: {error}"))
    }

    pub fn access_derivation_names(&self) -> Vec<String> {
        borrow_node(&self.node)
            .access_derivations
            .iter()
            .map(|rule| rule.name.clone())
            .collect()
    }

    pub fn has_on_read(&self) -> bool {
        borrow_node(&self.node).read_callback.is_some()
    }

    pub fn has_on_write(&self) -> bool {
        borrow_node(&self.node).write_callback.is_some()
    }

    /// 预定义写回调：把本次真实总线写入值中 `mask` 覆盖的置位同步到目标寄存器。
    ///
    /// 使用内部 `bus_value`，而不是 behavior 处理后的 `new_value`，因此部分宽度
    /// 写、W1C/W1S 和 64 位拆分提交都保持正确语义。
    pub fn on_write_set_bits<J: RegIndexShape>(
        &self,
        target: &TypedReg<T, Ctx, J>,
        mask: RegData,
    ) -> &Self
    where
        Ctx: 'static,
    {
        let target_node: Weak<RegisterCell<RegNode<Ctx>>> = Arc::downgrade(&target.node);
        let target_idx = target.base_index;
        let callback: WriteCallback<Ctx> = Arc::new(move |_ctx, _old_value, info| {
            if let Some(target_node) = target_node.upgrade() {
                let mut node = borrow_node_mut(&target_node);
                let current = node.backdoor_read(target_idx);
                node.backdoor_write(current | (info.bus_data & mask), target_idx);
            }
            Ok(())
        });
        self.register_internal_write_callback(callback)
    }

    /// 预定义写回调：把本次真实总线写入值中 `mask` 覆盖的置位从目标寄存器清除。
    pub fn on_write_clear_bits<J: RegIndexShape>(
        &self,
        target: &TypedReg<T, Ctx, J>,
        mask: RegData,
    ) -> &Self
    where
        Ctx: 'static,
    {
        let target_node: Weak<RegisterCell<RegNode<Ctx>>> = Arc::downgrade(&target.node);
        let target_idx = target.base_index;
        let callback: WriteCallback<Ctx> = Arc::new(move |_ctx, _old_value, info| {
            if let Some(target_node) = target_node.upgrade() {
                let mut node = borrow_node_mut(&target_node);
                let current = node.backdoor_read(target_idx);
                node.backdoor_write(current & !(info.bus_data & mask), target_idx);
            }
            Ok(())
        });
        self.register_internal_write_callback(callback)
    }

    /// 预定义写回调：先按真实 `bus_value` 设置目标位，再执行唯一的业务回调。
    pub fn on_write_set_bits_then<F, J>(
        &self,
        target: &TypedReg<T, Ctx, J>,
        mask: RegData,
        then: F,
    ) -> &Self
    where
        T: 'static,
        Ctx: 'static,
        J: RegIndexShape,
        F: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<(), RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        let target_node: Weak<RegisterCell<RegNode<Ctx>>> = Arc::downgrade(&target.node);
        let target_idx = target.base_index;
        let callback: WriteCallback<Ctx> = Arc::new(move |ctx, _old_value, info| {
            if let Some(target_node) = target_node.upgrade() {
                let mut node = borrow_node_mut(&target_node);
                let current = node.backdoor_read(target_idx);
                node.backdoor_write(current | (info.bus_data & mask), target_idx);
            }
            let typed_info = TypedRegAccessInfo::<I>::new(info);
            then(
                ctx,
                regdata_to_value::<T>(info.bus_data),
                &typed_info,
            )
        });
        self.register_internal_write_callback(callback)
    }

    /// 预定义写回调：先按真实 `bus_value` 清除目标位，再执行唯一的业务回调。
    pub fn on_write_clear_bits_then<F, J>(
        &self,
        target: &TypedReg<T, Ctx, J>,
        mask: RegData,
        then: F,
    ) -> &Self
    where
        T: 'static,
        Ctx: 'static,
        J: RegIndexShape,
        F: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<(), RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        let target_node: Weak<RegisterCell<RegNode<Ctx>>> = Arc::downgrade(&target.node);
        let target_idx = target.base_index;
        let callback: WriteCallback<Ctx> = Arc::new(move |ctx, _old_value, info| {
            if let Some(target_node) = target_node.upgrade() {
                let mut node = borrow_node_mut(&target_node);
                let current = node.backdoor_read(target_idx);
                node.backdoor_write(current & !(info.bus_data & mask), target_idx);
            }
            let typed_info = TypedRegAccessInfo::<I>::new(info);
            then(
                ctx,
                regdata_to_value::<T>(info.bus_data),
                &typed_info,
            )
        });
        self.register_internal_write_callback(callback)
    }

    /// 单次外部串行化借用内完成的 backdoor read-modify-write。
    ///
    /// 闭包执行期间持有当前节点的可变借用，闭包中不得再次访问同一 `RegNode`。
    #[inline]
    pub fn backdoor_modify<F>(&self, f: F) -> &Self
    where
        F: FnOnce(&mut T),
    {
        let mut node = borrow_node_mut(&self.node);
        let mut value = node.read_as::<T>(self.base_index);
        f(&mut value);
        node.write_as::<T>(value, self.base_index);
        drop(node);
        self
    }

}

// [PART 4] 稀疏地址解码、地址窗口与 RegisterMap

/// 每个稀疏查询页覆盖 4 KiB MMIO 地址。
const LOOKUP_PAGE_SHIFT: u32 = 12;
/// 地址表以 4 字节为一个槽位。
const LOOKUP_WORD_SHIFT: u32 = 2;
const LOOKUP_SLOTS_PER_PAGE: usize = 1usize << (LOOKUP_PAGE_SHIFT - LOOKUP_WORD_SHIFT);
const MAX_ALIAS_DEPTH: usize = 32;

/// canonical 地址对应的真实寄存器槽位。
///
/// 多维坐标和 repeat instance 在创建布局时完成预计算；热路径只做两级数组索引。
pub struct FastEntry<Ctx> {
    pub node: Arc<RegisterCell<RegNode<Ctx>>>,
    pub linear_index: u32,
    pub element_index: RegElementIndex,
    pub full_name: Arc<str>,
    /// 0 表示寄存器低 32 位，4 表示 64 位寄存器的高 32 位。
    pub internal_byte_offset: u8,
    /// 当前真实寄存器所在 repeat aperture 的静态实例号。
    pub source_instance: Option<u32>,
}

struct ScalarAccess<'a, Ctx> {
    node: &'a RegisterCell<RegNode<Ctx>>,
    index: usize,
    lane: u8,
}

enum ScalarOutcome<T> {
    Done(T),
    NeedsContext,
}

struct ScalarSelection<'a, Ctx> {
    access: ScalarAccess<'a, Ctx>,
    entry_id: usize,
    node_index: usize,
    alias: Option<&'a AliasFastEntry>,
}

struct IdentityScalarSelection<'a, Ctx> {
    target: ScalarSelection<'a, Ctx>,
    canonical: u32,
    source_instance: Option<u32>,
    identity: AccessIdentity,
}

#[derive(Clone, Copy)]
struct ScalarSlot {
    node_index: u32,
    linear_index: u32,
    lane: u8,
}

impl<Ctx> ScalarAccess<'_, Ctx> {
    #[inline]
    fn masks(
        node: &RegNode<Ctx>,
        lane: u8,
        size: u8,
        logger: &SharedLogger,
    ) -> Option<(RegData, RegData, u32)> {
        let policy = node.access_width_policy;
        if node.is_64bit
            || !matches!(node.value_size, 1..=4)
            || lane + size > node.value_size
            || !policy.allows(size)
            || (lane != 0 && policy.alignment == RegisterAlignment::RegisterBase)
            || !node.access_derivations.is_empty()
        {
            return None;
        }
        let log_enabled = match node.log_policy {
            LogPolicy::Hidden => false,
            // HLog's threshold is monotonic. If Debug is disabled, Trace is disabled too.
            LogPolicy::Normal => logger.should_log(LogLevel::Debug),
            LogPolicy::Trace => logger.should_log(LogLevel::Trace),
        };
        if log_enabled {
            return None;
        }
        let shift = u32::from(lane) * 8;
        let value_mask = mask_for_bytes(usize::from(node.value_size));
        let bus_mask = mask_for_bytes(usize::from(size)) << shift;
        Some((value_mask, bus_mask, shift))
    }

    #[inline]
    fn read(&self, size: u8, logger: &SharedLogger) -> Option<ScalarOutcome<RegMmioReadResult>> {
        let mut node = self.node.inner.try_borrow_mut().ok()?;
        let (value_mask, bus_mask, shift) = Self::masks(&node, self.lane, size, logger)?;
        if !Arc::ptr_eq(&node.read_behavior, behaviors::plain_read()) {
            return None;
        }
        if node.read_callback.is_some() || node.read_complete_callback.is_some() {
            return Some(ScalarOutcome::NeedsContext);
        }
        let stored = node.data.get_mut(self.index)?;
        // An externally supplied RegNode may contain bits outside the register width.
        *stored &= value_mask;
        Some(ScalarOutcome::Done(RegMmioReadResult::ok((*stored & bus_mask) >> shift)))
    }

    #[inline]
    fn write(
        &self, value: RegData, size: u8, logger: &SharedLogger,
    ) -> Option<ScalarOutcome<RegMmioWriteResult>> {
        let mut node = self.node.inner.try_borrow_mut().ok()?;
        let (value_mask, bus_mask, shift) = Self::masks(&node, self.lane, size, logger)?;
        if !Arc::ptr_eq(&node.write_behavior, behaviors::plain_write()) {
            return None;
        }
        if node.write_callback.is_some() {
            return Some(ScalarOutcome::NeedsContext);
        }
        let write_mask = node.writable_mask & bus_mask;
        let stored = node.data.get_mut(self.index)?;
        *stored = ((*stored & !write_mask) | ((value << shift) & write_mask)) & value_mask;
        Some(ScalarOutcome::Done(RegMmioWriteResult::ok()))
    }
}

/// finalize 时生成的静态 alias 快速入口。
///
/// Alias 表只保存地址翻译元数据，不再复制目标节点、寄存器名称和多维坐标；完成
/// 地址翻译后再从 canonical lookup 获取唯一的真实 [`FastEntry`]。
struct AliasFastEntry {
    canonical_word_offset: u32,
    target_entry: u32,
    route: AccessRoute,
    access_policy: AliasAccessPolicy,
    source_instance: Option<u32>,
    source_end: u64,
    name: Arc<str>,
}

const EMPTY_LOOKUP_ENTRY: u32 = u32::MAX;

/// 单个 4 KiB 查询页。
///
/// 页内只保存 dense entry pool 的 `u32` 索引。相比每个槽一个 `Box<E>`，它既减少
/// 每个寄存器槽的独立堆分配，也让页内热数据固定为 4 KiB，便于 CPU cache 命中。
struct LookupPage {
    entry_ids: Box<[u32; LOOKUP_SLOTS_PER_PAGE]>,
}

impl LookupPage {
    fn new() -> Self {
        Self {
            entry_ids: Box::new([EMPTY_LOOKUP_ENTRY; LOOKUP_SLOTS_PER_PAGE]),
        }
    }
}

/// 两级 O(1) 地址查询表。
///
/// 顶层使用按 map size 固定的 `Vec<Option<Page>>`，页内是 dense entry pool 的索引：
///
/// `address -> page -> slot -> entry id -> E`
///
/// 未使用页面只占一个空指针槽；每个已使用页面固定占 4 KiB，不为每个寄存器地址
/// 单独分配 `Box`。32 MiB BAR 只有 8192 个顶层槽。
struct SparseLookup<E> {
    pages: Vec<Option<Box<LookupPage>>>,
    entries: Vec<E>,
}

impl<E> SparseLookup<E> {
    fn new(map_size_bytes: usize) -> Self {
        let page_count = map_size_bytes
            .checked_add((1usize << LOOKUP_PAGE_SHIFT) - 1)
            .expect("lookup page count overflow")
            >> LOOKUP_PAGE_SHIFT;
        Self {
            pages: (0..page_count).map(|_| None).collect(),
            entries: Vec::new(),
        }
    }

    #[inline]
    fn split_word_index(word_index: usize) -> (usize, usize) {
        let byte_offset = word_index << LOOKUP_WORD_SHIFT;
        let page_index = byte_offset >> LOOKUP_PAGE_SHIFT;
        let slot = (byte_offset & ((1usize << LOOKUP_PAGE_SHIFT) - 1))
            >> LOOKUP_WORD_SHIFT;
        (page_index, slot)
    }

    #[inline]
    fn entry_id(&self, word_index: usize) -> Option<usize> {
        let (page_index, slot) = Self::split_word_index(word_index);
        let id = *self
            .pages
            .get(page_index)?
            .as_deref()?
            .entry_ids
            .get(slot)?;
        (id != EMPTY_LOOKUP_ENTRY).then_some(id as usize)
    }

    #[inline]
    fn get(&self, word_index: usize) -> Option<&E> {
        self.entries.get(self.entry_id(word_index)?)
    }

    #[inline]
    fn contains(&self, word_index: usize) -> bool {
        self.entry_id(word_index).is_some()
    }

    fn insert(
        &mut self,
        word_index: usize,
        entry: E,
    ) -> Result<(), RegisterMapError> {
        let (page_index, slot) = Self::split_word_index(word_index);
        let map_size = self.pages.len() << LOOKUP_PAGE_SHIFT;
        if page_index >= self.pages.len() {
            return Err(RegisterMapError::AddressOutOfRange {
                offset: (word_index as u64) << LOOKUP_WORD_SHIFT,
                map_size,
            });
        }
        if self.contains(word_index) {
            return Err(RegisterMapError::AddressConflict {
                offset: (word_index as u64) << LOOKUP_WORD_SHIFT,
            });
        }
        if self.entries.len() >= EMPTY_LOOKUP_ENTRY as usize {
            return Err(RegisterMapError::ArithmeticOverflow);
        }

        let entry_id = self.entries.len() as u32;
        self.entries.push(entry);
        let page = self.pages[page_index]
            .get_or_insert_with(|| Box::new(LookupPage::new()));
        page.entry_ids[slot] = entry_id;
        Ok(())
    }

    fn any_in_byte_range(&self, start: u32, size: u32) -> bool {
        let end = start as u64 + size as u64;
        if end <= start as u64 {
            return false;
        }
        let first_page = start as usize >> LOOKUP_PAGE_SHIFT;
        let last_page = ((end - 1) as usize) >> LOOKUP_PAGE_SHIFT;
        for page_index in first_page..=last_page {
            let Some(page) = self.pages.get(page_index).and_then(Option::as_deref) else {
                continue;
            };
            let page_base = (page_index as u64) << LOOKUP_PAGE_SHIFT;
            for (slot, &entry_id) in page.entry_ids.iter().enumerate() {
                if entry_id == EMPTY_LOOKUP_ENTRY {
                    continue;
                }
                let address = page_base + ((slot as u64) << LOOKUP_WORD_SHIFT);
                if address >= start as u64 && address < end {
                    return true;
                }
            }
        }
        false
    }

    fn for_each_entry(&self, mut f: impl FnMut(usize, &E)) {
        for (page_index, page) in self.pages.iter().enumerate() {
            let Some(page) = page.as_deref() else {
                continue;
            };
            let page_base_word =
                (page_index << LOOKUP_PAGE_SHIFT) >> LOOKUP_WORD_SHIFT;
            for (slot, &entry_id) in page.entry_ids.iter().enumerate() {
                if entry_id != EMPTY_LOOKUP_ENTRY {
                    f(page_base_word + slot, &self.entries[entry_id as usize]);
                }
            }
        }
    }

    fn for_each_entry_mut_in_byte_range(
        &mut self,
        start: u32,
        size: u32,
        mut f: impl FnMut(&mut E),
    ) {
        if size == 0 {
            return;
        }
        let end = start as u64 + size as u64;
        let first_page = start as usize >> LOOKUP_PAGE_SHIFT;
        let last_page = ((end - 1) as usize) >> LOOKUP_PAGE_SHIFT;
        let (pages, entries) = (&self.pages, &mut self.entries);
        for page_index in first_page..=last_page {
            let Some(page) = pages.get(page_index).and_then(Option::as_deref) else {
                continue;
            };
            let page_base = (page_index as u64) << LOOKUP_PAGE_SHIFT;
            for (slot, &entry_id) in page.entry_ids.iter().enumerate() {
                if entry_id == EMPTY_LOOKUP_ENTRY {
                    continue;
                }
                let address = page_base + ((slot as u64) << LOOKUP_WORD_SHIFT);
                if address >= start as u64 && address < end {
                    f(&mut entries[entry_id as usize]);
                }
            }
        }
    }
}

/// 一次 MMIO 访问路径的预定义类别。
///
/// `AccessRouteKind` 只描述“从哪条软件可见路径来的”，不负责访问权限、
/// transaction size 或 identity remap。三者分别由 alias policy、寄存器
/// access-width policy 和 identity 机制处理。
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccessRouteKind {
    /// 直接访问真实寄存器窗口，没有经过 alias。
    Direct = 0x0000,
    /// 普通地址镜像/alias，不额外表达 PF/VF 方向。
    Alias = 0x0001,
    /// 软件从 VF 可见窗口访问 PF 寄存器。`instance` 通常为发起访问的 VF ID。
    VfToPf = 0x0100,
    /// 软件从 PF 可见窗口访问某个 VF 寄存器。`instance` 通常为目标 VF ID。
    PfToVf = 0x0101,
    /// 一个 VF 可见窗口路由到另一个 VF 视图。`instance` 的具体语义由设备定义。
    VfToVf = 0x0102,
    /// 一个 PF 可见窗口路由到另一个 PF/Die/PF-instance 视图。
    PfToPf = 0x0103,
}

/// 表示一次 MMIO 是通过哪个软件可见窗口到达真实寄存器的。
///
/// `kind` 使用强类型 [`AccessRouteKind`]，避免设备代码通过裸 `u32` 约定魔法值。
/// `instance` 是该路径携带的静态实例号；例如 `VfToPf + instance=3` 表示这次
/// 访问从 VF3 的 VF->PF 窗口进入。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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

    pub const fn new(kind: AccessRouteKind, instance: u32) -> Self {
        Self { kind, instance }
    }

    pub const fn vf_to_pf(vf_id: u32) -> Self {
        Self::new(AccessRouteKind::VfToPf, vf_id)
    }

    pub const fn pf_to_vf(vf_id: u32) -> Self {
        Self::new(AccessRouteKind::PfToVf, vf_id)
    }

    pub const fn is_direct(self) -> bool {
        matches!(self.kind, AccessRouteKind::Direct)
    }
}

impl Default for AccessRoute {
    fn default() -> Self {
        Self::DIRECT
    }
}

/// alias 禁止访问时的处理方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeniedAccessAction {
    /// 静默忽略该访问，但仍打印 warning。
    Ignore,
    /// 将访问报告为失败，并打印 warning。
    Error,
}

impl fmt::Display for DeniedAccessAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ignore => f.write_str("ignore"),
            Self::Error => f.write_str("error"),
        }
    }
}

/// alias 自身的访问权限。
///
/// 该策略只约束通过 alias source 发起的访问，不改变 target 寄存器自身的
/// RW/RO/W1C 等行为。例如 PF 寄存器可以保持 RW，而 VF -> PF alias 使用
/// [`AliasAccessPolicy::READ_ONLY_IGNORE_WRITES`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AliasAccessPolicy {
    allow_read: bool,
    allow_write: bool,
    denied_read: DeniedAccessAction,
    denied_write: DeniedAccessAction,
}

impl AliasAccessPolicy {
    /// 读写均允许。旧版 alias API 默认使用该策略。
    pub const READ_WRITE: Self = Self {
        allow_read: true,
        allow_write: true,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Error,
    };

    /// 允许读取；写入被忽略并打印 warning。
    pub const READ_ONLY_IGNORE_WRITES: Self = Self {
        allow_read: true,
        allow_write: false,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Ignore,
    };

    /// 允许读取；写入返回失败并打印 warning。
    pub const READ_ONLY_ERROR_WRITES: Self = Self {
        allow_read: true,
        allow_write: false,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Error,
    };

    /// 允许写入；读取返回无效值并打印 warning。
    pub const WRITE_ONLY_ERROR_READS: Self = Self {
        allow_read: false,
        allow_write: true,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Error,
    };

    /// 读写均拒绝并报告错误。
    pub const NO_ACCESS: Self = Self {
        allow_read: false,
        allow_write: false,
        denied_read: DeniedAccessAction::Error,
        denied_write: DeniedAccessAction::Error,
    };

    pub const fn new(
        allow_read: bool,
        allow_write: bool,
        denied_read: DeniedAccessAction,
        denied_write: DeniedAccessAction,
    ) -> Self {
        Self {
            allow_read,
            allow_write,
            denied_read,
            denied_write,
        }
    }

pub const fn allows_read(self) -> bool {
        self.allow_read
    }

    pub const fn allows_write(self) -> bool {
        self.allow_write
    }

    pub const fn denied_read_action(self) -> DeniedAccessAction {
        self.denied_read
    }

    pub const fn denied_write_action(self) -> DeniedAccessAction {
        self.denied_write
    }

    pub const fn is_read_write(self) -> bool {
        self.allow_read && self.allow_write
    }

    /// 合并链式 alias 的权限，结果采用权限交集。
    ///
    /// 当多个 alias 都拒绝同一种访问时，只要其中一个要求 `Error`，最终就
    /// 使用 `Error`；否则使用 `Ignore`。
    pub const fn intersect(self, other: Self) -> Self {
        let allow_read = self.allow_read && other.allow_read;
        let allow_write = self.allow_write && other.allow_write;

        let denied_read = if !self.allow_read && !other.allow_read {
            stricter_denied_action(self.denied_read, other.denied_read)
        } else if !self.allow_read {
            self.denied_read
        } else {
            other.denied_read
        };

        let denied_write = if !self.allow_write && !other.allow_write {
            stricter_denied_action(self.denied_write, other.denied_write)
        } else if !self.allow_write {
            self.denied_write
        } else {
            other.denied_write
        };

        Self {
            allow_read,
            allow_write,
            denied_read,
            denied_write,
        }
    }
}

impl Default for AliasAccessPolicy {
    fn default() -> Self {
        Self::READ_WRITE
    }
}

const fn stricter_denied_action(
    left: DeniedAccessAction,
    right: DeniedAccessAction,
) -> DeniedAccessAction {
    if matches!(left, DeniedAccessAction::Error)
        || matches!(right, DeniedAccessAction::Error)
    {
        DeniedAccessAction::Error
    } else {
        DeniedAccessAction::Ignore
    }
}

/// 一个软件可见地址窗口到真实寄存器地址的线性映射。
///
/// 对 `source_base + x` 的访问会被翻译到 `target_base + x`。映射不创建新的
/// `RegNode`，因此直接窗口与镜像窗口共享数据、行为、回调、reset 和快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressWindow {
    pub source_base: u32,
    pub target_base: u32,
    pub size: u32,
    pub route: AccessRoute,
    pub name: String,
}

impl AddressWindow {
    #[inline]
    fn contains(&self, address: u32) -> bool {
        let start = self.source_base as u64;
        let end = start + self.size as u64;
        let address = address as u64;
        address >= start && address < end
    }

    #[inline]
    fn translate(&self, address: u32) -> Result<u32, RegisterMapError> {
        let delta = address
            .checked_sub(self.source_base)
            .ok_or(RegisterMapError::ArithmeticOverflow)?;
        self.target_base
            .checked_add(delta)
            .ok_or(RegisterMapError::ArithmeticOverflow)
    }
}

/// Trace 日志中 identity 两端的业务名称。
///
/// 它只影响诊断文本，不参与 identity 计算。例如 `SysVF[1]->MyVF[2]`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IdentityTraceLabels {
    pub request: &'static str,
    pub resolved: &'static str,
}

impl IdentityTraceLabels {
    pub const fn new(request: &'static str, resolved: &'static str) -> Self {
        Self { request, resolved }
    }
}

/// 重复 aperture 上的动态 identity 解析区域。
///
/// 地址首先得到 `request_id`，随后由全局 [`RegisterMap::set_identity_resolver`]
/// 回调返回 `resolved_id`。框架不缓存 resolver 结果，每次访问都会重新调用回调。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityWindow {
    pub base: u32,
    pub count: usize,
    pub stride: u32,
    pub aperture_size: u32,
    pub region_offset: u32,
    pub region_size: u32,
    pub domain: u32,
    pub mode: IdentityRemapMode,
    /// 可选的人类可读 Trace 标签；未配置时 fallback 为 reqid/resid。
    pub trace_labels: Option<IdentityTraceLabels>,
    pub name: String,
}

impl IdentityWindow {
    fn overlaps(&self, other: &Self) -> bool {
        let first = u64::from(self.base) + u64::from(self.region_offset);
        let other_first = u64::from(other.base) + u64::from(other.region_offset);
        let other_stride = u64::from(other.stride);
        let other_count = other.count as u64;
        (0..self.count).any(|index| {
            let start = first + index as u64 * u64::from(self.stride);
            let end = start + u64::from(self.region_size);
            let slot = start.saturating_sub(other_first) / other_stride;
            let other_start = other_first + slot * other_stride;
            let other_end = other_start + u64::from(other.region_size);

            // Only the slot at the starting address and the next slot can be
            // the first overlap, since each region fits within its stride.
            (slot < other_count && start < other_end && other_start < end)
                || (slot + 1 < other_count && other_start + other_stride < end)
        })
    }

    fn match_access(&self, address: u32, access_size: u8) -> Option<(u32, u32)> {
        if address < self.base {
            return None;
        }
        let delta = address - self.base;
        let instance = delta / self.stride;
        if instance as usize >= self.count {
            return None;
        }
        let inner = delta % self.stride;
        let access_end = inner as u64 + access_size as u64;
        let region_start = self.region_offset as u64;
        let region_end = region_start + self.region_size as u64;
        if (inner as u64) < region_start || access_end > region_end {
            return None;
        }
        Some((instance, inner))
    }

    fn match_access_with_hint(
        &self,
        address: u32,
        access_size: u8,
        instance_hint: Option<u32>,
    ) -> Option<(u32, u32)> {
        if let Some(instance) = instance_hint {
            if (instance as usize) < self.count {
                let instance_base = self
                    .base
                    .checked_add(instance.checked_mul(self.stride)?)?;
                if let Some(inner) = address.checked_sub(instance_base) {
                    let access_end = inner as u64 + access_size as u64;
                    let region_start = self.region_offset as u64;
                    let region_end = region_start + self.region_size as u64;
                    if inner as u64 >= region_start && access_end <= region_end {
                        return Some((instance, inner));
                    }
                }
            }
        }

        // Hint 可能来自另一个嵌套 repeat domain；不匹配时保持旧逻辑兜底。
        self.match_access(address, access_size)
    }

    fn instance_address(&self, instance: u32, inner: u32) -> Result<u32, RegisterMapError> {
        self.base
            .checked_add(
                instance
                    .checked_mul(self.stride)
                    .ok_or(RegisterMapError::ArithmeticOverflow)?,
            )
            .and_then(|base| base.checked_add(inner))
            .ok_or(RegisterMapError::ArithmeticOverflow)
    }
}

/// 只用于布局检查和调试的保留区描述。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReservedRegion {
    pub base: u32,
    pub size: u32,
    pub name: String,
}

/// 一段已经放置好的寄存器地址区域。
///
/// `RegRegion` 是轻量值对象，可作为 alias 的目标。它不拥有寄存器节点。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegRegion {
    base: u32,
    size: u32,
    name: String,
}

impl RegRegion {
    pub fn new(base: u32, size: u32, name: impl Into<String>) -> Self {
        Self {
            base,
            size,
            name: name.into(),
        }
    }

    pub const fn base(&self) -> u32 {
        self.base
    }

    pub const fn size(&self) -> u32 {
        self.size
    }


    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn end_exclusive(&self) -> u64 {
        self.base as u64 + self.size as u64
    }

    pub fn subregion(
        &self,
        relative_base: u32,
        size: u32,
        name: impl Into<String>,
    ) -> Result<Self, LayoutError> {
        if size == 0 || relative_base % 4 != 0 || size % 4 != 0 {
            return Err(LayoutError::InvalidRegion {
                base: relative_base,
                size,
            });
        }
        if relative_base as u64 + size as u64 > self.size as u64 {
            return Err(LayoutError::RegionOutsideParent {
                parent: self.name.clone(),
                relative_base,
                size,
                parent_size: self.size,
            });
        }
        Ok(Self {
            base: self
                .base
                .checked_add(relative_base)
                .ok_or(LayoutError::ArithmeticOverflow)?,
            size,
            name: name.into(),
        })
    }
}

/// 带有地址区域信息的寄存器组构造结果。
#[derive(Clone, Debug)]
pub struct Placed<T> {
    value: T,
    region: RegRegion,
}

impl<T> Placed<T> {
    pub fn new(value: T, region: RegRegion) -> Self {
        Self { value, region }
    }

    pub fn region(&self) -> &RegRegion {
        &self.region
    }

    pub fn into_inner(self) -> T {
        self.value
    }

    pub fn into_parts(self) -> (T, RegRegion) {
        (self.value, self.region)
    }
}

impl<T> std::ops::Deref for Placed<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T> std::ops::DerefMut for Placed<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

#[derive(Debug)]
pub enum RegisterMapError {
    InvalidMapSize(usize),
    Finalized,
    UnalignedBase(u32),
    DimensionStrideMismatch { dims: usize, strides: usize },
    ZeroDimension,
    UnalignedStride(u32),
    ArithmeticOverflow,
    AddressOutOfRange { offset: u64, map_size: usize },
    UnmappedAddress { offset: u32 },
    AddressConflict { offset: u64 },
    AddressInsideReservedRegion { offset: u32, region: String },
    AddressInsideAliasSource { offset: u32, window: String },
    InvalidNodeDataLength { expected: usize, actual: usize },
    InvalidLinearIndex { index: u32, len: usize },
    InvalidEntryByteOffset(u8),
    Invalid64BitPair { offset: u64 },
    InvalidAccessSize(u8),
    UnsupportedRegisterAccessWidth {
        register: String,
        size: u8,
        allowed_bits: u8,
    },
    RegisterAccessOutsideValue {
        register: String,
        internal_offset: u8,
        size: u8,
        value_size: u8,
    },
    InvalidSplit64Access {
        register: String,
        operation: &'static str,
        internal_offset: u8,
        size: u8,
        policy: String,
    },
    UnalignedAccess { offset: u32, size: u8 },
    AccessCrossesWord { offset: u32, size: u8 },
    AccessCrossesWindow { offset: u32, size: u8, window: String },
    InvalidWindow { base: u32, size: u32 },
    WindowConflict { first: String, second: String },
    WindowOverlapsRegister { window: String },
    AliasCycle { address: u32 },
    AliasDepthExceeded { address: u32 },
    InvalidIdentityWindow { name: String, reason: String },
    IdentityWindowConflict { first: String, second: String },
    IdentityResolverNotConfigured { domain: u32, request_id: u32, window: String },
    IdentityResolutionFailed { domain: u32, request_id: u32, reason: String },
    InvalidIdentityTarget { domain: u32, request_id: u32, resolved_id: u32, count: usize },
    Snapshot(SnapshotError),
}

impl fmt::Display for RegisterMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegisterMapError::InvalidMapSize(size) => {
                write!(f, "register map size must be a non-zero multiple of 4 bytes: {size}")
            }
            RegisterMapError::Finalized => write!(f, "register map has already been finalized"),
            RegisterMapError::UnalignedBase(base) => {
                write!(f, "register base address is not 4-byte aligned: {base:#x}")
            }
            RegisterMapError::DimensionStrideMismatch { dims, strides } => {
                write!(f, "dimension/stride count mismatch: dims={dims}, strides={strides}")
            }
            RegisterMapError::ZeroDimension => write!(f, "register dimensions must not contain zero"),
            RegisterMapError::UnalignedStride(stride) => {
                write!(f, "register stride is not 4-byte aligned: {stride:#x}")
            }
            RegisterMapError::ArithmeticOverflow => write!(f, "register address calculation overflow"),
            RegisterMapError::AddressOutOfRange { offset, map_size } => {
                write!(f, "address {offset:#x} is outside map size {map_size:#x}")
            }
            RegisterMapError::UnmappedAddress { offset } => {
                write!(f, "address {offset:#x} is not mapped to a register")
            }
            RegisterMapError::AddressConflict { offset } => {
                write!(f, "register address conflict at offset {offset:#x}")
            }
            RegisterMapError::AddressInsideReservedRegion { offset, region } => {
                write!(f, "address {offset:#x} falls inside reserved region {region}")
            }
            RegisterMapError::AddressInsideAliasSource { offset, window } => {
                write!(f, "address {offset:#x} falls inside alias source window {window}")
            }
            RegisterMapError::InvalidNodeDataLength { expected, actual } => {
                write!(f, "RegNode data length mismatch: expected {expected}, actual {actual}")
            }
            RegisterMapError::InvalidLinearIndex { index, len } => {
                write!(f, "FastEntry linear index {index} is outside RegNode length {len}")
            }
            RegisterMapError::InvalidEntryByteOffset(offset) => {
                write!(f, "FastEntry has invalid internal byte offset {offset}")
            }
            RegisterMapError::Invalid64BitPair { offset } => {
                write!(f, "invalid 64-bit register low/high mapping pair at {offset:#x}")
            }
            RegisterMapError::InvalidAccessSize(size) => {
                write!(f, "unsupported MMIO access size {size}; supported sizes are 1, 2, 4, 8")
            }
            RegisterMapError::UnsupportedRegisterAccessWidth {
                register,
                size,
                allowed_bits,
            } => write!(
                f,
                "register {register} does not allow {size}-byte access (allowed mask={allowed_bits:#x})"
            ),
            RegisterMapError::RegisterAccessOutsideValue {
                register,
                internal_offset,
                size,
                value_size,
            } => write!(
                f,
                "register {register} access +{internal_offset:#x} size {size} exceeds value size {value_size}"
            ),
            RegisterMapError::InvalidSplit64Access {
                register,
                operation,
                internal_offset,
                size,
                policy,
            } => write!(
                f,
                "invalid split-64 {operation} for {register}: +{internal_offset:#x}, size={size}, policy={policy}"
            ),
            RegisterMapError::UnalignedAccess { offset, size } => {
                write!(f, "unaligned MMIO access: offset={offset:#x}, size={size}")
            }
            RegisterMapError::AccessCrossesWord { offset, size } => {
                write!(f, "MMIO access crosses a 32-bit lookup word: offset={offset:#x}, size={size}")
            }
            RegisterMapError::AccessCrossesWindow { offset, size, window } => {
                write!(f, "MMIO access crosses alias window {window}: offset={offset:#x}, size={size}")
            }
            RegisterMapError::InvalidWindow { base, size } => {
                write!(f, "invalid address window: base={base:#x}, size={size:#x}")
            }
            RegisterMapError::WindowConflict { first, second } => {
                write!(f, "address windows overlap: {first} and {second}")
            }
            RegisterMapError::WindowOverlapsRegister { window } => {
                write!(f, "alias source window {window} overlaps a directly mapped register")
            }
            RegisterMapError::AliasCycle { address } => {
                write!(f, "address alias cycle detected while resolving {address:#x}")
            }
            RegisterMapError::AliasDepthExceeded { address } => {
                write!(f, "address alias depth exceeded while resolving {address:#x}")
            }
            RegisterMapError::InvalidIdentityWindow { name, reason } => {
                write!(f, "invalid identity window {name}: {reason}")
            }
            RegisterMapError::IdentityWindowConflict { first, second } => {
                write!(f, "identity windows overlap: {first} and {second}")
            }
            RegisterMapError::IdentityResolverNotConfigured {
                domain,
                request_id,
                window,
            } => {
                write!(
                    f,
                    "identity window {window} matched but no resolver is configured: domain={domain}, request_id={request_id}"
                )
            }
            RegisterMapError::IdentityResolutionFailed { domain, request_id, reason } => {
                write!(f, "identity resolver failed: domain={domain}, request_id={request_id}, reason={reason}")
            }
            RegisterMapError::InvalidIdentityTarget { domain, request_id, resolved_id, count } => {
                write!(f, "identity resolver returned invalid target: domain={domain}, request_id={request_id}, resolved_id={resolved_id}, count={count}")
            }
            RegisterMapError::Snapshot(error) => write!(f, "snapshot layout validation failed: {error}"),
        }
    }
}

impl std::error::Error for RegisterMapError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RegisterMapError::Snapshot(error) => Some(error),
            _ => None,
        }
    }
}

impl From<SnapshotError> for RegisterMapError {
    fn from(value: SnapshotError) -> Self {
        RegisterMapError::Snapshot(value)
    }
}

/// 布局 DSL 的错误。
#[derive(Debug)]
pub enum LayoutError {
    RegisterMap(RegisterMapError),
    InvalidRegion { base: u32, size: u32 },
    RegionOutsideParent {
        parent: String,
        relative_base: u32,
        size: u32,
        parent_size: u32,
    },
    RegionOverlap { first: String, second: String },
    StrideTooSmall { stride: u32, aperture_size: u32 },
    UnknownExport { bundle: String, export: String },
    DuplicateExport { bundle: String, export: String },
    InstanceCountMismatch { expected: usize, actual: usize },
    IndexRankMismatch {
        register: String,
        expected: usize,
        actual: usize,
    },
    AccessGroupRegistration {
        bundle: String,
        group: String,
        register: String,
        reason: String,
    },
    ArithmeticOverflow,
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutError::RegisterMap(error) => write!(f, "{error}"),
            LayoutError::InvalidRegion { base, size } => {
                write!(f, "invalid layout region: base={base:#x}, size={size:#x}")
            }
            LayoutError::RegionOutsideParent {
                parent,
                relative_base,
                size,
                parent_size,
            } => write!(
                f,
                "region +{relative_base:#x} size {size:#x} is outside parent {parent} size {parent_size:#x}"
            ),
            LayoutError::RegionOverlap { first, second } => {
                write!(f, "layout regions overlap: {first} and {second}")
            }
            LayoutError::StrideTooSmall {
                stride,
                aperture_size,
            } => write!(
                f,
                "repeat stride {stride:#x} is smaller than aperture size {aperture_size:#x}"
            ),
            LayoutError::UnknownExport { bundle, export } => {
                write!(f, "bundle {bundle} has no exported region named {export}")
            }
            LayoutError::DuplicateExport { bundle, export } => {
                write!(f, "bundle {bundle} defines exported region {export} more than once")
            }
            LayoutError::InstanceCountMismatch { expected, actual } => write!(
                f,
                "register layout instance count mismatch: expected {expected}, actual {actual}"
            ),
            LayoutError::IndexRankMismatch {
                register,
                expected,
                actual,
            } => write!(
                f,
                "register {register} index rank mismatch: generated type expects {expected}D, declaration is {actual}D"
            ),
            LayoutError::AccessGroupRegistration {
                bundle,
                group,
                register,
                reason,
            } => write!(
                f,
                "failed to install access group {bundle}::{group} on register {register}: {reason}"
            ),
            LayoutError::ArithmeticOverflow => write!(f, "layout address calculation overflow"),
        }
    }
}

impl std::error::Error for LayoutError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LayoutError::RegisterMap(error) => Some(error),
            _ => None,
        }
    }
}

impl From<RegisterMapError> for LayoutError {
    fn from(value: RegisterMapError) -> Self {
        LayoutError::RegisterMap(value)
    }
}

#[derive(Clone, Debug)]
struct LocalClaim {
    /// 包围当前 claim 的最小连续区间，仅用于调试和布局描述。
    ///
    /// 对普通寄存器、group、reserve 和 alias source，它就是实际占用区间；
    /// 对 multistride 数组，它只是所有离散元素的 bounding range，不能用于冲突判断。
    relative_base: u32,
    size: u32,
    name: String,

    /// `None` 表示当前 claim 连续占用 `[relative_base, relative_base + size)`。
    ///
    /// `Some` 表示当前 claim 是离散占用，例如：
    /// `0x8200 + n * 0x40`。每个 `(base, size)` 都是一个真实占用槽位，
    /// 槽位之间的洞允许其他交织寄存器使用。
    sparse_ranges: Option<Vec<(u32, u32)>>,
}

impl LocalClaim {
    fn contiguous(relative_base: u32, size: u32, name: String) -> Self {
        Self {
            relative_base,
            size,
            name,
            sparse_ranges: None,
        }
    }

    fn sparse(ranges: Vec<(u32, u32)>, name: String) -> Self {
        debug_assert!(!ranges.is_empty());

        let relative_base = ranges
            .iter()
            .map(|(base, _)| *base)
            .min()
            .unwrap_or(0);
        let end = ranges
            .iter()
            .map(|(base, size)| *base as u64 + *size as u64)
            .max()
            .unwrap_or(relative_base as u64);
        let size = end.saturating_sub(relative_base as u64) as u32;

        Self {
            relative_base,
            size,
            name,
            sparse_ranges: Some(ranges),
        }
    }

    /// 判断当前 claim 是否与一个连续区间发生真实地址重叠。
    fn overlaps(&self, base: u32, size: u32) -> bool {
        match &self.sparse_ranges {
            None => ranges_overlap(self.relative_base, self.size, base, size),
            Some(ranges) => ranges
                .iter()
                .any(|(range_base, range_size)| {
                    ranges_overlap(*range_base, *range_size, base, size)
                }),
        }
    }

    /// 判断一个连续区间是否完整落在当前 claim 的包围范围内。
    ///
    /// 根布局中的 aperture claim 都是连续区间；该接口主要用于在 aperture
    /// 创建完成后，再声明其内部的 alias source。离散 multistride claim 不会
    /// 被用作顶层 aperture，因此对离散 claim 返回 `false`。
    fn contains_contiguous_range(&self, base: u32, size: u32) -> bool {
        if self.sparse_ranges.is_some() || size == 0 {
            return false;
        }
        let claim_end = self.relative_base as u64 + self.size as u64;
        let range_end = base as u64 + size as u64;
        base >= self.relative_base && range_end <= claim_end
    }
}

#[inline]
fn ranges_overlap(a_base: u32, a_size: u32, b_base: u32, b_size: u32) -> bool {
    let a_end = a_base as u64 + a_size as u64;
    let b_end = b_base as u64 + b_size as u64;
    (a_base as u64) < b_end && (b_base as u64) < a_end
}

#[inline]
fn join_name(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else if name.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}.{name}")
    }
}

#[derive(Clone, Debug)]
struct AliasResolution<'a> {
    canonical_offset: u32,
    source_end: u64,
    route: AccessRoute,
    access_policy: AliasAccessPolicy,
    source_instance: Option<u32>,
    used_alias: bool,
    alias_name: Option<&'a str>,
}

/// 初始化阶段记录的静态 repeat aperture 实例范围。
///
/// 真实寄存器 entry 会直接写入 `source_instance`；这里额外保留范围，是为了让
/// 没有 backing `RegNode` 的 alias source 也能在 finalize 时得到来源实例号。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SourceInstanceWindow {
    base: u32,
    size: u32,
    instance: u32,
}

impl SourceInstanceWindow {
    #[inline]
    fn contains(self, address: u32) -> bool {
        let end = self.base as u64 + self.size as u64;
        address >= self.base && (address as u64) < end
    }
}

struct ResolvedAccess<'a, Ctx> {
    node: &'a Arc<RegisterCell<RegNode<Ctx>>>,
    linear_index: u32,
    element_index: RegElementIndex,
    internal_byte_offset: u8,
    access_size: u8,
    bus_offset: u32,
    bus_address: u64,
    alias_resolved_offset: u32,
    canonical_offset: u32,
    route: AccessRoute,
    source_instance: Option<u32>,
    identity: Option<AccessIdentity>,
    alias_access_policy: AliasAccessPolicy,
    is_alias: bool,
    alias_name: Option<&'a str>,
    full_name: &'a Arc<str>,
}

struct MmioOrigin<Ctx> {
    address: u64,
    route: Option<AccessRoute>,
    policy: AliasAccessPolicy,
    pre_access: Option<PreAccessCallback<Ctx>>,
}

impl<Ctx> ResolvedAccess<'_, Ctx> {
    fn apply_origin(&mut self, origin: &MmioOrigin<Ctx>) {
        self.bus_address = origin.address;
        self.route = origin.route.unwrap_or(self.route);
        self.alias_access_policy = self.alias_access_policy.intersect(origin.policy);
    }
}

/// Trace 中使用的 split64 语义动作。只描述本次 beat 真正发生的事情。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Split64TraceAction {
    StageLow,
    StageHigh,
    CommitHigh,
    CommitHighWithoutLow,
    CommitLow,
    CommitLowWithoutHigh,
    LatchHigh,
    ReadLatchedHigh,
    ReadHighWithoutLatch,
    LatchLow,
    ReadLatchedLow,
    ReadLowWithoutLatch,
    StageReadLow,
    StageReadHigh,
    CompleteReadHigh,
    CompleteReadLow,
}

impl Split64TraceAction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::StageLow => "stage-low",
            Self::StageHigh => "stage-high",
            Self::CommitHigh => "commit-high",
            Self::CommitHighWithoutLow => "commit-high(no-low-stage)",
            Self::CommitLow => "commit-low",
            Self::CommitLowWithoutHigh => "commit-low(no-high-stage)",
            Self::LatchHigh => "latch-high",
            Self::ReadLatchedHigh => "read-latched-high",
            Self::ReadHighWithoutLatch => "read-high(no-latch)",
            Self::LatchLow => "latch-low",
            Self::ReadLatchedLow => "read-latched-low",
            Self::ReadLowWithoutLatch => "read-low(no-latch)",
            Self::StageReadLow => "stage-read-low",
            Self::StageReadHigh => "stage-read-high",
            Self::CompleteReadHigh => "complete-read-high",
            Self::CompleteReadLow => "complete-read-low",
        }
    }
}

#[inline]
fn short_trace_name(name: &str) -> &str {
    if let Some((prefix, rest)) = name.split_once('.') {
        if prefix.ends_with("Layout") {
            return rest;
        }
    }
    name
}

/// 最终真实 backing element 的人类可读名字。
///
/// access-group mapping 可能修改 `resolved.linear_index`，因此不能继续使用 decode
/// 阶段缓存的 `resolved.full_name`，否则 `VlPool[3]->LPool[7]` 时日志仍可能显示 `[3]`。
struct RegTraceName<'r, 'a, Ctx> {
    resolved: &'r ResolvedAccess<'a, Ctx>,
}

impl<'r, 'a, Ctx> fmt::Display for RegTraceName<'r, 'a, Ctx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let node = borrow_node(self.resolved.node);
        let linear = self.resolved.linear_index as usize;
        if let Some(name) = node.name_cache.get(linear) {
            return f.write_str(short_trace_name(name));
        }

        let generated = RegNode::<Ctx>::generate_name(&node.raw_name, &node.dims, linear);
        f.write_str(short_trace_name(&generated))
    }
}

/// 把内部 route/identity/index/split 状态翻译成面向人的 Trace 路径。
struct RegAccessTrace<'r, 'a, Ctx> {
    resolved: &'r ResolvedAccess<'a, Ctx>,
    info: &'r RegAccessInfo,
    split: Option<Split64TraceAction>,
}

impl<'r, 'a, Ctx> fmt::Display for RegAccessTrace<'r, 'a, Ctx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.resolved.bus_offset == self.resolved.canonical_offset {
            write!(f, "addr={:#x}", self.resolved.bus_offset)?;
        } else {
            write!(
                f,
                "addr={:#x}->{:#x}",
                self.resolved.bus_offset,
                self.resolved.canonical_offset,
            )?;
        }

        if let Some(identity) = self.resolved.identity {
            let (request_label, resolved_label) = identity
                .trace_labels
                .map(|labels| (labels.request, labels.resolved))
                .unwrap_or(("reqid", "resid"));
            write!(
                f,
                " | {}[{}]->{}[{}]",
                request_label,
                identity.request_id,
                resolved_label,
                identity.resolved_id,
            )?;
        }

        // access-group 已经把 source dimension 绑定到 mapped field。这里直接使用
        // DSL 的 RegAccessField::NAME，自动得到 VlPool[i]->LPool[j] 等业务文本。
        for mapped in self.info.mapped_fields.initialized() {
            let Some(dimension) = mapped.source_dimension else {
                continue;
            };
            let source = self
                .info
                .index_fields
                .initialized()
                .iter()
                .find(|entry| entry.source_dimension == Some(dimension));
            if let Some(source) = source {
                write!(
                    f,
                    " | {}[{}]->{}[{}]",
                    source.name,
                    source.value,
                    mapped.name,
                    mapped.value,
                )?;
            }
        }

        match self.resolved.route.kind {
            AccessRouteKind::Direct => {}
            AccessRouteKind::Alias => {
                if let Some(alias) = self.resolved.alias_name {
                    write!(f, " | alias={}", short_trace_name(alias))?;
                } else {
                    f.write_str(" | alias")?;
                }
            }
            AccessRouteKind::VfToPf => {
                write!(f, " | route=VF[{}]->PF", self.resolved.route.instance)?;
            }
            AccessRouteKind::PfToVf => {
                write!(f, " | route=PF->VF[{}]", self.resolved.route.instance)?;
            }
            AccessRouteKind::VfToVf => {
                write!(f, " | route=VF->VF[{}]", self.resolved.route.instance)?;
            }
            AccessRouteKind::PfToPf => {
                write!(f, " | route=PF->PF[{}]", self.resolved.route.instance)?;
            }
        }

        if !self.resolved.route.is_direct() && self.resolved.alias_name.is_some()
            && !matches!(self.resolved.route.kind, AccessRouteKind::Alias)
        {
            write!(
                f,
                " | alias={}",
                short_trace_name(self.resolved.alias_name.unwrap()),
            )?;
        }

        if let Some(split) = self.split {
            write!(f, " | split64={}", split.as_str())?;
        }

        Ok(())
    }
}

/// QEMU 设备寄存器地址空间。
///
/// `RegisterMap` 同时维护：
///
/// - 真正的寄存器节点；
/// - 按需分配的稀疏地址查询页；
/// - 软件可见地址到真实地址的 alias/routed-alias 窗口；
/// - 保留地址区；
/// - 稳定快照布局。
///
/// 旧的 `create_reg`、`create_reg_multistride`、`mmio_read` 和 `mmio_write`
/// 仍然可直接使用。复杂 PF/VF 布局推荐通过 [`RegisterMap::layout`] 构造。
pub struct RegisterMap<Ctx> {
    lookup: SparseLookup<FastEntry<Ctx>>,
    scalar_slots: Vec<ScalarSlot>,
    frozen_reads: Vec<FrozenReadBindings<Ctx>>,
    /// finalize() 时预展开的静态 alias 地址表。
    alias_lookup: SparseLookup<AliasFastEntry>,
    nodes: Vec<Arc<RegisterCell<RegNode<Ctx>>>>,
    alias_windows: Vec<AddressWindow>,
    /// 以 alias source base 为 key 保存独立访问策略，避免改变公开 AddressWindow 结构。
    alias_access_policies: HashMap<u32, AliasAccessPolicy>,
    /// repeat aperture 的静态来源实例范围，仅在布局/finalize 阶段查询。
    source_instance_windows: Vec<SourceInstanceWindow>,
    identity_windows: Vec<IdentityWindow>,
    identity_resolver: Option<IdentityResolverCallback<Ctx>>,
    domain_resolvers: HashMap<u32, IdentityResolverCallback<Ctx>>,
    identity_rejection_policy: IdentityRejectionPolicy,
    /// 全局唯一的 MMIO 前置访问检查。位于 route/mapping 之后、真实寄存器访问之前。
    pre_access: Option<PreAccessCallback<Ctx>>,
    reserved_regions: Vec<ReservedRegion>,
    map_size_bytes: usize,
    pub name_prefix: String,
    logger: SharedLogger,
    finalized: bool,
}

impl<Ctx> RegisterMap<Ctx> {
    pub fn try_new(
        size_bytes: usize,
        name: &str,
        logger: Option<SharedLogger>,
    ) -> Result<Self, RegisterMapError> {
        if size_bytes == 0
            || size_bytes % 4 != 0
            || size_bytes as u64 > u32::MAX as u64 + 1
        {
            return Err(RegisterMapError::InvalidMapSize(size_bytes));
        }

        Ok(Self {
            lookup: SparseLookup::new(size_bytes),
            scalar_slots: Vec::new(),
            frozen_reads: Vec::new(),
            alias_lookup: SparseLookup::new(size_bytes),
            nodes: Vec::new(),
            alias_windows: Vec::new(),
            alias_access_policies: HashMap::new(),
            source_instance_windows: Vec::new(),
            identity_windows: Vec::new(),
            identity_resolver: None,
            domain_resolvers: HashMap::new(),
            identity_rejection_policy: IdentityRejectionPolicy::default(),
            pre_access: None,
            reserved_regions: Vec::new(),
            map_size_bytes: size_bytes,
            name_prefix: name.to_string(),
            logger: hlog::resolve_logger(logger),
            finalized: false,
        })
    }

    pub fn new(size_bytes: usize, name: &str, logger: Option<SharedLogger>) -> Self {
        Self::try_new(size_bytes, name, logger)
            .unwrap_or_else(|error| panic!("RegisterMap::new failed: {error}"))
    }

    pub const fn size_bytes(&self) -> usize {
        self.map_size_bytes
    }

    pub fn is_finalized(&self) -> bool {
        self.finalized
    }

    /// 在单线程设备初始化结束时冻结读回调。运行时可直接借用固定的回调，
    /// 同一 Map 的 MMIO、backdoor、reset 和快照仍须由设备层串行化。
    /// 设备在调用此方法前完成读回调注册，之后可继续更新回调捕获的业务状态。
    pub fn freeze_read_bindings(&mut self) -> Result<(), RegisterMapError> {
        self.finalize()?;
        if !self.frozen_reads.is_empty() {
            return Ok(());
        }
        let mut nodes: Vec<_> = self.nodes.iter().map(|node| borrow_node_mut(node)).collect();
        self.frozen_reads = nodes.iter_mut().map(|node| {
            node.read_bindings_frozen = true;
            let shortcut = node.read_shortcut_binding.as_ref().and_then(|binding| {
                node.read_callback.as_ref()
                    .filter(|callback| Arc::ptr_eq(callback, &binding.owner))
                    .map(|_| binding.call.clone())
            });
            FrozenReadBindings {
                read: node.read_callback.clone(),
                shortcut,
                complete: node.read_complete_callback.clone(),
            }
        }).collect();
        Ok(())
    }

    /// Return true only when this logger is explicitly configured at TRACE level.
    ///
    /// `TRACE` includes DEBUG in the backend filter, so blindly submitting both an
    /// `ldebug!` and an `ltrace!` record duplicates every MMIO access.  Register
    /// access logging intentionally selects exactly one representation instead:
    /// compact DEBUG at Debug level, semantic TRACE at Trace level.
    #[inline]
    fn semantic_trace_selected(&self) -> bool {
        self.logger.level() == LogLevel::Trace.into()
    }

    /// 创建声明式寄存器布局构造器。
    pub fn layout<'a>(&'a mut self, name: impl Into<String>) -> RegLayout<'a, Ctx> {
        RegLayout::new(self, name.into())
    }

    pub fn alias_windows(&self) -> &[AddressWindow] {
        &self.alias_windows
    }

    /// 查询以 `source_base` 开始的 alias 访问策略。
    ///
    /// 旧 API 创建的 alias 返回 [`AliasAccessPolicy::READ_WRITE`]。
    pub fn alias_access_policy(
        &self,
        source_base: u32,
    ) -> Option<AliasAccessPolicy> {
        self.alias_windows
            .iter()
            .any(|window| window.source_base == source_base)
            .then(|| {
                self.alias_access_policies
                    .get(&source_base)
                    .copied()
                    .unwrap_or(AliasAccessPolicy::READ_WRITE)
            })
    }

    pub fn reserved_regions(&self) -> &[ReservedRegion] {
        &self.reserved_regions
    }

    pub fn identity_windows(&self) -> &[IdentityWindow] {
        &self.identity_windows
    }

    /// 注册整个 [`RegisterMap`] 唯一的 `pre_access` 回调。
    ///
    /// 该回调对所有 MMIO read/write 生效，执行点固定在：
    ///
    /// `resolve_access + identity + route + access-group mapping` 完成之后，
    /// 真正的 register behavior / backing-store 修改以及 `on_read` / `on_write` 之前。
    ///
    /// 设备层可以直接返回自己的 SNAFU/`std::error::Error`，例如 `Result<(), BmuError>`；
    /// 只要 [`RegCallbackError`] 实现了 `From<BmuError>`，这里会自动完成转换，
    /// 设备代码不需要手写 `map_err`。
    ///
    /// ```rust,ignore
    /// fn bmu_pre_access(
    ///     state: &mut BmuState,
    ///     info: &RegAccessInfo,
    /// ) -> Result<(), BmuError> {
    ///     if state.soft_reset_st {
    ///         return Err(BmuError::SoftResetBlocked {
    ///             offset: info.address,
    ///         });
    ///     }
    ///
    ///     if let Some(vf) = info.request_id {
    ///         if !state.vf_enabled[vf as usize] {
    ///             return Err(BmuError::VfDisabled { vf_id: vf });
    ///         }
    ///     }
    ///
    ///     Ok(())
    /// }
    ///
    /// map.set_pre_access(bmu_pre_access);
    /// ```
    pub fn set_pre_access<F, E>(&mut self, callback: F) -> &mut Self
    where
        Ctx: 'static,
        F: Fn(&mut Ctx, &RegAccessInfo) -> Result<(), E> + Send + Sync + 'static,
        RegCallbackError: From<E>,
    {
        self.pre_access = Some(Arc::new(move |ctx, info| {
            callback(ctx, info).map_err(RegCallbackError::from)
        }));
        self
    }

    /// 删除全局 `pre_access` 回调。
    pub fn clear_pre_access(&mut self) -> &mut Self {
        self.pre_access = None;
        self
    }

    /// 当前是否注册了全局 `pre_access` 回调。
    #[inline]
    pub fn has_pre_access(&self) -> bool {
        self.pre_access.is_some()
    }

    /// 注册整个 [`RegisterMap`] 唯一的动态 identity resolver。
    ///
    /// 严格语义：
    /// - 只有命中 [`IdentityWindow`] 的访问才调用 resolver；未命中时完全不调用；
    /// - 命中 identity window 后，resolver 必须返回 `Ok(resolved_id)`；
    /// - resolver 返回 `Err` 表示该软件 identity 当前没有合法映射，本次 MMIO 被软拒绝；
    /// - 命中 identity window 但没有注册 resolver 同样视为配置/访问错误，不再隐式执行
    ///   `resolved_id = request_id`；
    /// - 如果设备确实需要 identity 直通，应显式返回 `Ok(request.request_id)`。
    ///
    /// 框架不缓存返回值。每次命中 identity window 的 MMIO 访问都会在获取目标
    /// `RegNode` 可变借用之前调用该回调，因此 resolver 可以安全读取映射寄存器。
    ///
    /// 设备 resolver 可以直接返回自己的 SNAFU/`std::error::Error` 类型，和 [`set_pre_access`](Self::set_pre_access)
    /// 的使用方式一致，不需要在业务代码里手写 `.map_err(...)` / `.into()`。
    ///
    /// ```rust,ignore
    /// #[derive(Debug, thiserror::Error)]
    /// enum BmuIdentityError {
    ///     #[error("VF{request_vf} has no valid identity mapping")]
    ///     MappingNotFound { request_vf: u32 },
    /// }
    ///
    /// map.set_identity_resolver(
    ///     |ctx: &mut BmuState, request| -> Result<u32, BmuIdentityError> {
    ///         let raw = ctx.pf_regs.VF_MAP
    ///             .at(request.request_id as usize)
    ///             .backdoor_read_raw();
    ///
    ///         if raw & VF_MAP_VALID == 0 {
    ///             return Err(BmuIdentityError::MappingNotFound {
    ///                 request_vf: request.request_id,
    ///             });
    ///         }
    ///
    ///         Ok((raw & VF_MAP_ID_MASK) as u32)
    ///     },
    /// );
    /// ```
    pub fn set_identity_resolver<F, E>(&mut self, resolver: F) -> &mut Self
    where
        Ctx: 'static,
        F: Fn(&mut Ctx, IdentityResolveRequest) -> Result<u32, E>
            + Send
            + Sync
            + 'static,
        IdentityResolveError: From<E>,
    {
        self.identity_resolver = Some(Arc::new(move |ctx, request| {
            resolver(ctx, request).map_err(IdentityResolveError::from)
        }));
        self
    }

    /// 删除自定义 resolver。
    ///
    /// 注意：删除后，普通非 identity MMIO 不受影响；但任何命中 identity window 的
    /// MMIO 都会得到 [`RegisterMapError::IdentityResolverNotConfigured`]，不会再自动直通。
    pub fn clear_identity_resolver(&mut self) -> &mut Self {
        self.identity_resolver = None;
        self
    }

    pub fn set_identity_resolver_for_domain<F, E>(&mut self, domain: u32, resolver: F) -> &mut Self
    where
        Ctx: 'static,
        F: Fn(&mut Ctx, IdentityResolveRequest) -> Result<u32, E> + Send + Sync + 'static,
        IdentityResolveError: From<E>,
    {
        self.domain_resolvers.insert(domain, Arc::new(move |ctx, request| {
            resolver(ctx, request).map_err(IdentityResolveError::from)
        }));
        self
    }

    pub fn clear_identity_resolver_for_domain(&mut self, domain: u32) -> &mut Self {
        self.domain_resolvers.remove(&domain);
        self
    }

    pub fn set_identity_rejection_policy(&mut self, policy: IdentityRejectionPolicy) -> &mut Self {
        self.identity_rejection_policy = policy;
        self
    }

    #[inline]
    pub fn has_identity_resolver(&self) -> bool {
        self.identity_resolver.is_some()
    }

    /// 注册重复 aperture 的动态 identity 区域。
    #[allow(clippy::too_many_arguments)]
    pub fn register_identity_repeat_window(
        &mut self,
        base: u32,
        count: usize,
        stride: u32,
        aperture_size: u32,
        region_offset: u32,
        region_size: u32,
        domain: u32,
        mode: IdentityRemapMode,
        name: impl Into<String>,
    ) -> Result<(), RegisterMapError> {
        self.register_identity_repeat_window_with_trace(
            base,
            count,
            stride,
            aperture_size,
            region_offset,
            region_size,
            domain,
            mode,
            None,
            name,
        )
    }

    /// 注册重复 aperture 的动态 identity 区域，并配置可选的 Trace 标签。
    #[allow(clippy::too_many_arguments)]
    pub fn register_identity_repeat_window_with_trace(
        &mut self,
        base: u32,
        count: usize,
        stride: u32,
        aperture_size: u32,
        region_offset: u32,
        region_size: u32,
        domain: u32,
        mode: IdentityRemapMode,
        trace_labels: Option<IdentityTraceLabels>,
        name: impl Into<String>,
    ) -> Result<(), RegisterMapError> {
        if self.finalized {
            return Err(RegisterMapError::Finalized);
        }
        let name = name.into();
        if count == 0 || stride < aperture_size || stride % 4 != 0 {
            return Err(RegisterMapError::InvalidIdentityWindow {
                name,
                reason: "expected a non-zero count and a word-aligned stride covering the aperture"
                    .to_string(),
            });
        }
        if region_size == 0
            || u64::from(region_offset) + u64::from(region_size) > u64::from(aperture_size)
        {
            return Err(RegisterMapError::InvalidIdentityWindow {
                name,
                reason: "identity region must be non-empty and fit inside the aperture".to_string(),
            });
        }
        let window = IdentityWindow {
            base,
            count,
            stride,
            aperture_size,
            region_offset,
            region_size,
            domain,
            mode,
            trace_labels,
            name,
        };
        let last_instance =
            u32::try_from(count - 1).map_err(|_| RegisterMapError::ArithmeticOverflow)?;
        let last_base = window.instance_address(last_instance, 0)?;
        self.check_address_range(last_base, aperture_size)?;

        for existing in &self.identity_windows {
            let overlaps = if count <= existing.count {
                window.overlaps(existing)
            } else {
                existing.overlaps(&window)
            };
            if overlaps {
                return Err(RegisterMapError::IdentityWindowConflict {
                    first: window.name,
                    second: existing.name.clone(),
                });
            }
        }
        self.identity_windows.push(window);
        Ok(())
    }

    fn tag_source_instance_in_range(&mut self, base: u32, size: u32, instance: u32) {
        // 嵌套作用域先登记内层实例，保留最内层匹配。
        self.source_instance_windows.push(SourceInstanceWindow {
            base,
            size,
            instance,
        });
        self.lookup
            .for_each_entry_mut_in_byte_range(base, size, |entry| {
                entry.source_instance.get_or_insert(instance);
            });
    }

    fn static_source_instance_at(&self, address: u32) -> Option<u32> {
        self.source_instance_windows
            .iter()
            .find(|window| window.contains(address))
            .map(|window| window.instance)
    }

    fn check_address_range(&self, base: u32, size: u32) -> Result<(), RegisterMapError> {
        if size == 0 || base % 4 != 0 || size % 4 != 0 {
            return Err(RegisterMapError::InvalidWindow { base, size });
        }
        let end = base as u64 + size as u64;
        if end > self.map_size_bytes as u64 {
            return Err(RegisterMapError::AddressOutOfRange {
                offset: end.saturating_sub(1),
                map_size: self.map_size_bytes,
            });
        }
        Ok(())
    }

    fn reserved_region_containing(&self, address: u32) -> Option<&ReservedRegion> {
        self.reserved_regions.iter().find(|region| {
            let end = region.base as u64 + region.size as u64;
            address as u64 >= region.base as u64 && (address as u64) < end
        })
    }

    fn alias_source_containing(&self, address: u32) -> Option<&AddressWindow> {
        self.alias_windows
            .iter()
            .find(|window| window.contains(address))
    }

    /// 注册一个硬保留区。保留区内不能再创建真实寄存器或 alias source。
    pub fn reserve_region(
        &mut self,
        base: u32,
        size: u32,
        name: impl Into<String>,
    ) -> Result<RegRegion, RegisterMapError> {
        if self.finalized {
            return Err(RegisterMapError::Finalized);
        }
        self.check_address_range(base, size)?;
        let name = name.into();

        for region in &self.reserved_regions {
            if ranges_overlap(base, size, region.base, region.size) {
                return Err(RegisterMapError::WindowConflict {
                    first: name,
                    second: region.name.clone(),
                });
            }
        }
        for window in &self.alias_windows {
            if ranges_overlap(base, size, window.source_base, window.size) {
                return Err(RegisterMapError::WindowConflict {
                    first: name,
                    second: window.name.clone(),
                });
            }
        }
        if self.lookup.any_in_byte_range(base, size) {
            return Err(RegisterMapError::AddressConflict {
                offset: base as u64,
            });
        }

        self.reserved_regions.push(ReservedRegion {
            base,
            size,
            name: name.clone(),
        });
        Ok(RegRegion::new(base, size, name))
    }

    /// 创建普通地址镜像。事件中的 `route` 为 [`AccessRoute::ALIAS`]。
    pub fn map_alias_window(
        &mut self,
        alias_base: u32,
        target_base: u32,
        size: u32,
    ) -> Result<RegRegion, RegisterMapError> {
        self.map_alias_window_with_policy(
            alias_base,
            target_base,
            size,
            AliasAccessPolicy::READ_WRITE,
        )
    }

    /// 创建带独立访问权限的普通地址镜像。
    pub fn map_alias_window_with_policy(
        &mut self,
        alias_base: u32,
        target_base: u32,
        size: u32,
        access_policy: AliasAccessPolicy,
    ) -> Result<RegRegion, RegisterMapError> {
        self.map_routed_alias_window_with_policy(
            alias_base,
            target_base,
            size,
            AccessRoute::ALIAS,
            access_policy,
            format!("ALIAS_{alias_base:08x}_TO_{target_base:08x}"),
        )
    }

    /// 创建带来源标签的地址镜像，默认读写均允许。
    pub fn map_routed_alias_window(
        &mut self,
        source_base: u32,
        target_base: u32,
        size: u32,
        route: AccessRoute,
        name: impl Into<String>,
    ) -> Result<RegRegion, RegisterMapError> {
        self.map_routed_alias_window_with_policy(
            source_base,
            target_base,
            size,
            route,
            AliasAccessPolicy::READ_WRITE,
            name,
        )
    }

    /// 创建带来源标签和独立访问权限的地址镜像。
    ///
    /// `source_base + x` 会被解析为 `target_base + x`。源窗口不得与真实寄存器、
    /// 保留区或其他 alias source 重叠。目标可以是另一个 alias，从而形成有限链式映射；
    /// `finalize()` 会检测循环。`access_policy` 只影响 source 路径，不改变目标
    /// 寄存器自身的访问行为。
    pub fn map_routed_alias_window_with_policy(
        &mut self,
        source_base: u32,
        target_base: u32,
        size: u32,
        route: AccessRoute,
        access_policy: AliasAccessPolicy,
        name: impl Into<String>,
    ) -> Result<RegRegion, RegisterMapError> {
        if self.finalized {
            return Err(RegisterMapError::Finalized);
        }
        self.check_address_range(source_base, size)?;
        self.check_address_range(target_base, size)?;
        let name = name.into();

        if self.lookup.any_in_byte_range(source_base, size) {
            return Err(RegisterMapError::WindowOverlapsRegister {
                window: name,
            });
        }
        for region in &self.reserved_regions {
            if ranges_overlap(source_base, size, region.base, region.size) {
                return Err(RegisterMapError::WindowConflict {
                    first: name,
                    second: region.name.clone(),
                });
            }
        }
        for window in &self.alias_windows {
            if ranges_overlap(source_base, size, window.source_base, window.size) {
                return Err(RegisterMapError::WindowConflict {
                    first: name,
                    second: window.name.clone(),
                });
            }
        }

        self.alias_windows.push(AddressWindow {
            source_base,
            target_base,
            size,
            route,
            name: name.clone(),
        });
        self.alias_access_policies
            .insert(source_base, access_policy);

        if let Err(error) = self.validate_alias_graph() {
            self.alias_windows.pop();
            self.alias_access_policies.remove(&source_base);
            return Err(error);
        }

        Ok(RegRegion::new(source_base, size, name))
    }

    /// 运行时静态地址解析快路径。
    ///
    /// finalize 后直接查询预展开 alias table；初始化阶段仍使用完整窗口解析，便于
    /// 在布局尚未冻结时进行校验和调试。
    fn resolve_static_address<'a>(
        &'a self,
        original: u32,
        access_size: u8,
    ) -> Result<AliasResolution<'a>, RegisterMapError> {
        if !self.finalized {
            return self.resolve_canonical_address(original, access_size);
        }

        let word_index = (original >> LOOKUP_WORD_SHIFT) as usize;
        let lane = original & 0x3;
        let Some(entry) = (!self.alias_windows.is_empty()).then(|| self.alias_lookup.get(word_index)).flatten() else {
            return Ok(AliasResolution {
                canonical_offset: original,
                source_end: self.map_size_bytes as u64,
                route: AccessRoute::DIRECT,
                access_policy: AliasAccessPolicy::READ_WRITE,
                source_instance: None,
                used_alias: false,
                alias_name: None,
            });
        };

        if original as u64 + access_size as u64 > entry.source_end {
            return Err(RegisterMapError::AccessCrossesWindow {
                offset: original,
                size: access_size,
                window: entry.name.to_string(),
            });
        }

        Ok(AliasResolution {
            canonical_offset: entry
                .canonical_word_offset
                .checked_add(lane)
                .ok_or(RegisterMapError::ArithmeticOverflow)?,
            source_end: entry.source_end,
            route: entry.route,
            access_policy: entry.access_policy,
            source_instance: entry.source_instance,
            used_alias: true,
            alias_name: Some(entry.name.as_ref()),
        })
    }

    fn resolve_canonical_address<'a>(
        &'a self,
        original: u32,
        access_size: u8,
    ) -> Result<AliasResolution<'a>, RegisterMapError> {
        let mut current = original;
        let mut source_end = self.map_size_bytes as u64;
        let mut route = AccessRoute::DIRECT;
        let mut access_policy = AliasAccessPolicy::READ_WRITE;
        let mut source_instance = self.static_source_instance_at(original);
        let mut used_alias = false;
        let mut alias_name = None;
        let mut visited = HashSet::<u32>::new();

        for _ in 0..MAX_ALIAS_DEPTH {
            if !visited.insert(current) {
                return Err(RegisterMapError::AliasCycle { address: original });
            }

            let Some(window) = self.alias_source_containing(current) else {
                return Ok(AliasResolution {
                    canonical_offset: current,
                    source_end,
                    route,
                    access_policy,
                    source_instance,
                    used_alias,
                    alias_name,
                });
            };
            used_alias = true;
            if alias_name.is_none() {
                alias_name = Some(window.name.as_str());
            }
            if !window.route.is_direct() && window.route != AccessRoute::ALIAS {
                source_instance.get_or_insert(window.route.instance);
            }

            let access_end = current as u64 + access_size as u64;
            let window_end = window.source_base as u64 + window.size as u64;
            source_end = source_end.min(original as u64 + (window_end - current as u64));
            if access_end > window_end {
                return Err(RegisterMapError::AccessCrossesWindow {
                    offset: original,
                    size: access_size,
                    window: window.name.clone(),
                });
            }
            if route.is_direct() {
                route = window.route;
            }
            let window_policy = self
                .alias_access_policies
                .get(&window.source_base)
                .copied()
                .unwrap_or(AliasAccessPolicy::READ_WRITE);
            access_policy = access_policy.intersect(window_policy);
            current = window.translate(current)?;
        }

        Err(RegisterMapError::AliasDepthExceeded { address: original })
    }

    fn resolve_dynamic_identity<'a>(
        &'a self,
        ctx: &mut Ctx,
        bus_offset: u32,
        static_resolution: AliasResolution<'a>,
        access_size: u8,
        source_instance_hint: Option<u32>,
    ) -> Result<(AliasResolution<'a>, Option<AccessIdentity>), RegisterMapError> {
        // 软件实际访问的 bus aperture 优先。只有 bus 地址没有命中时，才尝试
        // alias 后的 canonical 地址，从而同时覆盖 VF->PF 和 PF->VF 两类镜像。
        let canonical_instance_hint = if static_resolution.canonical_offset == bus_offset {
            source_instance_hint
        } else {
            self.lookup
                .get((static_resolution.canonical_offset >> LOOKUP_WORD_SHIFT) as usize)
                .and_then(|entry| entry.source_instance)
        };
        let matched = self
            .identity_windows
            .iter()
            .find_map(|window| {
                window
                    .match_access_with_hint(
                        bus_offset,
                        access_size,
                        source_instance_hint,
                    )
                    .map(|(request_id, inner)| {
                        (window, request_id, inner, IdentityAddressSource::Bus)
                    })
            })
            .or_else(|| {
                if static_resolution.canonical_offset == bus_offset {
                    return None;
                }
                self.identity_windows.iter().find_map(|window| {
                    window
                        .match_access_with_hint(
                            static_resolution.canonical_offset,
                            access_size,
                            canonical_instance_hint,
                        )
                        .map(|(request_id, inner)| {
                            (window, request_id, inner, IdentityAddressSource::Canonical)
                        })
                })
            });

        let Some((window, request_id, inner, source)) = matched else {
            return Ok((static_resolution, None));
        };

        let request = IdentityResolveRequest {
            domain: window.domain,
            request_id,
            bus_offset,
            canonical_offset: static_resolution.canonical_offset,
            offset_in_instance: inner,
            access_size,
            route: static_resolution.route,
            source,
        };

        let resolved_id = self.invoke_window_resolver(ctx, window, request)?;

        let identity = AccessIdentity {
            domain: window.domain,
            request_id,
            resolved_id,
            mode: window.mode,
            source,
            trace_labels: window.trace_labels,
        };

        if window.mode == IdentityRemapMode::IdentityOnly {
            return Ok((static_resolution, Some(identity)));
        }

        let redirected = window.instance_address(resolved_id, inner)?;
        // 目标实例内部仍可能有静态 alias，例如 VF global window -> PF。
        let redirected_resolution = self.resolve_static_address(redirected, access_size)?;
        let effective_route = if static_resolution.route.is_direct() {
            redirected_resolution.route
        } else {
            static_resolution.route
        };
        let source_instance = source_instance_hint
            .or(static_resolution.source_instance)
            .or(Some(request_id))
            .or(redirected_resolution.source_instance);
        let used_alias = static_resolution.used_alias || redirected_resolution.used_alias;
        let alias_name = static_resolution.alias_name.or(redirected_resolution.alias_name);

        Ok((
            AliasResolution {
                canonical_offset: redirected_resolution.canonical_offset,
                source_end: static_resolution.source_end,
                route: effective_route,
                access_policy: static_resolution
                    .access_policy
                    .intersect(redirected_resolution.access_policy),
                source_instance,
                used_alias,
                alias_name,
            },
            Some(identity),
        ))
    }

    #[inline]
    fn invoke_window_resolver(
        &self,
        ctx: &mut Ctx,
        window: &IdentityWindow,
        request: IdentityResolveRequest,
    ) -> Result<u32, RegisterMapError> {
        let request_id = request.request_id;
        let resolver = self.domain_resolvers.get(&window.domain).or(self.identity_resolver.as_ref())
            .ok_or_else(|| RegisterMapError::IdentityResolverNotConfigured {
                domain: window.domain,
                request_id,
                window: window.name.clone(),
            })?;
        let resolved_id = resolver(ctx, request).map_err(|error| RegisterMapError::IdentityResolutionFailed {
            domain: window.domain,
            request_id,
            reason: format_identity_resolve_error_chain(&error),
        })?;
        if resolved_id as usize >= window.count {
            return Err(RegisterMapError::InvalidIdentityTarget {
                domain: window.domain,
                request_id,
                resolved_id,
                count: window.count,
            });
        }
        Ok(resolved_id)
    }

    fn validate_alias_graph(&self) -> Result<(), RegisterMapError> {
        for window in &self.alias_windows {
            self.resolve_canonical_address(window.source_base, 4)?;
            let last = window
                .source_base
                .checked_add(window.size - 4)
                .ok_or(RegisterMapError::ArithmeticOverflow)?;
            self.resolve_canonical_address(last, 4)?;
        }
        Ok(())
    }

    /// 校验布局，预计算静态 alias 查询表并冻结地址映射。
    pub fn finalize(&mut self) -> Result<(), RegisterMapError> {
        if self.finalized {
            return Ok(());
        }
        self.validate_integrity()?;

        let mut alias_lookup = SparseLookup::new(self.map_size_bytes);
        for window in &self.alias_windows {
            let name = Arc::<str>::from(window.name.as_str());
            let start = u64::from(window.source_base);
            let end = start + u64::from(window.size);
            for source in (start..end).step_by(4) {
                let resolution = self.resolve_canonical_address(source as u32, 4)?;
                alias_lookup.insert(
                    (source >> LOOKUP_WORD_SHIFT) as usize,
                    AliasFastEntry {
                        canonical_word_offset: resolution.canonical_offset,
                        target_entry: self.lookup
                            .entry_id((resolution.canonical_offset >> LOOKUP_WORD_SHIFT) as usize)
                            .map_or(EMPTY_LOOKUP_ENTRY, |entry| entry as u32),
                        route: resolution.route,
                        access_policy: resolution.access_policy,
                        source_instance: resolution.source_instance,
                        source_end: resolution.source_end,
                        name: Arc::clone(&name),
                    },
                )?;
            }
        }
        let node_ids: HashMap<_, _> = self.nodes.iter().enumerate()
            .map(|(index, node)| (Arc::as_ptr(node), index as u32))
            .collect();
        self.scalar_slots = self.lookup.entries.iter().map(|entry| ScalarSlot {
            node_index: node_ids[&Arc::as_ptr(&entry.node)],
            linear_index: entry.linear_index,
            lane: entry.internal_byte_offset,
        }).collect();
        self.alias_lookup = alias_lookup;
        self.finalized = true;
        Ok(())
    }

    pub fn validate_integrity(&self) -> Result<(), RegisterMapError> {
        for node_rc in &self.nodes {
            let node = borrow_node(node_rc);
            let expected = checked_dims_product(&node.dims)
                .ok_or(RegisterMapError::ArithmeticOverflow)?;
            if expected != node.data.len() {
                return Err(RegisterMapError::InvalidNodeDataLength {
                    expected,
                    actual: node.data.len(),
                });
            }
        }

        let mut first_error: Option<RegisterMapError> = None;
        self.lookup.for_each_entry(|word_index, entry| {
            if first_error.is_some() {
                return;
            }
            let node_rc = &entry.node;
            let node = borrow_node(node_rc);

            if entry.linear_index as usize >= node.data.len() {
                first_error = Some(RegisterMapError::InvalidLinearIndex {
                    index: entry.linear_index,
                    len: node.data.len(),
                });
                return;
            }
            if let Some(wide) = &node.wide {
                let lane = usize::from(entry.internal_byte_offset);
                if lane % 4 != 0 || lane >= wide.bytes {
                    first_error = Some(RegisterMapError::InvalidEntryByteOffset(entry.internal_byte_offset));
                }
                return;
            }
            if entry.internal_byte_offset != 0 && entry.internal_byte_offset != 4 {
                first_error = Some(RegisterMapError::InvalidEntryByteOffset(
                    entry.internal_byte_offset,
                ));
                return;
            }

            if node.is_64bit {
                let paired_word = if entry.internal_byte_offset == 0 {
                    word_index.checked_add(1)
                } else {
                    word_index.checked_sub(1)
                };
                let Some(paired_word) = paired_word else {
                    first_error = Some(RegisterMapError::Invalid64BitPair {
                        offset: (word_index as u64) << LOOKUP_WORD_SHIFT,
                    });
                    return;
                };
                let Some(pair) = self.lookup.get(paired_word) else {
                    first_error = Some(RegisterMapError::Invalid64BitPair {
                        offset: (word_index as u64) << LOOKUP_WORD_SHIFT,
                    });
                    return;
                };
                let expected_offset = if entry.internal_byte_offset == 0 { 4 } else { 0 };
                let valid = pair.internal_byte_offset == expected_offset
                    && pair.linear_index == entry.linear_index
                    && Arc::ptr_eq(&pair.node, node_rc);
                if !valid {
                    first_error = Some(RegisterMapError::Invalid64BitPair {
                        offset: (word_index as u64) << LOOKUP_WORD_SHIFT,
                    });
                }
            } else if entry.internal_byte_offset != 0 {
                first_error = Some(RegisterMapError::Invalid64BitPair {
                    offset: (word_index as u64) << LOOKUP_WORD_SHIFT,
                });
            }
        });
        if let Some(error) = first_error {
            return Err(error);
        }

        self.validate_alias_graph()?;
        self.build_snapshot_layout()?;
        Ok(())
    }

    fn build_snapshot_layout(&self) -> Result<Vec<SnapshotSlot<Ctx>>, SnapshotError> {
        let mut slots = Vec::<SnapshotSlot<Ctx>>::new();
        let mut seen_ids = HashSet::<String>::new();
        let mut seen_orders = HashSet::<u32>::new();

        for node_rc in &self.nodes {
            let (stable_id, order, kind, len_words) = {
                let node = borrow_node(node_rc);
                (
                    node.snapshot.stable_id.clone(),
                    node.snapshot.order,
                    node.snapshot.kind,
                    node.snapshot_values().len(),
                )
            };

            if kind != SnapshotKind::Migratable {
                continue;
            }
            if stable_id.is_empty() {
                return Err(SnapshotError::EmptyStableId);
            }
            if !seen_ids.insert(stable_id.clone()) {
                return Err(SnapshotError::DuplicateStableId(stable_id));
            }
            if let Some(order) = order {
                if !seen_orders.insert(order) {
                    return Err(SnapshotError::DuplicateOrder(order));
                }
            }

            slots.push(SnapshotSlot {
                stable_id,
                order,
                start_word: 0,
                len_words,
                node: Arc::clone(node_rc),
            });
        }

        slots.sort_by(|a, b| match (a.order, b.order) {
            (Some(a_order), Some(b_order)) => a_order
                .cmp(&b_order)
                .then_with(|| a.stable_id.cmp(&b.stable_id)),
            (Some(_), None) => cmp::Ordering::Less,
            (None, Some(_)) => cmp::Ordering::Greater,
            (None, None) => a.stable_id.cmp(&b.stable_id),
        });

        let mut start = 0usize;
        for slot in &mut slots {
            slot.start_word = start;
            start = start
                .checked_add(slot.len_words)
                .expect("snapshot layout word count overflow");
        }

        Ok(slots)
    }

    pub fn describe_snapshot_layout(&self) -> Result<Vec<SnapshotLayoutDesc>, SnapshotError> {
        let layout = self.build_snapshot_layout()?;
        Ok(layout
            .into_iter()
            .map(|slot| SnapshotLayoutDesc {
                stable_id: slot.stable_id,
                order: slot.order,
                start_word: slot.start_word,
                len_words: slot.len_words,
            })
            .collect())
    }

    pub fn snapshot_schema(&self) -> Result<SnapshotSchema, SnapshotError> {
        let slots = self.describe_snapshot_layout()?;
        let total_words = slots
            .last()
            .map(|slot| slot.start_word + slot.len_words)
            .unwrap_or(0);
        Ok(SnapshotSchema {
            format_version: SNAPSHOT_FORMAT_VERSION,
            total_words,
            layout_hash: snapshot_layout_hash(&slots),
            slots,
        })
    }

    pub fn total_snapshot_data_count(&self) -> Result<usize, SnapshotError> {
        Ok(self.snapshot_schema()?.total_words)
    }

    pub fn total_node_data_count(&self) -> usize {
        self.nodes
            .iter()
            .map(|node| borrow_node(node).data.len())
            .sum()
    }

pub fn try_add_node_multistride(
        &mut self,
        node: Arc<RegisterCell<RegNode<Ctx>>>,
        base_addr: u32,
        strides_bytes: &[u32],
    ) -> Result<(), RegisterMapError> {
        if self.finalized {
            return Err(RegisterMapError::Finalized);
        }
        if base_addr % 4 != 0 {
            return Err(RegisterMapError::UnalignedBase(base_addr));
        }

        let node_guard = borrow_node(&node);
        if node_guard.dims.len() != strides_bytes.len() {
            return Err(RegisterMapError::DimensionStrideMismatch {
                dims: node_guard.dims.len(),
                strides: strides_bytes.len(),
            });
        }
        if node_guard.dims.iter().any(|&dim| dim == 0) {
            return Err(RegisterMapError::ZeroDimension);
        }
        for &stride in strides_bytes {
            if stride % 4 != 0 {
                return Err(RegisterMapError::UnalignedStride(stride));
            }
        }

        let expected = checked_dims_product(&node_guard.dims)
            .ok_or(RegisterMapError::ArithmeticOverflow)?;
        if expected != node_guard.data.len() {
            return Err(RegisterMapError::InvalidNodeDataLength {
                expected,
                actual: node_guard.data.len(),
            });
        }
        if node_guard.data.len() > u32::MAX as usize {
            return Err(RegisterMapError::ArithmeticOverflow);
        }

        let start_word = (base_addr >> LOOKUP_WORD_SHIFT) as usize;
        let stride_words: Vec<usize> = strides_bytes
            .iter()
            .map(|stride| (*stride >> LOOKUP_WORD_SHIFT) as usize)
            .collect();
        let mut pending = Vec::<(usize, FastEntry<Ctx>)>::new();
        let mut pending_words = HashSet::<usize>::new();
        let register_words = match &node_guard.wide {
            Some(wide) => wide.bytes.div_ceil(4),
            None if node_guard.is_64bit => 2,
            None => 1,
        };

        for linear in 0..node_guard.data.len() {
            let mut word_delta = 0usize;
            let mut remaining = linear;
            for dim_index in (0..node_guard.dims.len()).rev() {
                let coord = remaining % node_guard.dims[dim_index];
                remaining /= node_guard.dims[dim_index];
                word_delta = word_delta
                    .checked_add(
                        coord
                            .checked_mul(stride_words[dim_index])
                            .ok_or(RegisterMapError::ArithmeticOverflow)?,
                    )
                    .ok_or(RegisterMapError::ArithmeticOverflow)?;
            }

            let low_word = start_word
                .checked_add(word_delta)
                .ok_or(RegisterMapError::ArithmeticOverflow)?;
            let name = if node_guard.name_cache.is_empty() {
                RegNode::<Ctx>::generate_name(&node_guard.raw_name, &node_guard.dims, linear)
            } else {
                node_guard.name_cache[linear].clone()
            };

            let mut append = |word_index: usize,
                              internal_byte_offset: u8,
                              full_name: String|
             -> Result<(), RegisterMapError> {
                let address = (word_index as u64) << LOOKUP_WORD_SHIFT;
                if address + 4 > self.map_size_bytes as u64 {
                    return Err(RegisterMapError::AddressOutOfRange {
                        offset: address,
                        map_size: self.map_size_bytes,
                    });
                }
                let address_u32 = address as u32;
                if let Some(region) = self.reserved_region_containing(address_u32) {
                    return Err(RegisterMapError::AddressInsideReservedRegion {
                        offset: address_u32,
                        region: region.name.clone(),
                    });
                }
                if let Some(window) = self.alias_source_containing(address_u32) {
                    return Err(RegisterMapError::AddressInsideAliasSource {
                        offset: address_u32,
                        window: window.name.clone(),
                    });
                }
                if self.lookup.contains(word_index) || !pending_words.insert(word_index) {
                    return Err(RegisterMapError::AddressConflict { offset: address });
                }
                let element_index =
                    RegElementIndex::from_dims(&node_guard.dims, linear);
                pending.push((
                    word_index,
                    FastEntry {
                        node: Arc::clone(&node),
                        linear_index: linear as u32,
                        element_index,
                        full_name: Arc::<str>::from(full_name),
                        internal_byte_offset,
                        source_instance: self.static_source_instance_at(address_u32),
                    },
                ));
                Ok(())
            };

            append(low_word, 0, name.clone())?;
            for lane in 1..register_words {
                append(
                    low_word
                        .checked_add(lane)
                        .ok_or(RegisterMapError::ArithmeticOverflow)?,
                    (lane * 4) as u8,
                    name.clone(),
                )?;
            }
        }

        drop(node_guard);
        for (word_index, entry) in pending {
            self.lookup.insert(word_index, entry)?;
        }
        if !self
            .nodes
            .iter()
            .any(|existing| Arc::ptr_eq(existing, &node))
        {
            self.nodes.push(node);
        }
        Ok(())
    }

    pub fn add_node_multistride(
        &mut self,
        node: Arc<RegisterCell<RegNode<Ctx>>>,
        base_addr: u32,
        strides_bytes: &[u32],
    ) {
        self.try_add_node_multistride(node, base_addr, strides_bytes)
            .unwrap_or_else(|error| panic!("RegisterMap add_node_multistride failed: {error}"));
    }

    /// 受检版本：创建标准单体寄存器。
    pub fn try_create_reg<T: RegisterValue>(
        &mut self,
        addr: u32,
        name: &str,
    ) -> Result<TypedReg<T, Ctx>, RegisterMapError> {
        let value_size = validate_register_value_type::<T>();
        let node = Arc::new(RegisterCell::new(RegNode::new(
            name.to_string(),
            vec![1],
            mask_for_bytes(value_size),
            0,
            value_size == 8,
        )));
        borrow_node_mut(&node).value_size = value_size as u8;
        self.try_add_node_multistride(Arc::clone(&node), addr, &[0])?;
        Ok(TypedReg::new(node, 0))
    }

    /// 兼容旧 API：创建失败时 panic。
    pub fn create_reg<T: RegisterValue>(&mut self, addr: u32, name: &str) -> TypedReg<T, Ctx> {
        self.try_create_reg(addr, name)
            .unwrap_or_else(|error| panic!("RegisterMap create_reg failed: {error}"))
    }

    /// 受检版本：创建多维、非连续 stride 寄存器数组。
    pub fn try_create_reg_multistride<T: RegisterValue>(
        &mut self,
        offset: u32,
        dims: Vec<usize>,
        strides: Vec<u32>,
        name: &str,
    ) -> Result<TypedReg<T, Ctx, DynamicIndex>, RegisterMapError> {
        let value_size = validate_register_value_type::<T>();
        let node = Arc::new(RegisterCell::new(RegNode::new(
            name.to_string(),
            dims,
            mask_for_bytes(value_size),
            0,
            value_size == 8,
        )));
        borrow_node_mut(&node).value_size = value_size as u8;
        self.try_add_node_multistride(Arc::clone(&node), offset, &strides)?;
        Ok(TypedReg::new(node, 0))
    }

    /// 兼容旧 API：创建失败时 panic。
    pub fn create_reg_multistride<T: RegisterValue>(
        &mut self,
        offset: u32,
        dims: Vec<usize>,
        strides: Vec<u32>,
        name: &str,
    ) -> TypedReg<T, Ctx, DynamicIndex> {
        self.try_create_reg_multistride(offset, dims, strides, name)
            .unwrap_or_else(|error| {
                panic!("RegisterMap create_reg_multistride failed: {error}")
            })
    }

fn resolve_access<'a>(
        &'a self,
        ctx: &mut Ctx,
        bus_offset: u32,
        access_size: u8,
    ) -> Result<ResolvedAccess<'a, Ctx>, RegisterMapError> {
        if !matches!(access_size, 1 | 2 | 4 | 8) {
            return Err(RegisterMapError::InvalidAccessSize(access_size));
        }
        if bus_offset % access_size as u32 != 0 {
            return Err(RegisterMapError::UnalignedAccess {
                offset: bus_offset,
                size: access_size,
            });
        }
        if bus_offset as u64 + access_size as u64 > self.map_size_bytes as u64 {
            return Err(RegisterMapError::AddressOutOfRange {
                offset: bus_offset as u64,
                map_size: self.map_size_bytes,
            });
        }

        let bus_word_index = (bus_offset >> LOOKUP_WORD_SHIFT) as usize;
        let static_resolution = self.resolve_static_address(bus_offset, access_size)?;
        // Alias fast entry 已经携带 source instance；直接路径再查询真实 entry。
        // 这样每次 MMIO 只查询一次 alias lookup，不为构造 identity hint 重复解码。
        let alias_resolved_offset = static_resolution.canonical_offset;
        let (address_resolution, identity) = if self.identity_windows.is_empty() {
            (static_resolution, None)
        } else {
            let source_instance_hint = static_resolution
                .source_instance
                .or_else(|| self.lookup.get(bus_word_index).and_then(|entry| entry.source_instance))
                .or_else(|| {
                    if self.finalized {
                        None
                    } else {
                        self.static_source_instance_at(bus_offset)
                    }
                });
            self.resolve_dynamic_identity(
                ctx, bus_offset, static_resolution, access_size, source_instance_hint,
            )?
        };
        let canonical_offset = address_resolution.canonical_offset;
        let word_index = (canonical_offset >> LOOKUP_WORD_SHIFT) as usize;
        let entry = self
            .lookup
            .get(word_index)
            .ok_or(RegisterMapError::UnmappedAddress {
                offset: canonical_offset,
            })?;
        let node = &entry.node;

        let source_instance = address_resolution
            .source_instance
            .or(entry.source_instance);
        let is_alias = address_resolution.used_alias;
        let alias_name = address_resolution.alias_name;

        if access_size == 8 {
            let node_guard = borrow_node(node);
            let wide = node_guard.wide.is_some();
            if canonical_offset % 8 != 0 || entry.internal_byte_offset % 8 != 0 {
                return Err(RegisterMapError::UnalignedAccess {
                    offset: bus_offset,
                    size: access_size,
                });
            }
            if !node_guard.is_64bit && !wide {
                return Err(RegisterMapError::Invalid64BitPair {
                    offset: canonical_offset as u64,
                });
            }
            let high = self
                .lookup
                .get(word_index + 1)
                .ok_or(RegisterMapError::Invalid64BitPair {
                    offset: canonical_offset as u64,
                })?;
            let valid = high.internal_byte_offset == entry.internal_byte_offset + 4
                && high.linear_index == entry.linear_index
                && Arc::ptr_eq(&high.node, node);
            if !valid {
                return Err(RegisterMapError::Invalid64BitPair {
                    offset: canonical_offset as u64,
                });
            }

            return Ok(ResolvedAccess {
                node,
                linear_index: entry.linear_index,
                element_index: entry.element_index,
                internal_byte_offset: entry.internal_byte_offset,
                access_size,
                bus_offset,
                bus_address: u64::from(bus_offset),
                alias_resolved_offset,
                canonical_offset,
                route: address_resolution.route,
                source_instance,
                identity,
                alias_access_policy: address_resolution.access_policy,
                is_alias,
                alias_name,
                full_name: &entry.full_name,
            });
        }

        let lane = (canonical_offset & 0x3) as u8;
        if lane + access_size > 4 {
            return Err(RegisterMapError::AccessCrossesWord {
                offset: bus_offset,
                size: access_size,
            });
        }

        Ok(ResolvedAccess {
            node,
            linear_index: entry.linear_index,
            element_index: entry.element_index,
            internal_byte_offset: entry.internal_byte_offset + lane,
            access_size,
            bus_offset,
            bus_address: u64::from(bus_offset),
            alias_resolved_offset,
            canonical_offset,
            route: address_resolution.route,
            source_instance,
            identity,
            alias_access_policy: address_resolution.access_policy,
            is_alias,
            alias_name,
            full_name: &entry.full_name,
        })
    }

    #[inline]
    fn invalid_read_value(_access_size: u8) -> RegData {
        0
    }

    #[named]
    fn warn_alias_access_denied(
        &self,
        operation: &str,
        resolved: &ResolvedAccess<'_, Ctx>,
        action: DeniedAccessAction,
        attempted_value: Option<RegData>,
    ) {
        let aliases = resolved
            .alias_name
            .unwrap_or("<unknown-alias>");
        let value = attempted_value
            .map(|value| format!("{value:#x}"))
            .unwrap_or_else(|| "-".to_string());
        lwarn!(
            self.logger,
            "{} Alias access denied: op={}, action={}, aliases={}, bus={:#x}, canonical={:#x}, size={}B, value={}, route={:?}, identity={:?}, target={}",
            self.name_prefix,
            operation,
            action,
            aliases,
            resolved.bus_offset,
            resolved.canonical_offset,
            resolved.access_size,
            value,
            resolved.route,
            resolved.identity,
            resolved.full_name,
        );
    }

/// identity 解析失败属于设备语义上的访问拒绝，而不是 QEMU 总线 fault。
    ///
    /// MMIO 顶层会把这些错误转换成：read -> magic + OK，write -> ignored + OK。
    /// `resolve_address_with_identity()` 等纯解析 API 仍会原样返回错误，便于初始化/调试发现问题。
    #[inline]
    fn is_soft_identity_rejection(error: &RegisterMapError) -> bool {
        matches!(
            error,
            RegisterMapError::IdentityResolverNotConfigured { .. }
                | RegisterMapError::IdentityResolutionFailed { .. }
                | RegisterMapError::InvalidIdentityTarget { .. }
        )
    }

    fn classify_map_error(error: &RegisterMapError) -> RegMemTxResult {
        match error {
            RegisterMapError::UnmappedAddress { .. }
            | RegisterMapError::AddressOutOfRange { .. }
            | RegisterMapError::AddressInsideReservedRegion { .. }
            | RegisterMapError::AddressInsideAliasSource { .. }
            | RegisterMapError::AliasCycle { .. }
            | RegisterMapError::AliasDepthExceeded { .. }
            | RegisterMapError::AccessCrossesWindow { .. } => RegMemTxResult::DecodeError,

            RegisterMapError::UnsupportedRegisterAccessWidth { .. }
            | RegisterMapError::InvalidSplit64Access { .. }
            | RegisterMapError::InvalidAccessSize(_)
            | RegisterMapError::UnalignedAccess { .. }
            | RegisterMapError::AccessCrossesWord { .. }
            | RegisterMapError::Invalid64BitPair { .. }
            | RegisterMapError::RegisterAccessOutsideValue { .. } => {
                RegMemTxResult::Unsupported
            }

            RegisterMapError::IdentityResolverNotConfigured { .. }
            | RegisterMapError::IdentityResolutionFailed { .. }
            | RegisterMapError::InvalidIdentityTarget { .. } => RegMemTxResult::AccessError,

            _ => RegMemTxResult::DeviceError,
        }
    }

    fn validate_resolved_access(
        &self,
        resolved: &ResolvedAccess<'_, Ctx>,
        kind: RegTransactionKind,
    ) -> Result<(), RegisterMapError> {
        let node = borrow_node(resolved.node);
        let policy = node.access_width_policy;

        if !policy.allows(resolved.access_size) {
            return Err(RegisterMapError::UnsupportedRegisterAccessWidth {
                register: resolved.full_name.to_string(),
                size: resolved.access_size,
                allowed_bits: policy.allowed_bits(),
            });
        }

        let end = usize::from(resolved.internal_byte_offset) + usize::from(resolved.access_size);
        let value_size = node.wide.as_ref().map_or(usize::from(node.value_size), |wide| wide.bytes);
        if end > value_size {
            return Err(RegisterMapError::RegisterAccessOutsideValue {
                register: resolved.full_name.to_string(),
                internal_offset: resolved.internal_byte_offset,
                size: resolved.access_size,
                value_size: u8::try_from(value_size).unwrap_or(u8::MAX),
            });
        }

        if matches!(policy.alignment, RegisterAlignment::RegisterBase)
            && resolved.internal_byte_offset != 0
        {
            return Err(RegisterMapError::UnalignedAccess {
                offset: resolved.bus_offset,
                size: resolved.access_size,
            });
        }

        if node.is_64bit && resolved.access_size != 8 {
            let split_requires_word = match kind {
                RegTransactionKind::Read => !matches!(
                    node.split64_policy.read,
                    Split64ReadPolicy::Independent
                ),
                RegTransactionKind::Write => !matches!(
                    node.split64_policy.write,
                    Split64WritePolicy::Independent
                ),
            };
            let native_only = match kind {
                RegTransactionKind::Read => {
                    matches!(node.split64_policy.read, Split64ReadPolicy::Native64Only)
                }
                RegTransactionKind::Write => {
                    matches!(node.split64_policy.write, Split64WritePolicy::Native64Only)
                }
            };
            if native_only || (split_requires_word && resolved.access_size != 4) {
                return Err(RegisterMapError::InvalidSplit64Access {
                    register: resolved.full_name.to_string(),
                    operation: match kind {
                        RegTransactionKind::Read => "read",
                        RegTransactionKind::Write => "write",
                    },
                    internal_offset: resolved.internal_byte_offset,
                    size: resolved.access_size,
                    policy: format!("{:?}", node.split64_policy),
                });
            }
        }

        Ok(())
    }

    #[inline]
    fn make_access_info(
        resolved: &ResolvedAccess<'_, Ctx>,
        kind: RegTransactionKind,
        raw_data: RegData,
        bus_data: RegData,
        bus_mask: RegData,
        stored_before: RegData,
        stored_after: RegData,
    ) -> RegAccessInfo {
        let (request_id, resolved_id, identity_domain, identity_mode, identity_source) =
            match resolved.identity {
                Some(identity) => (
                    Some(identity.request_id),
                    Some(identity.resolved_id),
                    Some(identity.domain),
                    Some(identity.mode),
                    Some(identity.source),
                ),
                None => (None, None, None, None, None),
            };

        RegAccessInfo {
            kind,
            address: resolved.bus_address,
            alias_resolved_address: resolved.alias_resolved_offset as u64,
            resolved_address: resolved.canonical_offset as u64,
            size: resolved.access_size,
            internal_byte_offset: resolved.internal_byte_offset,
            request_index: resolved.element_index,
            index: resolved.element_index,
            raw_data,
            bus_data,
            bus_mask,
            stored_before,
            stored_after,
            route: resolved.route,
            alias_access_policy: resolved.alias_access_policy,
            source_instance: resolved.source_instance,
            request_id,
            resolved_id,
            identity_domain,
            identity_mode,
            identity_source,
            access_group: None,
            index_fields: RegAccessFieldSet::default(),
            mapped_fields: RegAccessFieldSet::default(),
            is_alias: resolved.is_alias,
        }
    }

    #[named]
    fn run_access_derivations(
        &self,
        ctx: &mut Ctx,
        resolved: &ResolvedAccess<'_, Ctx>,
        info: &mut RegAccessInfo,
    ) -> RegAccessDeriveResult<()> {
        // 不能在执行 resolver 时持有目标 RegNode 的 RefCell 借用；resolver 允许通过
        // backdoor 读取映射寄存器。规则列表只在初始化阶段变化，因此这里克隆 Arc。
        let rules = Arc::clone(&borrow_node(resolved.node).access_derivations);
        for rule in rules.iter() {
            info.access_group = rule.diagnostic_name;
            if let Err(error) = (rule.callback)(ctx, info) {
                let error = error.with_rule(&rule.name);
                lerror!(
                    self.logger,
                    "{} Access derivation failed: target={}, bus={:#x}, canonical={:#x}, route={:?}, identity={:?}, result={:?}, error={}",
                    self.name_prefix,
                    resolved.full_name,
                    resolved.bus_offset,
                    resolved.canonical_offset,
                    resolved.route,
                    resolved.identity,
                    error.result,
                    error,
                );
                return Err(error);
            }
        }
        Ok(())
    }

    /// 将 access-group derive 结果应用到真正的寄存器数组 element。
    ///
    /// DSL `derive { LPool { ... otherwise: passthrough(VlPool); } }` 会让 LPool
    /// 继承 VlPool 对应的数组维度。这里在任何 read/write behavior 和 backing-store
    /// 修改前，把该维度替换成 mapped value，并重算最终 linear index。
    fn apply_access_mapping(
        &self,
        resolved: &mut ResolvedAccess<'_, Ctx>,
        info: &mut RegAccessInfo,
    ) -> RegAccessDeriveResult<()> {
        let node = borrow_node(resolved.node);
        let rank = resolved.element_index.rank();
        let mut coordinates = [0u32; MAX_REG_DIMS];
        coordinates[..rank].copy_from_slice(resolved.element_index.coordinates());

        let mut dimension_values: [Option<u32>; MAX_REG_DIMS] = [None; MAX_REG_DIMS];
        let mut changed = false;

        for entry in info.mapped_fields.initialized() {
            let Some(dimension) = entry.source_dimension else {
                continue;
            };
            let dimension = dimension as usize;
            if dimension >= rank {
                return Err(RegAccessDeriveError::device_error(format!(
                    "mapped element route targets dimension {}, but register rank is {}",
                    dimension,
                    rank,
                )));
            }
            if entry.value > u32::MAX as u64 {
                return Err(RegAccessDeriveError::access_error(format!(
                    "mapped element value {:#x} for dimension {} exceeds u32",
                    entry.value,
                    dimension,
                )));
            }
            let mapped = entry.value as u32;

            if let Some(existing) = dimension_values[dimension] {
                if existing != mapped {
                    return Err(RegAccessDeriveError::device_error(format!(
                        "multiple mapped fields route dimension {} to conflicting values {} and {}",
                        dimension,
                        existing,
                        mapped,
                    )));
                }
            } else {
                dimension_values[dimension] = Some(mapped);
            }

            let bound = node.dims[dimension];
            if (mapped as usize) >= bound {
                return Err(RegAccessDeriveError::access_error(format!(
                    "mapped element coordinate dim{}={} is outside dimension size {}",
                    dimension,
                    mapped,
                    bound,
                )));
            }

            if coordinates[dimension] != mapped {
                coordinates[dimension] = mapped;
                changed = true;
            }
        }

        if !changed {
            return Ok(());
        }

        let mut linear = 0usize;
        for dimension in 0..rank {
            linear = linear
                .checked_mul(node.dims[dimension])
                .and_then(|value| value.checked_add(coordinates[dimension] as usize))
                .ok_or_else(|| {
                    RegAccessDeriveError::device_error(
                        "mapped element linear-index calculation overflow",
                    )
                })?;
        }

        if linear >= node.data.len() {
            return Err(RegAccessDeriveError::device_error(format!(
                "mapped element linear index {} exceeds backing element count {}",
                linear,
                node.data.len(),
            )));
        }

        let mapped_index = RegElementIndex::from_dims(&node.dims, linear);
        drop(node);

        resolved.linear_index = mapped_index.linear();
        resolved.element_index = mapped_index;
        info.index = mapped_index;
        Ok(())
    }

    /// 把 callback error 的标准 `Error::source()` 链格式化成多行因果块。
    ///
    /// v8.16 不依赖 SNAFU unstable provider API，也不对业务 error 做 downcast。
    /// `#[register_error]` 已经让每个逻辑 error layer 的 Display 自带 `at file:line:column`；
    /// 这里仅稳定遍历标准 source chain 并统一排版。
    ///
    /// 只在真正发生 error 的冷路径分配字符串，不进入正常 MMIO 热路径。
    fn format_callback_error_chain(error: &RegCallbackError) -> String {
        let mut text = error.message.clone();

        // `error.message` 已经是最外层 source 的 Display，因此从 source.source()
        // 开始展开，避免把最外层错误重复打印两次。
        let mut source = error.source().and_then(|source| source.source());
        let mut depth = 0usize;
        while let Some(cause) = source {
            depth += 1;
            text.push_str(&format!("\n  caused by[{depth}]:"));
            for line in cause.to_string().split('\n') {
                text.push_str("\n    ");
                text.push_str(line);
            }
            source = cause.source();
        }

        text
    }

    /// 给多行 payload 的每一行增加统一缩进，使一条 spdlog record 在文本文件里仍然
    /// 能明显看出属于同一个错误块。只在 error 冷路径使用。
    fn indent_multiline(text: &str, indent: &str) -> String {
        let mut output = String::with_capacity(text.len() + indent.len() * 4);
        for (index, line) in text.split('\n').enumerate() {
            if index != 0 {
                output.push('\n');
            }
            output.push_str(indent);
            output.push_str(line);
        }
        output
    }

    #[named]
    fn log_callback_error(
        &self,
        operation: &str,
        resolved: &ResolvedAccess<'_, Ctx>,
        error: &RegCallbackError,
    ) {
        let error_chain = Self::format_callback_error_chain(error);
        let error_block = Self::indent_multiline(&error_chain, "    ");
        let location = error.location();

        // 仍然只发出一个 lerror!/spdlog record。换行只属于 payload，避免并发时把
        // callback error 拆成多条日志；统一缩进让 continuation lines 视觉上属于首行。
        lerror!(
            self.logger,
            "{} {} callback failed:\n  target    : {}\n  bus       : {:#x}\n  canonical : {:#x}\n  size      : {}B\n  route     : {:?}\n  identity  : {:?}\n  callback_origin: {}:{}:{}\n  error:\n{}",
            self.name_prefix,
            operation,
            RegTraceName { resolved },
            resolved.bus_offset,
            resolved.canonical_offset,
            resolved.access_size,
            resolved.route,
            resolved.identity,
            location.file(),
            location.line(),
            location.column(),
            error_block,
        );
    }

    #[inline]
    fn try_scalar_access(
        &self,
        offset: u32,
        size: u8,
        kind: RegTransactionKind,
    ) -> Option<ScalarSelection<'_, Ctx>> {
        if !self.finalized
            || !matches!(size, 1 | 2 | 4)
            || offset & (u32::from(size) - 1) != 0
            || self.pre_access.is_some()
            || !self.identity_windows.is_empty()
        {
            return None;
        }
        let index = (offset >> LOOKUP_WORD_SHIFT) as usize;
        let (entry_id, alias) = match self.lookup.entry_id(index) {
            Some(entry) => (entry, None),
            None => {
                let alias = self.alias_lookup.get(index)?;
                let allowed = match kind {
                    RegTransactionKind::Read => alias.access_policy.allows_read(),
                    RegTransactionKind::Write => alias.access_policy.allows_write(),
                };
                if !allowed || u64::from(offset) + u64::from(size) > alias.source_end {
                    return None;
                }
                (alias.target_entry as usize, Some(alias))
            }
        };
        let slot = self.scalar_slots.get(entry_id)?;
        Some(ScalarSelection {
            access: ScalarAccess {
                node: self.nodes.get(slot.node_index as usize)?,
                index: slot.linear_index as usize,
                lane: slot.lane + (offset & 3) as u8,
            },
            entry_id,
            node_index: slot.node_index as usize,
            alias,
        })
    }

    #[inline]
    fn scalar_context<'a>(
        &'a self,
        selected: &ScalarSelection<'a, Ctx>,
        offset: u32,
        size: u8,
        origin: Option<&MmioOrigin<Ctx>>,
    ) -> ResolvedAccess<'a, Ctx> {
        let entry = &self.lookup.entries[selected.entry_id];
        let (canonical, route, source_instance, policy, alias_name) = match selected.alias {
            Some(alias) => (
                alias.canonical_word_offset + (offset & 3),
                alias.route,
                alias.source_instance.or(entry.source_instance),
                alias.access_policy,
                Some(alias.name.as_ref()),
            ),
            None => (
                offset, AccessRoute::DIRECT, entry.source_instance, AliasAccessPolicy::READ_WRITE, None,
            ),
        };
        let mut resolved = ResolvedAccess {
            node: &entry.node,
            linear_index: entry.linear_index,
            element_index: entry.element_index,
            internal_byte_offset: selected.access.lane,
            access_size: size,
            bus_offset: offset,
            bus_address: u64::from(offset),
            alias_resolved_offset: canonical,
            canonical_offset: canonical,
            route,
            source_instance,
            identity: None,
            alias_access_policy: policy,
            is_alias: alias_name.is_some(),
            alias_name,
            full_name: &entry.full_name,
        };
        if let Some(origin) = origin {
            resolved.apply_origin(origin);
        }
        resolved
    }

    #[inline]
    fn try_identity_scalar(
        &self,
        ctx: &mut Ctx,
        offset: u32,
        size: u8,
    ) -> Option<Result<IdentityScalarSelection<'_, Ctx>, RegisterMapError>> {
        if !self.finalized || size != 4 || offset & 3 != 0
            || self.pre_access.is_some() || !self.alias_windows.is_empty()
            || u64::from(offset) + 4 > self.map_size_bytes as u64
        {
            return None;
        }
        let [window] = self.identity_windows.as_slice() else { return None };
        let hint = self.lookup.get((offset >> LOOKUP_WORD_SHIFT) as usize)
            .and_then(|entry| entry.source_instance);
        let (request_id, inner) = window.match_access_with_hint(offset, size, hint)?;
        let plan = (|| {
            let resolved_id = self.invoke_window_resolver(ctx, window, IdentityResolveRequest {
                domain: window.domain,
                request_id,
                bus_offset: offset,
                canonical_offset: offset,
                offset_in_instance: inner,
                access_size: size,
                route: AccessRoute::DIRECT,
                source: IdentityAddressSource::Bus,
            })?;
            let redirect = window.mode == IdentityRemapMode::RedirectBank;
            let canonical = if redirect { window.instance_address(resolved_id, inner)? } else { offset };
            let entry_id = self.lookup.entry_id((canonical >> LOOKUP_WORD_SHIFT) as usize)
                .ok_or(RegisterMapError::UnmappedAddress { offset: canonical })?;
            let slot = &self.scalar_slots[entry_id];
            Ok(IdentityScalarSelection {
                target: ScalarSelection {
                    access: ScalarAccess {
                        node: &self.nodes[slot.node_index as usize],
                        index: slot.linear_index as usize,
                        lane: slot.lane,
                    },
                    entry_id,
                    node_index: slot.node_index as usize,
                    alias: None,
                },
                canonical,
                source_instance: if redirect { hint.or(Some(request_id)) } else { hint },
                identity: AccessIdentity {
                    domain: window.domain,
                    request_id,
                    resolved_id,
                    mode: window.mode,
                    source: IdentityAddressSource::Bus,
                    trace_labels: window.trace_labels,
                },
            })
        })();
        Some(plan)
    }

    fn identity_scalar_context<'a>(
        &'a self,
        plan: IdentityScalarSelection<'a, Ctx>,
        offset: u32,
    ) -> ResolvedAccess<'a, Ctx> {
        let mut resolved = self.scalar_context(&plan.target, plan.canonical, 4, None);
        resolved.bus_offset = offset;
        resolved.bus_address = u64::from(offset);
        resolved.alias_resolved_offset = offset;
        resolved.identity = Some(plan.identity);
        resolved.source_instance = plan.source_instance.or(resolved.source_instance);
        resolved
    }

    fn notify_read_complete(
        &self,
        ctx: &mut Ctx,
        resolved: &ResolvedAccess<'_, Ctx>,
        callback: Option<WriteCallback<Ctx>>,
        value: RegData,
        info: &RegAccessInfo,
    ) {
        if let Some(callback) = callback {
            if let Err(error) = callback(ctx, value, info) {
                self.log_callback_error("on_read_complete", resolved, &error);
            }
        }
    }

    fn run_pre_access_hooks(
        &self,
        ctx: &mut Ctx,
        info: &RegAccessInfo,
        origin: Option<&MmioOrigin<Ctx>>,
    ) -> RegCallbackResult<()> {
        if let Some(hook) = &self.pre_access {
            hook(ctx, info)?;
        }
        if let Some(hook) = origin.and_then(|source| source.pre_access.as_ref()) {
            hook(ctx, info)?;
        }
        Ok(())
    }

    fn read_resolved_scalar(
        &self,
        ctx: &mut Ctx,
        resolved: &ResolvedAccess<'_, Ctx>,
    ) -> Option<RegMmioReadResult> {
        let mut node = resolved.node.inner.try_borrow_mut().ok()?;
        let (value_mask, bus_mask, shift) =
            ScalarAccess::masks(&node, resolved.internal_byte_offset, resolved.access_size, &self.logger)?;
        if !Arc::ptr_eq(&node.read_behavior, behaviors::plain_read()) {
            return None;
        }
        let callback = node.read_callback.clone();
        let completion = node.read_complete_callback.clone();
        let stored = node.data.get_mut(resolved.linear_index as usize)?;
        let before = *stored;
        let after = before & value_mask;
        *stored = after;
        let value = after & bus_mask;
        drop(node);
        if callback.is_none() && completion.is_none() {
            return Some(RegMmioReadResult::ok(value >> shift));
        }

        let info = Self::make_access_info(resolved, RegTransactionKind::Read, 0, 0, bus_mask, before, after);
        let value = match callback {
            Some(callback) => match callback(ctx, value, &info) {
                Ok(value) => value & value_mask,
                Err(error) => {
                    self.log_callback_error("on_read", resolved, &error);
                    return Some(RegMmioReadResult::ok((REG_READ_CALLBACK_ERROR_MAGIC & bus_mask) >> shift));
                }
            },
            None => value,
        };
        self.notify_read_complete(ctx, resolved, completion, value, &info);
        Some(RegMmioReadResult::ok((value & bus_mask) >> shift))
    }

    #[inline(never)]
    fn read_frozen_scalar(
        &self,
        ctx: &mut Ctx,
        target: &ScalarSelection<'_, Ctx>,
        offset: u32,
        size: u8,
        origin: Option<&MmioOrigin<Ctx>>,
    ) -> Option<RegMmioReadResult> {
        let frozen = self.frozen_reads.get(target.node_index)?;
        let mut node = target.access.node.inner.try_borrow_mut().ok()?;
        let (value_mask, bus_mask, shift) = ScalarAccess::masks(
            &node, target.access.lane, size, &self.logger,
        )?;
        if !Arc::ptr_eq(&node.read_behavior, behaviors::plain_read()) {
            return None;
        }
        let current = node.read_callback.as_ref();
        let prepared = frozen.read.as_ref();
        let same_read = match (current, prepared) {
            (None, None) => true,
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        };
        if !same_read {
            return None;
        }
        let stored = node.data.get_mut(target.access.index)?;
        let before = *stored;
        let after = before & value_mask;
        *stored = after;
        let value = after & bus_mask;
        drop(node);

        if frozen.complete.is_none() {
            if let Some(callback) = &frozen.shortcut {
                let returned = match callback {
                    ReadShortcut::Value(call) => call(ctx, value),
                    ReadShortcut::Scalar(call) => {
                        let canonical = target.alias.map_or(offset, |alias|
                            alias.canonical_word_offset + (offset & 3));
                        call(ctx, value, ScalarReadContext {
                            address: origin.map_or(u64::from(offset), |origin| origin.address),
                            resolved_address: u64::from(canonical),
                            linear_index: target.access.index as u32,
                            stored_before: before,
                        })
                    }
                };
                let result = match returned {
                    Ok(value) => value,
                    Err(error) => {
                        let resolved = self.scalar_context(target, offset, size, origin);
                        self.log_callback_error("on_read", &resolved, &error);
                        REG_READ_CALLBACK_ERROR_MAGIC
                    }
                };
                return Some(RegMmioReadResult::ok((result & bus_mask) >> shift));
            }
            if frozen.read.is_none() {
                return Some(RegMmioReadResult::ok(value >> shift));
            }
        }

        let resolved = self.scalar_context(target, offset, size, origin);
        let info = Self::make_access_info(&resolved, RegTransactionKind::Read, 0, 0, bus_mask, before, after);
        let value = match &frozen.read {
            Some(callback) => match callback(ctx, value, &info) {
                Ok(value) => value & value_mask,
                Err(error) => {
                    self.log_callback_error("on_read", &resolved, &error);
                    return Some(RegMmioReadResult::ok((REG_READ_CALLBACK_ERROR_MAGIC & bus_mask) >> shift));
                }
            },
            None => value,
        };
        if let Some(completion) = &frozen.complete {
            if let Err(error) = completion(ctx, value, &info) {
                self.log_callback_error("on_read_complete", &resolved, &error);
            }
        }
        Some(RegMmioReadResult::ok((value & bus_mask) >> shift))
    }

    fn write_resolved_scalar(
        &self,
        ctx: &mut Ctx,
        resolved: &ResolvedAccess<'_, Ctx>,
        value: RegData,
    ) -> Option<RegMmioWriteResult> {
        let mut node = resolved.node.inner.try_borrow_mut().ok()?;
        let (value_mask, bus_mask, shift) =
            ScalarAccess::masks(&node, resolved.internal_byte_offset, resolved.access_size, &self.logger)?;
        if !Arc::ptr_eq(&node.write_behavior, behaviors::plain_write()) {
            return None;
        }
        let write_mask = node.writable_mask & bus_mask;
        let callback = node.write_callback.clone();
        let stored = node.data.get_mut(resolved.linear_index as usize)?;
        let before = *stored;
        let raw_value = value & (bus_mask >> shift);
        let bus_value = raw_value << shift;
        let after = ((before & !write_mask) | (bus_value & write_mask)) & value_mask;
        *stored = after;
        drop(node);
        if let Some(callback) = callback {
            let info = Self::make_access_info(
                resolved, RegTransactionKind::Write, raw_value, bus_value, bus_mask, before, after,
            );
            if let Err(error) = callback(ctx, before, &info) {
                self.log_callback_error("on_write", resolved, &error);
            }
        }
        Some(RegMmioWriteResult::ok())
    }

    /// 结构化 MMIO 写入口。设备的 QEMU `MemoryRegionOps` 应优先调用本接口。
    #[inline]
    pub fn try_mmio_write_sized(
        &mut self,
        ctx: &mut Ctx,
        offset: u32,
        val: RegData,
        access_size: u8,
    ) -> RegMmioWriteResult {
        self.write_with_origin(ctx, offset, val, access_size, None)
    }

    #[inline]
    fn write_with_origin(
        &mut self,
        ctx: &mut Ctx,
        offset: u32,
        val: RegData,
        access_size: u8,
        origin: Option<MmioOrigin<Ctx>>,
    ) -> RegMmioWriteResult {
        if origin.as_ref().map_or(true, |source| source.policy.allows_write() && source.pre_access.is_none()) {
            if let Some(target) = self.try_scalar_access(offset, access_size, RegTransactionKind::Write) {
                match target.access.write(val, access_size, &self.logger) {
                    Some(ScalarOutcome::Done(result)) => return result,
                    Some(ScalarOutcome::NeedsContext) => {
                        let resolved = self.scalar_context(&target, offset, access_size, origin.as_ref());
                        if let Some(result) = self.write_resolved_scalar(ctx, &resolved, val) {
                            return result;
                        }
                    }
                    None => {}
                }
            }
            if !self.identity_windows.is_empty() {
                return self.write_identity_mmio(ctx, offset, val, access_size, origin);
            }
        }
        self.mmio_write_generic(ctx, offset, val, access_size, origin)
    }

    #[inline(never)]
    fn mmio_write_generic(
        &self,
        ctx: &mut Ctx,
        offset: u32,
        val: RegData,
        access_size: u8,
        origin: Option<MmioOrigin<Ctx>>,
    ) -> RegMmioWriteResult {
        let resolved = self.resolve_access(ctx, offset, access_size);
        self.write_after_resolution(ctx, offset, val, access_size, origin, resolved)
    }

    #[inline(never)]
    fn write_identity_mmio(
        &self,
        ctx: &mut Ctx,
        offset: u32,
        val: RegData,
        access_size: u8,
        origin: Option<MmioOrigin<Ctx>>,
    ) -> RegMmioWriteResult {
        let Some(plan) = self.try_identity_scalar(ctx, offset, access_size) else {
            return self.mmio_write_generic(ctx, offset, val, access_size, origin);
        };
        let resolved = match plan {
            Ok(plan) => {
                if let Some(ScalarOutcome::Done(result)) = plan.target.access.write(val, access_size, &self.logger) {
                    return result;
                }
                Ok(self.identity_scalar_context(plan, offset))
            }
            Err(error) => Err(error),
        };
        self.write_after_resolution(ctx, offset, val, access_size, origin, resolved)
    }

    #[inline(never)]
    fn write_after_resolution(
        &self,
        ctx: &mut Ctx,
        offset: u32,
        val: RegData,
        access_size: u8,
        origin: Option<MmioOrigin<Ctx>>,
        resolution: Result<ResolvedAccess<'_, Ctx>, RegisterMapError>,
    ) -> RegMmioWriteResult {
        macro_rules! function_name {
            () => { "try_mmio_write_sized" };
        }
        let mut resolved = match resolution {
            Ok(resolved) => resolved,
            Err(error) if Self::is_soft_identity_rejection(&error) => {
                lerror!(
                    self.logger,
                    "{} Write identity rejected: offset={:#x}, size={}, error={}",
                    self.name_prefix,
                    offset,
                    access_size,
                    error,
                );
                return match self.identity_rejection_policy {
                    IdentityRejectionPolicy::Ignore => RegMmioWriteResult::ignored(),
                    IdentityRejectionPolicy::AccessError => RegMmioWriteResult::failed(RegMemTxResult::AccessError),
                };
            }
            Err(error) => {
                let result = Self::classify_map_error(&error);
                lerror!(
                    self.logger,
                    "{} Write Invalid/Unmapped: offset={:#x}, size={}, result={:?}, error={}",
                    self.name_prefix,
                    offset,
                    access_size,
                    result,
                    error
                );
                return RegMmioWriteResult::failed(result);
            }
        };
        if let Some(origin) = &origin {
            resolved.apply_origin(origin);
        }

        if !resolved.alias_access_policy.allows_write() {
            let action = resolved.alias_access_policy.denied_write_action();
            self.warn_alias_access_denied("write", &resolved, action, Some(val));
            return if matches!(action, DeniedAccessAction::Ignore) {
                RegMmioWriteResult::ignored()
            } else {
                RegMmioWriteResult::failed(RegMemTxResult::AccessError)
            };
        }

        if self.pre_access.is_none() && origin.as_ref().and_then(|source| source.pre_access.as_ref()).is_none() {
            if let Some(result) = self.write_resolved_scalar(ctx, &resolved, val) {
                return result;
            }
        }
        if let Err(error) = self.validate_resolved_access(&resolved, RegTransactionKind::Write) {
            let result = Self::classify_map_error(&error);
            lwarn!(
                self.logger,
                "{} Write width/split policy denied: bus={:#x}, target={}, result={:?}, error={}",
                self.name_prefix,
                offset,
                resolved.full_name,
                result,
                error,
            );
            return RegMmioWriteResult::failed(result);
        }

        let bit_shift = u32::from(resolved.internal_byte_offset % 8) * 8;
        let lane_mask = mask_for_bytes(access_size as usize);
        let raw_value = val & lane_mask;
        let original_bus_mask = lane_mask << bit_shift;
        let original_bus_value = raw_value << bit_shift;

        // 资源映射必须在任何 backing-store 或 split64 latch 修改前完成。
        let stored_before_derivation = {
            let node = borrow_node(resolved.node);
            let Some(&stored) = node.data.get(resolved.linear_index as usize) else {
                return RegMmioWriteResult::failed(RegMemTxResult::DeviceError);
            };
            stored
        };
        let mut info = Self::make_access_info(
            &resolved,
            RegTransactionKind::Write,
            val,
            original_bus_value,
            original_bus_mask,
            stored_before_derivation,
            stored_before_derivation,
        );
        if let Err(error) = self.run_access_derivations(ctx, &resolved, &mut info) {
            return RegMmioWriteResult::failed(error.result);
        }
        let derivation_linear_index = resolved.linear_index;
        if let Err(error) = self.apply_access_mapping(&mut resolved, &mut info) {
            lerror!(
                self.logger,
                "{} Access mapping failed: target={}, bus={:#x}, result={:?}, error={}",
                self.name_prefix,
                resolved.full_name,
                resolved.bus_offset,
                error.result,
                error,
            );
            return RegMmioWriteResult::failed(error.result);
        }
        if resolved.linear_index != derivation_linear_index {
            let node = borrow_node(resolved.node);
            let Some(&stored) = node.data.get(resolved.linear_index as usize) else {
                return RegMmioWriteResult::failed(RegMemTxResult::DeviceError);
            };
            info.stored_before = stored;
            info.stored_after = stored;
        }

        // 全局设备语义检查：route / identity / access-group mapping 已经完成，
        // 但此时尚未修改 split64 latch、执行 write behavior 或写 backing store。
        if let Err(error) = self.run_pre_access_hooks(ctx, &info, origin.as_ref()) {
            self.log_callback_error("pre_access(write)", &resolved, &error);
            return RegMmioWriteResult::ignored();
        }
        if borrow_node(resolved.node).wide.is_some() {
            return self.wide_write(ctx, &resolved, &mut info, raw_value);
        }

        // split64 的 staging beat 不提交 backing，也不触发 on_write；但 Trace 必须明确
        // 告诉用户本拍只是 stage-low / stage-high。旧实现这里直接 return，完全没有日志。
        let staged_write = {
            let mut node = borrow_node_mut(resolved.node);
            let index = resolved.linear_index as usize;
            if node.is_64bit && resolved.access_size == 4 {
                match node.split64_policy.write {
                    Split64WritePolicy::CommitOnHighWrite
                        if resolved.internal_byte_offset == 0 =>
                    {
                        node.split64_state[index].write_latch = Some(raw_value as u32);
                        Some((node.log_policy, Split64TraceAction::StageLow))
                    }
                    Split64WritePolicy::CommitOnLowWrite
                        if resolved.internal_byte_offset == 4 =>
                    {
                        node.split64_state[index].write_latch = Some(raw_value as u32);
                        Some((node.log_policy, Split64TraceAction::StageHigh))
                    }
                    _ => None,
                }
            } else {
                None
            }
        };

if let Some((log_policy, split_action)) = staged_write {
            let reg_name = RegTraceName { resolved: &resolved };
            let trace = RegAccessTrace {
                resolved: &resolved,
                info: &info,
                split: Some(split_action),
            };
            match log_policy {
                LogPolicy::Normal => {
                    if self.semantic_trace_selected() {
                        ltrace!(
                            self.logger,
                            "{} Write {} = {:#x} | {}",
                            self.name_prefix,
                            reg_name,
                            raw_value,
                            trace,
                        );
                    } else {
                        ldebug!(
                            self.logger,
                            "{} Write {} = {:#x}",
                            self.name_prefix,
                            reg_name,
                            raw_value,
                        );
                    }
                }
                LogPolicy::Trace => ltrace!(
                    self.logger,
                    "{} Write {} = {:#x} | {}",
                    self.name_prefix,
                    reg_name,
                    raw_value,
                    trace,
                ),
                LogPolicy::Hidden => {}
            }
            return RegMmioWriteResult::ok();
        }

        let (old_value, new_value, callback, log_policy, bus_mask, bus_value, split_action) = {
            let mut node = borrow_node_mut(resolved.node);
            let index = resolved.linear_index as usize;
            let Some(&stored) = node.data.get(index) else {
                return RegMmioWriteResult::failed(RegMemTxResult::DeviceError);
            };

            let mut bus_mask = original_bus_mask;
            let mut bus_value = original_bus_value;
            let mut split_action = None;

            if node.is_64bit && resolved.access_size == 4 {
                match node.split64_policy.write {
                    Split64WritePolicy::Independent => {}
                    Split64WritePolicy::Native64Only => unreachable!(
                        "Native64Only must be rejected by validate_resolved_access"
                    ),
                    Split64WritePolicy::CommitOnHighWrite => {
                        if resolved.internal_byte_offset != 4 {
                            return RegMmioWriteResult::failed(RegMemTxResult::Unsupported);
                        }
                        if let Some(low) = node.split64_state[index].write_latch.take() {
                            bus_mask |= 0x0000_0000_ffff_ffff;
                            bus_value =
                                (bus_value & 0xffff_ffff_0000_0000) | low as u64;
                            split_action = Some(Split64TraceAction::CommitHigh);
                        } else {
                            split_action = Some(Split64TraceAction::CommitHighWithoutLow);
                        }
                    }
                    Split64WritePolicy::CommitOnLowWrite => {
                        if resolved.internal_byte_offset != 0 {
                            return RegMmioWriteResult::failed(RegMemTxResult::Unsupported);
                        }
                        if let Some(high) = node.split64_state[index].write_latch.take() {
                            bus_mask |= 0xffff_ffff_0000_0000;
                            bus_value =
                                (bus_value & 0x0000_0000_ffff_ffff) | ((high as u64) << 32);
                            split_action = Some(Split64TraceAction::CommitLow);
                        } else {
                            split_action = Some(Split64TraceAction::CommitLowWithoutHigh);
                        }
                    }
                }
            }

            let effective_mask = node.writable_mask & bus_mask;
            let behavior_input = (stored & !bus_mask) | bus_value;
            let behavior_result =
                (node.write_behavior)(stored, behavior_input, effective_mask);
            let value_mask = mask_for_bytes(node.value_size as usize);
            let new_value = ((stored & !effective_mask)
                | (behavior_result & effective_mask))
                & value_mask;

            node.data[index] = new_value;
            if resolved.access_size == 8 {
                node.split64_state[index].write_latch = None;
            }

            (
                stored,
                new_value,
                node.write_callback.clone(),
                node.log_policy,
                bus_mask,
                bus_value,
                split_action,
            )
        };

        let reg_name = RegTraceName { resolved: &resolved };
        let trace = RegAccessTrace {
            resolved: &resolved,
            info: &info,
            split: split_action,
        };
        match log_policy {
            LogPolicy::Normal => {
                // Exactly one record per MMIO access: compact at DEBUG, semantic at TRACE.
                if self.semantic_trace_selected() {
                    ltrace!(
                        self.logger,
                        "{} Write {} = {:#x} | {}",
                        self.name_prefix,
                        reg_name,
                        new_value,
                        trace,
                    );
                } else {
                    ldebug!(
                        self.logger,
                        "{} Write {} = {:#x}",
                        self.name_prefix,
                        reg_name,
                        new_value,
                    );
                }
            }
            LogPolicy::Trace => ltrace!(
                self.logger,
                "{} Write {} = {:#x} | {}",
                self.name_prefix,
                reg_name,
                new_value,
                trace,
            ),
            LogPolicy::Hidden => {}
        }

        info.bus_data = bus_value;
        info.bus_mask = bus_mask;
        info.stored_before = old_value;
        info.stored_after = new_value;

        if let Some(callback) = callback {
            if let Err(error) = callback(ctx, old_value, &info) {
                self.log_callback_error("on_write", &resolved, &error);
            }
        }

        RegMmioWriteResult::ok()
    }

    /// 结构化 MMIO 读入口。设备的 QEMU `MemoryRegionOps` 应优先调用本接口。
    #[inline]
    pub fn try_mmio_read_sized(
        &mut self,
        ctx: &mut Ctx,
        offset: u32,
        access_size: u8,
    ) -> RegMmioReadResult {
        self.read_with_origin(ctx, offset, access_size, None)
    }

    #[inline]
    fn read_with_origin(
        &mut self,
        ctx: &mut Ctx,
        offset: u32,
        access_size: u8,
        origin: Option<MmioOrigin<Ctx>>,
    ) -> RegMmioReadResult {
        if origin.as_ref().map_or(true, |source| source.policy.allows_read() && source.pre_access.is_none()) {
            if let Some(target) = self.try_scalar_access(offset, access_size, RegTransactionKind::Read) {
                if !self.frozen_reads.is_empty() {
                    if let Some(result) = self.read_frozen_scalar(ctx, &target, offset, access_size, origin.as_ref()) {
                        return result;
                    }
                }
                match target.access.read(access_size, &self.logger) {
                    Some(ScalarOutcome::Done(result)) => return result,
                    Some(ScalarOutcome::NeedsContext) => {
                        let resolved = self.scalar_context(&target, offset, access_size, origin.as_ref());
                        if let Some(result) = self.read_resolved_scalar(ctx, &resolved) {
                            return result;
                        }
                    }
                    None => {}
                }
            }
            if !self.identity_windows.is_empty() {
                return self.read_identity_mmio(ctx, offset, access_size, origin);
            }
        }
        self.mmio_read_generic(ctx, offset, access_size, origin)
    }

    #[inline(never)]
    fn mmio_read_generic(
        &self,
        ctx: &mut Ctx,
        offset: u32,
        access_size: u8,
        origin: Option<MmioOrigin<Ctx>>,
    ) -> RegMmioReadResult {
        let resolved = self.resolve_access(ctx, offset, access_size);
        self.read_after_resolution(ctx, offset, access_size, origin, resolved)
    }

    #[inline(never)]
    fn read_identity_mmio(
        &self,
        ctx: &mut Ctx,
        offset: u32,
        access_size: u8,
        origin: Option<MmioOrigin<Ctx>>,
    ) -> RegMmioReadResult {
        let Some(plan) = self.try_identity_scalar(ctx, offset, access_size) else {
            return self.mmio_read_generic(ctx, offset, access_size, origin);
        };
        let resolved = match plan {
            Ok(plan) => {
                if let Some(ScalarOutcome::Done(result)) = plan.target.access.read(access_size, &self.logger) {
                    return result;
                }
                Ok(self.identity_scalar_context(plan, offset))
            }
            Err(error) => Err(error),
        };
        self.read_after_resolution(ctx, offset, access_size, origin, resolved)
    }

    #[inline(never)]
    fn read_after_resolution(
        &self,
        ctx: &mut Ctx,
        offset: u32,
        access_size: u8,
        origin: Option<MmioOrigin<Ctx>>,
        resolution: Result<ResolvedAccess<'_, Ctx>, RegisterMapError>,
    ) -> RegMmioReadResult {
        macro_rules! function_name {
            () => { "try_mmio_read_sized" };
        }
        let mut resolved = match resolution {
            Ok(resolved) => resolved,
            Err(error) if Self::is_soft_identity_rejection(&error) => {
                lerror!(
                    self.logger,
                    "{} Read identity rejected: offset={:#x}, size={}, error={}",
                    self.name_prefix,
                    offset,
                    access_size,
                    error,
                );
                let value = Self::invalid_read_value(access_size);
                return match self.identity_rejection_policy {
                    IdentityRejectionPolicy::Ignore => RegMmioReadResult::ok(value),
                    IdentityRejectionPolicy::AccessError => RegMmioReadResult::failed(value, RegMemTxResult::AccessError),
                };
            }
            Err(error) => {
                let result = Self::classify_map_error(&error);
                lerror!(
                    self.logger,
                    "{} Read Invalid/Unmapped: offset={:#x}, size={}, result={:?}, error={}",
                    self.name_prefix,
                    offset,
                    access_size,
                    result,
                    error
                );
                return RegMmioReadResult::failed(
                    Self::invalid_read_value(access_size),
                    result,
                );
            }
        };
        if let Some(origin) = &origin {
            resolved.apply_origin(origin);
        }

        if !resolved.alias_access_policy.allows_read() {
            let action = resolved.alias_access_policy.denied_read_action();
            self.warn_alias_access_denied("read", &resolved, action, None);
            return RegMmioReadResult::failed(
                Self::invalid_read_value(access_size),
                if matches!(action, DeniedAccessAction::Ignore) {
                    RegMemTxResult::Ignored
                } else {
                    RegMemTxResult::AccessError
                },
            );
        }

        if self.pre_access.is_none() && origin.as_ref().and_then(|source| source.pre_access.as_ref()).is_none() {
            if let Some(result) = self.read_resolved_scalar(ctx, &resolved) {
                return result;
            }
        }
        if let Err(error) = self.validate_resolved_access(&resolved, RegTransactionKind::Read) {
            let result = Self::classify_map_error(&error);
            lwarn!(
                self.logger,
                "{} Read width/split policy denied: bus={:#x}, target={}, result={:?}, error={}",
                self.name_prefix,
                offset,
                resolved.full_name,
                result,
                error,
            );
            return RegMmioReadResult::failed(Self::invalid_read_value(access_size), result);
        }

        let bit_shift = u32::from(resolved.internal_byte_offset % 8) * 8;
        let lane_mask = mask_for_bytes(access_size as usize);
        let bus_mask = lane_mask << bit_shift;

        // 即使是 split64 completion 第二拍，也先验证本次访问的资源映射。
        let stored_before_derivation = {
            let node = borrow_node(resolved.node);
            let Some(&stored) = node.data.get(resolved.linear_index as usize) else {
                return RegMmioReadResult::failed(
                    Self::invalid_read_value(access_size),
                    RegMemTxResult::DeviceError,
                );
            };
            stored
        };
        let mut info = Self::make_access_info(
            &resolved,
            RegTransactionKind::Read,
            0,
            0,
            bus_mask,
            stored_before_derivation,
            stored_before_derivation,
        );
        if let Err(error) = self.run_access_derivations(ctx, &resolved, &mut info) {
            return RegMmioReadResult::failed(
                Self::invalid_read_value(access_size),
                error.result,
            );
        }
        let derivation_linear_index = resolved.linear_index;
        if let Err(error) = self.apply_access_mapping(&mut resolved, &mut info) {
            lerror!(
                self.logger,
                "{} Access mapping failed: target={}, bus={:#x}, result={:?}, error={}",
                self.name_prefix,
                resolved.full_name,
                resolved.bus_offset,
                error.result,
                error,
            );
            return RegMmioReadResult::failed(
                Self::invalid_read_value(access_size),
                error.result,
            );
        }
        if resolved.linear_index != derivation_linear_index {
            let node = borrow_node(resolved.node);
            let Some(&stored) = node.data.get(resolved.linear_index as usize) else {
                return RegMmioReadResult::failed(
                    Self::invalid_read_value(access_size),
                    RegMemTxResult::DeviceError,
                );
            };
            info.stored_before = stored;
            info.stored_after = stored;
        }

        // 全局设备语义检查：route / identity / access-group mapping 已经完成，
        // 但此时尚未执行 read behavior、消费 split64 snapshot 或调用 on_read。
        if let Err(error) = self.run_pre_access_hooks(ctx, &info, origin.as_ref()) {
            self.log_callback_error("pre_access(read)", &resolved, &error);
            return RegMmioReadResult::ok(REG_READ_CALLBACK_ERROR_MAGIC & lane_mask);
        }
        if borrow_node(resolved.node).wide.is_some() {
            return self.wide_read(ctx, &resolved, &mut info);
        }

        // CompleteOn*Read 的 completion beat 只消费第一拍 lazy on_read 建立的完整 snapshot。
        // 注意：completion beat 不再次执行 read behavior / on_read。
        let staged_completion = {
            let mut node = borrow_node_mut(resolved.node);
            let index = resolved.linear_index as usize;
            let split_policy = node.split64_policy.read;
            if node.is_64bit
                && resolved.access_size == 4
                && split_policy.completion_offset() == Some(resolved.internal_byte_offset)
            {
                let action = match split_policy {
                    Split64ReadPolicy::CompleteOnHighRead =>
                        Split64TraceAction::CompleteReadHigh,
                    Split64ReadPolicy::CompleteOnLowRead =>
                        Split64TraceAction::CompleteReadLow,
                    _ => unreachable!("completion_offset only exists for CompleteOn*Read"),
                };
                node.split64_state[index]
                    .read_stage
                    .take()
                    .map(|stage| (stage, node.log_policy, action, node.read_complete_callback.clone()))
            } else {
                None
            }
        };

        if let Some((stage, log_policy, split_action, completion)) = staged_completion {
            let returned_lane = (stage.returned_value >> bit_shift) & lane_mask;
            let reg_name = RegTraceName { resolved: &resolved };
            let trace = RegAccessTrace {
                resolved: &resolved,
                info: &info,
                split: Some(split_action),
            };
            match log_policy {
                LogPolicy::Normal => {
                    if self.semantic_trace_selected() {
                        ltrace!(
                            self.logger,
                            "{} Read {} = {:#x} | {}",
                            self.name_prefix,
                            reg_name,
                            returned_lane,
                            trace,
                        );
                    } else {
                        ldebug!(
                            self.logger,
                            "{} Read {} = {:#x}",
                            self.name_prefix,
                            reg_name,
                            returned_lane,
                        );
                    }
                }
                LogPolicy::Trace => ltrace!(
                    self.logger,
                    "{} Read {} = {:#x} | {}",
                    self.name_prefix,
                    reg_name,
                    returned_lane,
                    trace,
                ),
                LogPolicy::Hidden => {}
            }
            if stage.source_ok {
                self.notify_read_complete(ctx, &resolved, completion, stage.returned_value, &info);
            }
            return RegMmioReadResult::ok(returned_lane);
        }

        let (
            default_value,
            callback,
            completion,
            log_policy,
            split_policy,
            value_mask,
            stored_before,
            stored_after,
        ) = {
            let mut node = borrow_node_mut(resolved.node);
            let index = resolved.linear_index as usize;
            let Some(&stored_before) = node.data.get(index) else {
                return RegMmioReadResult::failed(
                    Self::invalid_read_value(access_size),
                    RegMemTxResult::DeviceError,
                );
            };

            let mut stored_after = stored_before;
            let split_policy = node.split64_policy.read;
            let behavior_bus_mask = if node.is_64bit
                && resolved.access_size == 4
                && (split_policy.staging_offset().is_some()
                    || split_policy.completion_offset().is_some())
            {
                u64::MAX
            } else {
                bus_mask
            };
            let value_mask = mask_for_bytes(node.value_size as usize);
            let default_value =
                (node.read_behavior)(&mut stored_after, behavior_bus_mask) & value_mask;

            // behavior 的 backing-store 副作用在用户回调前提交。用户回调随后可用
            // backdoor 再次修改当前寄存器或任意其他寄存器。
            node.data[index] = stored_after & value_mask;
            if resolved.access_size == 8 {
                node.split64_state[index].read_stage = None;
                node.split64_state[index].read_latch = None;
            }

            (
                default_value,
                node.read_callback.clone(),
                node.read_complete_callback.clone(),
                node.log_policy,
                split_policy,
                value_mask,
                stored_before,
                stored_after & value_mask,
            )
        };

info.stored_before = stored_before;
        info.stored_after = stored_after;

        let mut source_ok = true;
        let mut returned_value = match callback {
            Some(callback) => match callback(ctx, default_value, &info) {
                Ok(value) => value & value_mask,
                Err(error) => {
                    source_ok = false;
                    self.log_callback_error("on_read", &resolved, &error);
                    REG_READ_CALLBACK_ERROR_MAGIC & value_mask
                }
            },
            None => default_value,
        };

        let staging_split_read = resolved.access_size == 4
            && split_policy.staging_offset() == Some(resolved.internal_byte_offset);
        let mut split_action = if staging_split_read {
            match split_policy {
                Split64ReadPolicy::CompleteOnHighRead =>
                    Some(Split64TraceAction::StageReadLow),
                Split64ReadPolicy::CompleteOnLowRead =>
                    Some(Split64TraceAction::StageReadHigh),
                _ => None,
            }
        } else {
            None
        };

        {
            let mut node = borrow_node_mut(resolved.node);
            let index = resolved.linear_index as usize;

            match split_policy {
                Split64ReadPolicy::Independent
                | Split64ReadPolicy::CompleteOnHighRead
                | Split64ReadPolicy::CompleteOnLowRead => {}
                Split64ReadPolicy::Native64Only => unreachable!(
                    "Native64Only must be rejected by validate_resolved_access"
                ),
                Split64ReadPolicy::LatchHighOnLowRead => {
                    if resolved.access_size == 4 && resolved.internal_byte_offset == 0 {
                        node.split64_state[index].read_latch =
                            Some((returned_value >> 32) as u32);
                        split_action = Some(Split64TraceAction::LatchHigh);
                    } else if resolved.access_size == 4
                        && resolved.internal_byte_offset == 4
                    {
                        if let Some(high) = node.split64_state[index].read_latch.take() {
                            returned_value =
                                (returned_value & 0x0000_0000_ffff_ffff)
                                    | ((high as u64) << 32);
                            split_action = Some(Split64TraceAction::ReadLatchedHigh);
                        } else {
                            split_action = Some(Split64TraceAction::ReadHighWithoutLatch);
                        }
                    }
                }
                Split64ReadPolicy::LatchLowOnHighRead => {
                    if resolved.access_size == 4 && resolved.internal_byte_offset == 4 {
                        node.split64_state[index].read_latch = Some(returned_value as u32);
                        split_action = Some(Split64TraceAction::LatchLow);
                    } else if resolved.access_size == 4
                        && resolved.internal_byte_offset == 0
                    {
                        if let Some(low) = node.split64_state[index].read_latch.take() {
                            returned_value =
                                (returned_value & 0xffff_ffff_0000_0000) | low as u64;
                            split_action = Some(Split64TraceAction::ReadLatchedLow);
                        } else {
                            split_action = Some(Split64TraceAction::ReadLowWithoutLatch);
                        }
                    }
                }
            }

            if staging_split_read {
                node.split64_state[index].read_stage = Some(Split64ReadStage {
                    returned_value,
                    source_ok,
                });
            }
        }

        let returned_lane = (returned_value >> bit_shift) & lane_mask;
        let reg_name = RegTraceName { resolved: &resolved };
        let trace = RegAccessTrace {
            resolved: &resolved,
            info: &info,
            split: split_action,
        };
        match log_policy {
            LogPolicy::Normal => {
                if self.semantic_trace_selected() {
                    ltrace!(
                        self.logger,
                        "{} Read {} = {:#x} | {}",
                        self.name_prefix,
                        reg_name,
                        returned_lane,
                        trace,
                    );
                } else {
                    ldebug!(
                        self.logger,
                        "{} Read {} = {:#x}",
                        self.name_prefix,
                        reg_name,
                        returned_lane,
                    );
                }
            }
            LogPolicy::Trace => ltrace!(
                self.logger,
                "{} Read {} = {:#x} | {}",
                self.name_prefix,
                reg_name,
                returned_lane,
                trace,
            ),
            LogPolicy::Hidden => {}
        }

        if source_ok && !staging_split_read {
            self.notify_read_complete(ctx, &resolved, completion, returned_value, &info);
        }
        RegMmioReadResult::ok(returned_lane)
    }

    /// 直接返回 QEMU `MemTxResult` bit 值的写包装。
    pub fn qemu_mmio_write_sized(
        &mut self,
        ctx: &mut Ctx,
        offset: u32,
        val: RegData,
        access_size: u8,
    ) -> u32 {
        self.try_mmio_write_sized(ctx, offset, val, access_size)
            .result
            .qemu_memtx_result_bits()
    }

    /// 返回 `(value, QEMU MemTxResult bits)` 的读包装。
    pub fn qemu_mmio_read_sized(
        &mut self,
        ctx: &mut Ctx,
        offset: u32,
        access_size: u8,
    ) -> (RegData, u32) {
        let result = self.try_mmio_read_sized(ctx, offset, access_size);
        (result.value, result.result.qemu_memtx_result_bits())
    }

    /// 兼容旧 API：固定 32 位对齐 MMIO 写。
    pub fn mmio_write(&mut self, ctx: &mut Ctx, offset: u32, val: u32) {
        let _ = self.mmio_write_sized(ctx, offset, val as u64, 4);
    }

/// 兼容旧 API。`Ignored` 也返回 `true`，其余错误返回 `false`。
    pub fn mmio_write_sized(
        &mut self,
        ctx: &mut Ctx,
        offset: u32,
        val: RegData,
        access_size: u8,
    ) -> bool {
        self.try_mmio_write_sized(ctx, offset, val, access_size)
            .result
            .is_success()
    }

    /// 兼容旧 API：固定 32 位对齐 MMIO 读。
    pub fn mmio_read(&mut self, ctx: &mut Ctx, offset: u32) -> u32 {
        self.mmio_read_sized(ctx, offset, 4) as u32
    }

    /// 兼容旧 API。失败时返回对应宽度的调试值。
    pub fn mmio_read_sized(
        &mut self,
        ctx: &mut Ctx,
        offset: u32,
        access_size: u8,
    ) -> RegData {
        self.try_mmio_read_sized(ctx, offset, access_size).value
    }

    /// 无条件复位当前 `RegisterMap` 中的全部物理寄存器节点。
    ///
    /// 与 typed register / bundle / device-layout 上的 `reset()` 保持统一语义：
    /// 调用对象决定复位范围。返回实际复位的物理 `RegNode` 数量。
    ///
    /// 该操作只恢复 backing storage 并清空 split64 latch/stage，不执行 MMIO
    /// behavior、`pre_access`、`on_read` 或 `on_write` callback。DMA、IRQ、timer
    /// 等设备状态仍由设备 core 自己复位。
    pub fn reset(&self) -> usize {
        for node in &self.nodes {
            borrow_node_mut(node).reset();
        }
        self.nodes.len()
    }

    /// 按 reset domain 和实例范围复位匹配的寄存器节点。
    ///
    /// 这是 domain/scope 驱动 reset 的兼容辅助入口；普通代码优先对目标对象直接
    /// 调用 `reset()`。
    pub fn reset_matching(&self, request: ResetRequest) -> usize {
        let mut reset_count = 0usize;
        for node in &self.nodes {
            if borrow_node_mut(node).reset_if_matches(request) {
                reset_count += 1;
            }
        }
        reset_count
    }

    /// 兼容旧的无条件全量 reset 名字。新代码直接使用 `reset()`。
    #[deprecated(note = "use RegisterMap::reset()")]
    pub fn reset_all(&self) {
        let _ = self.reset();
    }

    /// 导出期间必须由设备层保证 vCPU/worker 已经 quiesce。
    pub fn try_dump_state(&self, shadow_buffer: &mut [u64]) -> Result<usize, SnapshotError> {
        let layout = self.build_snapshot_layout()?;
        let expected_words = layout
            .last()
            .map(|slot| slot.start_word + slot.len_words)
            .unwrap_or(0);
        if shadow_buffer.len() < expected_words {
            return Err(SnapshotError::BufferTooSmall {
                expected: expected_words,
                actual: shadow_buffer.len(),
            });
        }
        for slot in layout {
            let node = borrow_node(&slot.node);
            shadow_buffer[slot.start_word..slot.start_word + slot.len_words]
                .copy_from_slice(node.snapshot_values());
        }
        Ok(expected_words)
    }

    pub fn dump_state(&self, shadow_buffer: &mut [u64]) -> usize {
        self.try_dump_state(shadow_buffer)
            .unwrap_or_else(|error| panic!("RegisterMap dump_state failed: {error}"))
    }

    pub fn try_restore_state(&mut self, shadow_buffer: &[u64]) -> Result<(), SnapshotError> {
        let layout = self.build_snapshot_layout()?;
        let expected_words = layout
            .last()
            .map(|slot| slot.start_word + slot.len_words)
            .unwrap_or(0);
        if shadow_buffer.len() != expected_words {
            return Err(SnapshotError::SizeMismatch {
                expected: expected_words,
                actual: shadow_buffer.len(),
            });
        }
        for slot in layout {
            let src = &shadow_buffer[slot.start_word..slot.start_word + slot.len_words];
            let mut node = borrow_node_mut(&slot.node);
            node.restore_snapshot_values(src);
        }
        Ok(())
    }

    pub fn restore_state(&mut self, shadow_buffer: &[u64]) {
        self.try_restore_state(shadow_buffer)
            .unwrap_or_else(|error| panic!("RegisterMap restore_state failed: {error}"));
    }

    pub fn dump_state_versioned(&self) -> Result<VersionedSnapshot, SnapshotError> {
        let schema = self.snapshot_schema()?;
        let mut data = vec![0u64; schema.total_words];
        self.try_dump_state(&mut data)?;
        Ok(VersionedSnapshot { schema, data })
    }

    pub fn restore_state_versioned(
        &mut self,
        snapshot: &VersionedSnapshot,
    ) -> Result<(), SnapshotError> {
        self.validate_value_snapshot(snapshot)?;
        self.try_restore_state(&snapshot.data)
    }

    fn validate_value_snapshot(&self, snapshot: &VersionedSnapshot) -> Result<(), SnapshotError> {
        let current = self.snapshot_schema()?;
        if snapshot.schema.format_version != SNAPSHOT_FORMAT_VERSION {
            return Err(SnapshotError::UnsupportedFormatVersion {
                expected: SNAPSHOT_FORMAT_VERSION,
                actual: snapshot.schema.format_version,
            });
        }
        if snapshot.schema.layout_hash != current.layout_hash {
            return Err(SnapshotError::SchemaHashMismatch {
                expected: current.layout_hash,
                actual: snapshot.schema.layout_hash,
            });
        }
        if snapshot.schema.slots != current.slots
            || snapshot.schema.total_words != current.total_words
        {
            return Err(SnapshotError::SchemaLayoutMismatch);
        }
        if snapshot.data.len() != current.total_words {
            return Err(SnapshotError::SizeMismatch {
                expected: current.total_words,
                actual: snapshot.data.len(),
            });
        }
        Ok(())
    }

    pub fn total_data_count(&self) -> usize {
        self.total_snapshot_data_count()
            .unwrap_or_else(|error| panic!("RegisterMap total_data_count failed: {error}"))
    }
}

// DSL 与大型导出宏单独存放，但仍通过 include! 在本模块内展开，公开 API 不变。
include!("dsl.rs");

#[path = "snapshot_complete.rs"]
mod snapshot_complete;
pub use snapshot_complete::*;
#[path = "snapshot_compact.rs"]
mod snapshot_compact;
pub use snapshot_compact::*;
#[path = "address_space.rs"]
mod address_space;
pub use address_space::*;
#[path = "wide.rs"]
mod wide;
pub use wide::{WideAccess, WideBeatOrder, WideReg, WideRegisterSpec, WideTransactionPolicy, WideValue};
use wide::WideNode;

#[cfg(test)]
mod callback_error_diagnostic_unit_tests {
    use super::*;
    use std::{error::Error, fmt};

    #[derive(Debug)]
    struct InnerError;

    impl fmt::Display for InnerError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("inner cause")
        }
    }

    impl Error for InnerError {}

    #[derive(Debug)]
    struct OuterError {
        source: InnerError,
    }

    impl fmt::Display for OuterError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("outer error")
        }
    }

    impl Error for OuterError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.source)
        }
    }

    #[test]
    fn callback_error_chain_and_indentation_are_stable() {
        let error = RegCallbackError::from_error(OuterError { source: InnerError });
        let chain = RegisterMap::<()>::format_callback_error_chain(&error);
        assert_eq!(chain, "outer error\n  caused by[1]:\n    inner cause");

        let block = RegisterMap::<()>::indent_multiline(&chain, "    ");
        assert_eq!(
            block,
            "    outer error\n      caused by[1]:\n        inner cause"
        );
    }

    #[test]
    fn multiline_outer_error_remains_inside_the_same_visual_block() {
        let error = RegCallbackError::new("outer line\nregister snapshot:\n  REG0 = 0x1");
        let chain = RegisterMap::<()>::format_callback_error_chain(&error);
        let block = RegisterMap::<()>::indent_multiline(&chain, "    ");
        assert_eq!(
            block,
            "    outer line\n    register snapshot:\n      REG0 = 0x1"
        );
    }

    struct TestVlPool;
    impl RegAccessField for TestVlPool {
        type Value = u32;
        const NAME: &'static str = "VlPool";
    }

    struct TestLPool;
    impl RegAccessField for TestLPool {
        type Value = u32;
        const NAME: &'static str = "LPool";
    }

    #[test]
    fn semantic_trace_uses_business_mapping_names_and_final_element() {
        let node = Arc::new(RegisterCell::new(RegNode::<()>::new(
            "BmuLayout.VF[2].POOL_QOS".to_string(),
            vec![8],
            u32::MAX as u64,
            0,
            false,
        )));
        let original_name: Arc<str> = Arc::from("BmuLayout.VF[1].POOL_QOS[3]");
        let resolved = ResolvedAccess {
            node: &node,
            linear_index: 7,
            element_index: RegElementIndex::from_dims(&[8], 7),
            internal_byte_offset: 0,
            access_size: 4,
            bus_offset: 0x0121_1200,
            bus_address: 0x0121_1200,
            alias_resolved_offset: 0x0121_1200,
            canonical_offset: 0x0141_1200,
            route: AccessRoute::DIRECT,
            source_instance: Some(1),
            identity: Some(AccessIdentity {
                domain: 1,
                request_id: 1,
                resolved_id: 2,
                mode: IdentityRemapMode::RedirectBank,
                source: IdentityAddressSource::Bus,
                trace_labels: Some(IdentityTraceLabels::new("SysVF", "MyVF")),
            }),
            alias_access_policy: AliasAccessPolicy::READ_WRITE,
            is_alias: false,
            alias_name: None,
            full_name: &original_name,
        };

        let mut info = RegisterMap::<()>::make_access_info(
            &resolved,
            RegTransactionKind::Read,
            0,
            0,
            u32::MAX as u64,
            0,
            0,
        );
        info.set_index_field_at_dimension::<TestVlPool>(3, 0).unwrap();
        info.set_mapped_field_from_coordinate::<TestLPool, TestVlPool>(7).unwrap();

        assert_eq!(format!("{}", RegTraceName { resolved: &resolved }), "VF[2].POOL_QOS[7]");
        assert_eq!(
            format!(
                "{}",
                RegAccessTrace {
                    resolved: &resolved,
                    info: &info,
                    split: Some(Split64TraceAction::CommitHigh),
                }
            ),
            "addr=0x1211200->0x1411200 | SysVF[1]->MyVF[2] | VlPool[3]->LPool[7] | split64=commit-high"
        );
    }
}

#[cfg(test)]
mod reconstructed_layout_tests {
    use super::*;

    #[test]
    fn identity_regions_can_interleave_and_redirect_mmio() {
        let mut map = RegisterMap::<()>::new(0x40, "identity", None);
        let first = map.create_reg::<u32>(0x10, "first");
        let second = map.create_reg::<u32>(0x20, "second");
        first.write(0x11);
        second.write(0x22);

        let mode = IdentityRemapMode::RedirectBank;
        let labels = IdentityTraceLabels::new("request", "resolved");
        map.register_identity_repeat_window_with_trace(
            0x10, 2, 0x10, 8, 0, 4, 1, mode, Some(labels), "data",
        )
        .unwrap();
        map.register_identity_repeat_window(0x10, 2, 0x10, 8, 4, 4, 2, mode, "other")
            .unwrap();
        assert!(matches!(
            map.register_identity_repeat_window(0x20, 1, 8, 8, 0, 4, 3, mode, "conflict"),
            Err(RegisterMapError::IdentityWindowConflict { .. })
        ));
        assert!(matches!(
            map.register_identity_repeat_window(0x30, 1, 8, 8, 6, 4, 3, mode, "oversized"),
            Err(RegisterMapError::InvalidIdentityWindow { .. })
        ));
        assert_eq!(map.identity_windows().len(), 2);
        assert_eq!(map.identity_windows()[0].trace_labels, Some(labels));

        map.set_identity_resolver(|_, request| {
            assert_eq!((request.domain, request.request_id), (1, 1));
            Ok::<u32, IdentityResolveError>(0)
        });
        map.finalize().unwrap();
        assert_eq!(
            map.try_mmio_read_sized(&mut (), 0x20, 4),
            RegMmioReadResult::ok(0x11)
        );
    }

    #[test]
    fn finalized_alias_keeps_repeat_source_and_downstream_boundary() {
        let mut map = RegisterMap::<()>::new(0x80, "alias", None);
        map.map_alias_window_with_policy(
            0x20, 0, 4, AliasAccessPolicy::READ_ONLY_ERROR_WRITES,
        )
        .unwrap();
        let mut layout = map.layout("layout");
        layout
            .repeat_aperture_at(0x30, 2, 0x10, 0x10, "bank", |_, _| Ok(()))
            .unwrap();
        layout
            .routed_alias_in_aperture(
                0x40, &RegRegion::new(0x20, 8, "target"), AccessRoute::ALIAS, "outer",
            )
            .unwrap();
        layout.finish().unwrap();

        let resolution = map.resolve_static_address(0x42, 2).unwrap();
        assert_eq!(resolution.canonical_offset, 2);
        assert_eq!(resolution.source_instance, Some(1));
        assert_eq!(
            resolution.access_policy,
            AliasAccessPolicy::READ_ONLY_ERROR_WRITES
        );
        assert!(matches!(
            map.resolve_static_address(0x40, 8),
            Err(RegisterMapError::AccessCrossesWindow { .. })
        ));
        assert!(map.is_finalized());
        assert!(matches!(
            map.reserve_region(0x60, 4, "late"),
            Err(RegisterMapError::Finalized)
        ));
    }

    #[test]
    fn innermost_repeat_tags_both_entries_and_alias_source_ranges() {
        let mut map = RegisterMap::<()>::new(0x80, "repeat", None);
        map.create_reg::<u32>(0x24, "existing");
        map.tag_source_instance_in_range(0x20, 8, 1);
        map.tag_source_instance_in_range(0x20, 0x10, 0);
        map.create_reg::<u32>(0x28, "added after tagging");
        assert_eq!(map.static_source_instance_at(0x20), Some(1));
        assert_eq!(map.lookup.get(0x24 / 4).unwrap().source_instance, Some(1));
        assert_eq!(map.lookup.get(0x28 / 4).unwrap().source_instance, Some(0));
    }
}

#[cfg(test)]
mod scalar_mmio_tests {
    use super::*;

    fn setup() -> (RegisterMap<()>, TypedReg<u32, (), DynamicIndex>) {
        let mut map = RegisterMap::new(0x40, "scalar", None);
        let data = map
            .create_reg_multistride::<u32>(0, vec![4], vec![4], "data")
            .with_mask(0xff00_ffff)
            .no_log();
        data.at(0).write(0xdead_beef);
        map.map_alias_window(0x10, 0, 0x10).unwrap();
        map.map_alias_window_with_policy(
            0x20, 0, 0x10, AliasAccessPolicy::READ_ONLY_ERROR_WRITES,
        )
        .unwrap();
        map.finalize().unwrap();
        (map, data)
    }

    #[test]
    fn scalar_and_generic_paths_agree_on_widths_masks_and_alias_permissions() {
        let (mut fast, fast_data) = setup();
        let (mut generic, generic_data) = setup();
        generic.set_pre_access(|_, _| Ok::<(), RegCallbackError>(()));
        for index in 0..28 {
            let size = [1, 2, 4, 8][index % 4];
            let value = u64::MAX - (index as u64 * 12345);
            for offset in [0, 1, 2, 4, 0x10, 0x13, 0x20, 0x34] {
                assert_eq!(
                    fast.try_mmio_write_sized(&mut (), offset, value, size),
                    generic.mmio_write_generic(&mut (), offset, value, size, None)
                );
                assert_eq!(
                    fast.try_mmio_read_sized(&mut (), offset, size),
                    generic.mmio_read_generic(&mut (), offset, size, None)
                );
                for slot in 0..4 {
                    assert_eq!(fast_data.at(slot).read(), generic_data.at(slot).read());
                }
            }
        }
    }

    #[test]
    fn replacing_policies_after_finalize_is_visible_to_mmio() {
        let (mut map, data) = setup();
        let data = data
            .with_access_width_policy(RegisterAccessWidthPolicy::U32_ONLY)
            .with_behavior(behaviors::rc());
        data.at(0).write(0x1111);
        data.on_read(|_, value, _| Ok(value + 1));
        assert_eq!(
            map.try_mmio_read_sized(&mut (), 0, 1).result,
            RegMemTxResult::Unsupported
        );
        assert_eq!(map.try_mmio_read_sized(&mut (), 0, 4).value, 0x1112);
        assert_eq!(data.at(0).read(), 0);
        map.set_pre_access(|_, _| Err(RegCallbackError::new("blocked")));
        assert_eq!(map.try_mmio_read_sized(&mut (), 0, 4).value, 0);
    }

    #[test]
    fn read_complete_runs_on_the_last_beat_and_skips_failed_reads() {
        let mut map = RegisterMap::<Vec<u64>>::new(16, "complete", None);
        let good = map.create_reg::<u64>(0, "good")
            .with_split64_policy(Split64Policy::COMPLETE_ON_HIGH_READ)
            .no_log();
        let failed = map.create_reg::<u64>(8, "failed")
            .with_split64_policy(Split64Policy::COMPLETE_ON_HIGH_READ)
            .no_log();
        good.on_read(|_, _, _| Ok(0x1122_3344_5566_7788));
        failed.on_read(|_, _, _| Err(RegCallbackError::new("read unavailable")));
        let completion = |events: &mut Vec<u64>, response, info: &TypedRegAccessInfo<'_, Index1D>| {
            assert_eq!(info.internal_byte_offset, 4);
            events.push(response);
            Ok(())
        };
        good.on_read_complete(completion);
        failed.on_read_complete(completion);
        map.finalize().unwrap();
        let mut events = Vec::new();
        assert_eq!(map.try_mmio_read_sized(&mut events, 0, 4).value, 0x5566_7788);
        assert!(events.is_empty());
        assert_eq!(map.try_mmio_read_sized(&mut events, 4, 4).value, 0x1122_3344);
        map.try_mmio_read_sized(&mut events, 8, 4);
        map.try_mmio_read_sized(&mut events, 12, 4);
        assert_eq!(events, [0x1122_3344_5566_7788]);
    }

    #[test]
    fn identity_domain_binding_precedes_the_global_resolver() {
        let mut map = RegisterMap::<()>::new(0x20, "domain", None);
        map.create_reg::<u32>(0, "first").no_log().write(11);
        map.create_reg::<u32>(4, "second").no_log().write(22);
        map.register_identity_repeat_window(
            0, 2, 4, 4, 0, 4, 9, IdentityRemapMode::RedirectBank, "domain",
        ).unwrap();
        map.set_identity_resolver(|_, request| Ok::<u32, IdentityResolveError>(request.request_id));
        map.set_identity_resolver_for_domain(9, |_, _| Ok::<u32, IdentityResolveError>(1));
        map.finalize().unwrap();
        assert_eq!(map.try_mmio_read_sized(&mut (), 0, 4).value, 22);
        map.clear_identity_resolver_for_domain(9);
        assert_eq!(map.try_mmio_read_sized(&mut (), 0, 4).value, 11);
        map.clear_identity_resolver();
        assert_eq!(map.try_mmio_read_sized(&mut (), 0, 4), RegMmioReadResult::ok(0));
        map.set_identity_rejection_policy(IdentityRejectionPolicy::AccessError);
        assert_eq!(map.try_mmio_read_sized(&mut (), 0, 4).result, RegMemTxResult::AccessError);
        assert_eq!(map.try_mmio_write_sized(&mut (), 0, 12, 4).result, RegMemTxResult::AccessError);
    }

    #[test]
    fn mapped_scalar_fallback_reuses_the_resolved_identity() {
        let mut map = RegisterMap::<(usize, usize)>::new(0x20, "mapped", None);
        map.create_reg::<u32>(0, "first").no_log().write(11);
        let second = map.create_reg::<u32>(4, "second").no_log().with_behavior(behaviors::rc());
        second.write(22);
        second.on_read(|ctx, value, info| {
            ctx.1 += 1;
            assert_eq!(info.request_id, Some(0));
            assert_eq!(info.resolved_id, Some(1));
            assert_eq!(info.address, 0);
            assert_eq!(info.resolved_address, 4);
            Ok(value + 1)
        });
        map.register_identity_repeat_window(
            0, 2, 4, 4, 0, 4, 9, IdentityRemapMode::RedirectBank, "domain",
        ).unwrap();
        map.set_identity_resolver(|ctx, _| {
            ctx.0 += 1;
            Ok::<u32, IdentityResolveError>(1)
        });
        map.finalize().unwrap();
        let mut calls = (0, 0);
        assert_eq!(map.try_mmio_read_sized(&mut calls, 0, 4).value, 23);
        assert_eq!(calls, (1, 1));
        assert_eq!(second.read(), 0);
    }

    #[test]
    fn access_field_prefix_survives_copy_and_reports_capacity() {
        struct Field<const N: usize>;
        impl<const N: usize> RegAccessField for Field<N> {
            type Value = u32;
            const NAME: &'static str = "field";
        }
        let mut fields = RegAccessFieldSet::default();
        macro_rules! fill {
            ($($n:literal),*) => {
                $(fields.insert_raw::<Field<$n>>($n, "test").unwrap();)*
            };
        }
        fill!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        let copy = fields;
        assert_eq!(copy, fields);
        assert_eq!(copy.get_raw::<Field<15>>(), Some(15));
        assert!(fields.insert_raw::<Field<16>>(16, "test").is_err());
        assert!(fields.insert_raw::<Field<12>>(15, "test").is_err());
        assert_eq!(fields, copy);
    }

    #[test]
    fn frozen_read_callbacks_can_use_backdoors_and_block_late_registration() {
        let mut map = RegisterMap::<u32>::new(16, "frozen", None);
        let first = map.create_reg::<u32>(0, "read").no_log();
        let second = map.create_reg::<u32>(4, "other").no_log();
        let inside_callback = Arc::downgrade(&second.node);
        first.write(3);
        first.on_read(|count, value, info| {
            *count += 1;
            assert_eq!(info.stored_before, 3);
            Ok(value + 2)
        });
        second.on_read_value(move |count, _| {
            *count += 1;
            borrow_node_mut(&inside_callback.upgrade().unwrap()).backdoor_write(9, 0);
            Ok(7)
        });
        map.freeze_read_bindings().unwrap();
        assert!(first.try_on_read_complete(|_, _, _| Ok(())).is_err());
        let mut calls = 0;
        assert_eq!(map.try_mmio_read_sized(&mut calls, 0, 4).value, 5);
        assert_eq!(map.try_mmio_read_sized(&mut calls, 4, 4).value, 7);
        assert_eq!(second.read(), 9);
        assert_eq!(calls, 2);
    }

    #[test]
    fn compact_scalar_read_context_preserves_mirrored_bus_and_local_addresses() {
        let mut map = RegisterMap::new(0x20, "frozen address", None);
        let reg = map.create_reg::<u32>(4, "data").no_log();
        reg.write(12);
        reg.on_read_scalar(|_, value, site| {
            assert_eq!(site.address, 0x1000_0000_4);
            assert_eq!(site.resolved_address, 4);
            assert_eq!((site.linear_index, site.stored_before), (0, 12));
            Ok(value + 1)
        });
        map.freeze_read_bindings().unwrap();
        let mut space = RegisterAddressSpace::new(map).unwrap();
        space.mount(AddressView::new("high", 0x1000_0000_0, RegRegion::new(0, 0x20, "local"))).unwrap();
        assert_eq!(space.try_mmio_read_sized(&mut (), 0x1000_0000_4, 4).value, 13);
    }
}
