//! Fixtures shared by the core suites: the register set of the C++
//! `tests/fast_path.cpp`, its three-bus layout, the 16-field access group and
//! an owned snapshot of what a callback observed about an access.

#![allow(dead_code)]

use register_framework::{
    address_space, map_index, view, Access, AccessRoute, AliasAccessPolicy, AddressSpace, EntityBundle, EntityBundleInfo,
    EntityRef, FieldKey, FieldKeyId, IdentityAddressSource, IdentityRemapMode, RegAccessFieldSet, RegAccessInfo, RegData,
    RegDesc, RegElementIndex, RegTransactionKind, RegisterMap, RegisterRaw, RegisterValue, RegView, TransactionPolicy,
    WideValue,
};

/// Storage of `Encoded` is the value xor this constant.
pub const ENCODED_XOR: u32 = 0xa5a5_a5a5;

pub const A: u64 = 0xff71_f000_0000;
pub const B: u64 = 0xc1_0000_0000;
pub const C: u64 = 0xc2_0000_0000;

/// A register map that reaches the top of the address space.
pub const SIZE: u64 = u64::MAX & !3;

/// `value ^ 0xa5a5a5a5` in storage: a register whose raw type is not an integer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Encoded(pub u32);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodedRaw(u32);

impl RegisterRaw for EncodedRaw {
    const BITS: usize = 32;
    #[inline(always)]
    fn from_reg_data(value: RegData) -> Self {
        Self(value as u32 ^ ENCODED_XOR)
    }
    #[inline(always)]
    fn into_reg_data(self) -> RegData {
        (self.0 ^ ENCODED_XOR) as RegData
    }
}

impl RegisterValue for Encoded {
    type Raw = EncodedRaw;
    const BITS: usize = 32;
    #[inline(always)]
    fn from_raw(raw: EncodedRaw) -> Self {
        Self(raw.0)
    }
    #[inline(always)]
    fn into_raw(self) -> EncodedRaw {
        EncodedRaw(self.0)
    }
}

/// The register set of `tests/fast_path.cpp`.
pub struct R<Ctx: 'static = ()> {
    pub value: RegView<u32, Ctx>,
    pub mask: RegView<u32, Ctx>,
    pub rc: RegView<u32, Ctx>,
    pub w1c: RegView<u32, Ctx>,
    pub txn: RegView<u64, Ctx>,
    pub small: RegView<u8, Ctx>,
    pub half: RegView<u16, Ctx>,
    pub codec: RegView<Encoded, Ctx>,
    pub custom: RegView<u32, Ctx>,
    pub array: RegView<u32, Ctx, 1>,
    pub wide: RegView<WideValue<512>, Ctx>,
}

impl<Ctx: 'static> R<Ctx> {
    /// Creates the registers with the `instance` of their scope.
    pub fn new(map: &mut RegisterMap<Ctx>, instance: Option<u32>) -> Result<Self, register_framework::Error> {
        Ok(Self {
            value: map.create_reg::<u32, 0>(RegDesc::new("VALUE", 0, 32), instance)?,
            mask: map.create_reg::<u32, 0>(RegDesc::new("MASK", 4, 32).mask(0x00ff_00ff), instance)?,
            rc: map.create_reg::<u32, 0>(RegDesc::new("RC", 8, 32).access(Access::Rc), instance)?,
            w1c: map.create_reg::<u32, 0>(RegDesc::new("W1C", 12, 32).access(Access::W1c).reset(0xffff_ffff), instance)?,
            txn: map.create_reg::<u64, 0>(RegDesc::new("TXN", 16, 64).transaction(TransactionPolicy::LOW_TO_HIGH), instance)?,
            small: map.create_reg::<u8, 0>(RegDesc::new("SMALL", 32, 8), instance)?,
            half: map.create_reg::<u16, 0>(RegDesc::new("HALF", 36, 16), instance)?,
            codec: map.create_reg::<Encoded, 0>(RegDesc::new("CODEC", 40, 32), instance)?,
            custom: map.create_reg::<u32, 0>(RegDesc::new("CUSTOM", 48, 32), instance)?,
            array: map.create_reg::<u32, 1>(RegDesc::new("ARRAY", 64, 32).array(&[4], &[8]), instance)?,
            wide: map.create_reg::<WideValue<512>, 0>(RegDesc::new("WIDE", 128, 512), instance)?,
        })
    }
}

impl<Ctx: 'static> EntityBundle for R<Ctx> {
    fn bundle(&self) -> EntityBundleInfo {
        EntityBundleInfo {
            base: 0,
            name: "R".to_owned(),
            registers: vec![
                EntityRef::new(&self.value),
                EntityRef::new(&self.mask),
                EntityRef::new(&self.rc),
                EntityRef::new(&self.w1c),
                EntityRef::new(&self.txn),
                EntityRef::new(&self.small),
                EntityRef::new(&self.half),
                EntityRef::new(&self.codec),
                EntityRef::new(&self.custom),
                EntityRef::new(&self.array),
                EntityRef::new(&self.wide),
            ],
        }
    }
}

/// `reg::address_space("ROOT").map(v, A).map(v, B).map(v.read_only_ignore_writes(), C)`
/// with `v = reg::view("REGS", 0x100).map(regs)`: writable at `A` and `B`,
/// read-only at `C`.
pub fn layout(regs: &impl EntityBundle) -> AddressSpace {
    let v = view("REGS", 0x100).map_entity(regs, 0, 0);
    address_space("ROOT")
        .map(&v, A, 0)
        .map(&v, B, 0)
        .map(&v.clone().read_only_ignore_writes(), C, 0)
}

/// Builds the fixture map and lets `make` bind hooks; freezes it when `finish`
/// is set. An unfinalized map serves every access through the generic engine.
pub fn device<Ctx: 'static>(
    name: &str,
    finish: bool,
    make: impl FnOnce(&mut RegisterMap<Ctx>, &R<Ctx>) -> Result<(), register_framework::Error>,
) -> Result<(RegisterMap<Ctx>, R<Ctx>), register_framework::Error> {
    let mut map = RegisterMap::<Ctx>::new(SIZE, name)?;
    let regs = R::new(&mut map, None)?;
    map.apply_layout(&layout(&regs))?;
    make(&mut map, &regs)?;
    if finish {
        map.finish()?;
    }
    Ok((map, regs))
}

/// Zero-sized tag of a logical index key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LogicalTag<const N: u32>(pub ());

/// Zero-sized tag of a mapped index key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PhysicalTag<const N: u32>(pub ());

/// Typed key of a logical index: `L0..L15`.
pub type Logical<const N: u32> = FieldKey<LogicalTag<N>, u32>;
/// Typed key of a mapped index: `P0..P15`.
pub type Physical<const N: u32> = FieldKey<PhysicalTag<N>, u32>;

/// Logical index keys of the access groups.
pub mod logical {
    use register_framework::FieldKey;
    use super::Logical;

    pub const L0: Logical<0> = FieldKey::new("L0");
    pub const L1: Logical<1> = FieldKey::new("L1");
    pub const L2: Logical<2> = FieldKey::new("L2");
    pub const L3: Logical<3> = FieldKey::new("L3");
    pub const L4: Logical<4> = FieldKey::new("L4");
    pub const L5: Logical<5> = FieldKey::new("L5");
    pub const L6: Logical<6> = FieldKey::new("L6");
    pub const L7: Logical<7> = FieldKey::new("L7");
    pub const L8: Logical<8> = FieldKey::new("L8");
    pub const L9: Logical<9> = FieldKey::new("L9");
    pub const L10: Logical<10> = FieldKey::new("L10");
    pub const L11: Logical<11> = FieldKey::new("L11");
    pub const L12: Logical<12> = FieldKey::new("L12");
    pub const L13: Logical<13> = FieldKey::new("L13");
    pub const L14: Logical<14> = FieldKey::new("L14");
    pub const L15: Logical<15> = FieldKey::new("L15");
}

/// Mapped index keys of the access groups.
pub mod physical {
    use register_framework::FieldKey;
    use super::Physical;

    pub const P0: Physical<0> = FieldKey::new("P0");
    pub const P1: Physical<1> = FieldKey::new("P1");
    pub const P2: Physical<2> = FieldKey::new("P2");
    pub const P3: Physical<3> = FieldKey::new("P3");
    pub const P4: Physical<4> = FieldKey::new("P4");
    pub const P5: Physical<5> = FieldKey::new("P5");
    pub const P6: Physical<6> = FieldKey::new("P6");
    pub const P7: Physical<7> = FieldKey::new("P7");
    pub const P8: Physical<8> = FieldKey::new("P8");
    pub const P9: Physical<9> = FieldKey::new("P9");
    pub const P10: Physical<10> = FieldKey::new("P10");
    pub const P11: Physical<11> = FieldKey::new("P11");
    pub const P12: Physical<12> = FieldKey::new("P12");
    pub const P13: Physical<13> = FieldKey::new("P13");
    pub const P14: Physical<14> = FieldKey::new("P14");
    pub const P15: Physical<15> = FieldKey::new("P15");
}

pub use logical::{L0, L1, L10, L11, L12, L13, L14, L15, L2, L3, L4, L5, L6, L7, L8, L9};
pub use physical::{P0, P1, P10, P11, P12, P13, P14, P15, P2, P3, P4, P5, P6, P7, P8, P9};

/// Ids of `L0..L15`, in order.
pub fn logical_ids() -> [FieldKeyId; 16] {
    [
        L0.id(), L1.id(), L2.id(), L3.id(), L4.id(), L5.id(), L6.id(), L7.id(), L8.id(), L9.id(), L10.id(), L11.id(),
        L12.id(), L13.id(), L14.id(), L15.id(),
    ]
}

/// Ids of `P0..P15`, in order.
pub fn physical_ids() -> [FieldKeyId; 16] {
    [
        P0.id(), P1.id(), P2.id(), P3.id(), P4.id(), P5.id(), P6.id(), P7.id(), P8.id(), P9.id(), P10.id(), P11.id(),
        P12.id(), P13.id(), P14.id(), P15.id(),
    ]
}

/// Binds the 16 `P` resolvers of the access group. `shift` maps each logical
/// index to `(index + ctx.shift) % 4`, `same` leaves it unchanged.
#[allow(unused_macros)]
macro_rules! bind_fields {
    ($map:expr, shift) => {
        $map.bind_access_resolver(crate::common::P0, |ctx, info| Ok((info.index_as(crate::common::L0)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P1, |ctx, info| Ok((info.index_as(crate::common::L1)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P2, |ctx, info| Ok((info.index_as(crate::common::L2)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P3, |ctx, info| Ok((info.index_as(crate::common::L3)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P4, |ctx, info| Ok((info.index_as(crate::common::L4)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P5, |ctx, info| Ok((info.index_as(crate::common::L5)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P6, |ctx, info| Ok((info.index_as(crate::common::L6)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P7, |ctx, info| Ok((info.index_as(crate::common::L7)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P8, |ctx, info| Ok((info.index_as(crate::common::L8)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P9, |ctx, info| Ok((info.index_as(crate::common::L9)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P10, |ctx, info| Ok((info.index_as(crate::common::L10)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P11, |ctx, info| Ok((info.index_as(crate::common::L11)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P12, |ctx, info| Ok((info.index_as(crate::common::L12)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P13, |ctx, info| Ok((info.index_as(crate::common::L13)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P14, |ctx, info| Ok((info.index_as(crate::common::L14)? + ctx.shift) % 4))?;
        $map.bind_access_resolver(crate::common::P15, |ctx, info| Ok((info.index_as(crate::common::L15)? + ctx.shift) % 4))?;
    };
    ($map:expr, same) => {
        $map.bind_access_resolver(crate::common::P0, |_, info| info.index_as(crate::common::L0))?;
        $map.bind_access_resolver(crate::common::P1, |_, info| info.index_as(crate::common::L1))?;
        $map.bind_access_resolver(crate::common::P2, |_, info| info.index_as(crate::common::L2))?;
        $map.bind_access_resolver(crate::common::P3, |_, info| info.index_as(crate::common::L3))?;
        $map.bind_access_resolver(crate::common::P4, |_, info| info.index_as(crate::common::L4))?;
        $map.bind_access_resolver(crate::common::P5, |_, info| info.index_as(crate::common::L5))?;
        $map.bind_access_resolver(crate::common::P6, |_, info| info.index_as(crate::common::L6))?;
        $map.bind_access_resolver(crate::common::P7, |_, info| info.index_as(crate::common::L7))?;
        $map.bind_access_resolver(crate::common::P8, |_, info| info.index_as(crate::common::L8))?;
        $map.bind_access_resolver(crate::common::P9, |_, info| info.index_as(crate::common::L9))?;
        $map.bind_access_resolver(crate::common::P10, |_, info| info.index_as(crate::common::L10))?;
        $map.bind_access_resolver(crate::common::P11, |_, info| info.index_as(crate::common::L11))?;
        $map.bind_access_resolver(crate::common::P12, |_, info| info.index_as(crate::common::L12))?;
        $map.bind_access_resolver(crate::common::P13, |_, info| info.index_as(crate::common::L13))?;
        $map.bind_access_resolver(crate::common::P14, |_, info| info.index_as(crate::common::L14))?;
        $map.bind_access_resolver(crate::common::P15, |_, info| info.index_as(crate::common::L15))?;
    };
}
#[allow(unused_imports)]
pub(crate) use bind_fields;

/// The 16-field access group of `tests/fast_path.cpp`: a rank-1 table of four
/// elements whose logical index feeds 16 derived indices.
pub struct Fields<Ctx: 'static = ()> {
    pub table: RegView<u32, Ctx, 1>,
    pub plain: RegView<u32, Ctx>,
}

impl<Ctx: 'static> Fields<Ctx> {
    pub fn new(map: &mut RegisterMap<Ctx>, instance: Option<u32>) -> Result<Self, register_framework::Error> {
        Ok(Self {
            table: map.create_reg::<u32, 1>(RegDesc::new("TABLE", 0, 32).array(&[4], &[4]), instance)?,
            plain: map.create_reg::<u32, 0>(RegDesc::new("PLAIN", 32, 32), instance)?,
        })
    }

    /// Installs the group: `TABLE` is the member, `L0..L15` its coordinates
    /// and `P0..P15` the derived indices.
    pub fn install(&self, map: &mut RegisterMap<Ctx>) -> Result<(), register_framework::Error> {
        let mut group = map.access_group("ALL_FIELDS")?;
        group = group.member(&self.table);
        group = group.coordinate(L0, 0).coordinate(L1, 0).coordinate(L2, 0).coordinate(L3, 0);
        group = group.coordinate(L4, 0).coordinate(L5, 0).coordinate(L6, 0).coordinate(L7, 0);
        group = group.coordinate(L8, 0).coordinate(L9, 0).coordinate(L10, 0).coordinate(L11, 0);
        group = group.coordinate(L12, 0).coordinate(L13, 0).coordinate(L14, 0).coordinate(L15, 0);
        group = group.derive(map_index(P0).from(L0).using_resolver(P0));
        group = group.derive(map_index(P1).from(L1).using_resolver(P1));
        group = group.derive(map_index(P2).from(L2).using_resolver(P2));
        group = group.derive(map_index(P3).from(L3).using_resolver(P3));
        group = group.derive(map_index(P4).from(L4).using_resolver(P4));
        group = group.derive(map_index(P5).from(L5).using_resolver(P5));
        group = group.derive(map_index(P6).from(L6).using_resolver(P6));
        group = group.derive(map_index(P7).from(L7).using_resolver(P7));
        group = group.derive(map_index(P8).from(L8).using_resolver(P8));
        group = group.derive(map_index(P9).from(L9).using_resolver(P9));
        group = group.derive(map_index(P10).from(L10).using_resolver(P10));
        group = group.derive(map_index(P11).from(L11).using_resolver(P11));
        group = group.derive(map_index(P12).from(L12).using_resolver(P12));
        group = group.derive(map_index(P13).from(L13).using_resolver(P13));
        group = group.derive(map_index(P14).from(L14).using_resolver(P14));
        group = group.derive(map_index(P15).from(L15).using_resolver(P15));
        group.install()
    }

}

impl<Ctx: 'static> EntityBundle for Fields<Ctx> {
    fn bundle(&self) -> EntityBundleInfo {
        EntityBundleInfo {
            base: 0,
            name: "F".to_owned(),
            registers: vec![EntityRef::new(&self.table), EntityRef::new(&self.plain)],
        }
    }
}

/// `reg::address_space("FIELDS").map(reg::view("REGS", 64).map(regs), A)`.
pub fn fields_layout(regs: &impl EntityBundle) -> AddressSpace {
    address_space("FIELDS").map(&view("REGS", 64).map_entity(regs, 0, 0), A, 0)
}

/// The logical and the mapped index fields of an access; `None` when absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Indices {
    pub logical: Vec<Option<u32>>,
    pub mapped: Vec<Option<u32>>,
}

fn index(fields: &RegAccessFieldSet, key: FieldKeyId) -> Option<u32> {
    fields.get(key).map(|field| field.value as u32)
}

impl Indices {
    /// The index fields of `info`.
    pub fn of(info: &RegAccessInfo<'_>) -> Self {
        Self {
            logical: logical_ids().iter().map(|&key| index(&info.index_fields, key)).collect(),
            mapped: physical_ids().iter().map(|&key| index(&info.mapped_fields, key)).collect(),
        }
    }
}

/// What a callback observed about one access. Compared engine against engine.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub kind: RegTransactionKind,
    pub address: u64,
    pub alias_resolved_address: u64,
    pub resolved_address: u64,
    pub size: u8,
    pub internal_byte_offset: u8,
    pub register_width_bits: u32,
    pub wide: bool,
    pub request_index: RegElementIndex,
    pub index: RegElementIndex,
    pub raw_data: u64,
    pub bus_data: u64,
    pub bus_mask: u64,
    pub stored_before: u64,
    pub stored_after: u64,
    pub route: AccessRoute,
    pub source_instance: Option<u32>,
    pub request_identity: Option<u32>,
    pub resolved_identity: Option<u32>,
    pub identity_domain: Option<u32>,
    pub identity_mode: Option<IdentityRemapMode>,
    pub identity_source: Option<IdentityAddressSource>,
    pub is_alias: bool,
    pub view_path: String,
    pub access_group: String,
    pub policy: AliasAccessPolicy,
    pub indices: Indices,
}

impl Seen {
    pub fn new(info: &RegAccessInfo<'_>) -> Self {
        Self {
            kind: info.kind,
            address: info.address,
            alias_resolved_address: info.alias_resolved_address,
            resolved_address: info.resolved_address,
            size: info.size,
            internal_byte_offset: info.internal_byte_offset,
            register_width_bits: info.register_width_bits,
            wide: info.is_wide(),
            request_index: info.request_index,
            index: info.index,
            raw_data: info.raw_data,
            bus_data: info.bus_data,
            bus_mask: info.bus_mask,
            stored_before: info.stored_before,
            stored_after: info.stored_after,
            route: info.route,
            source_instance: info.source_instance,
            request_identity: info.request_identity(),
            resolved_identity: info.resolved_identity(),
            identity_domain: info.identity_domain(),
            identity_mode: info.identity_mode(),
            identity_source: info.identity_source(),
            is_alias: info.is_alias,
            view_path: info.view_path.to_owned(),
            access_group: info.access_group.to_owned(),
            policy: info.alias_access_policy,
            indices: Indices::of(info),
        }
    }
}

/// xorshift of the C++ suites.
pub fn random(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}
