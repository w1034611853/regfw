//! Ports the identity and mapped-index parts of `tests/fast_path.cpp` and
//! `tests/resolver_safety.cpp`: identity families before and after finish,
//! hooks that see the resolved identity, the mapped fast path against the
//! generic engine, and strict, late and frozen resolver bindings.

mod common;

use common::{random, Encoded, Fields, Seen, R, A, B, C, SIZE};
use register_framework::{
    address_space, map_index, repeat, view, AddressView, EntityBundle, EntityBundleInfo, EntityRef, Error, ErrorKind,
    FieldKey, IdentityRejectionPolicy, IdentityRemapMode, RegAccessInfo, RegDesc, RegMemTxResult, RegView,
    RegisterMap, WideValue,
};

/// Key of the identity resolvers of the fixtures.
pub struct RouteTag;
pub const ROUTE: FieldKey<RouteTag, u32> = FieldKey::new("route");

/// Logical and mapped index keys of the one-derivation groups.
pub struct LogicalTag;
pub const LOGICAL: FieldKey<LogicalTag, u32> = FieldKey::new("Logical");
pub struct PhysicalTag;
pub const PHYSICAL: FieldKey<PhysicalTag, u32> = FieldKey::new("Physical");
/// A coordinate published as one byte, as a C++ `uint8_t` field.
pub struct ColumnTag;
pub const COLUMN: FieldKey<ColumnTag, u8> = FieldKey::new("Column");

/// The call must fail with a configuration error naming `text`.
fn configuration<T: std::fmt::Debug>(result: Result<T, Error>, text: &str) {
    let error = result.err().expect("the call must fail");
    assert_eq!(error.kind, ErrorKind::Configuration, "{error}");
    assert!(error.message.contains(text), "{} lacks {text:?}", error.message);
}

/// `vf[0]` and `vf[1]` behind one family of two 0x100-byte instances, mapped
/// at `A` and `B` and read-only at `C`.
fn identity_device<Ctx: 'static>(
    name: &str,
    make: impl FnOnce(&mut RegisterMap<Ctx>, &[R<Ctx>; 2]) -> Result<(), Error>,
    finish: bool,
) -> Result<(RegisterMap<Ctx>, [R<Ctx>; 2]), Error> {
    let mut map = RegisterMap::<Ctx>::new(SIZE, name)?;
    let vf = [R::new(&mut map, Some(0))?, R::new(&mut map, Some(1))?];
    let views: Vec<AddressView> = vf.iter().map(|regs| view("REGS", 0x100).map_entity(regs, 0, 0)).collect();
    let device = view("DEVICE", 0x200).map_repeat(
        "VF",
        0,
        repeat(2).stride(0x100),
        |i| views[i].clone().identity(7, IdentityRemapMode::RedirectBank).using_resolver(ROUTE),
        0,
    );
    let space = address_space("ROOT")
        .map(&device, A, 0)
        .map(&device, B, 0)
        .map(&device.clone().read_only_ignore_writes(), C, 0);
    map.apply_layout(&space)?;
    make(&mut map, &vf)?;
    if finish {
        map.finish()?;
    }
    Ok((map, vf))
}

#[derive(Default)]
struct Routed {
    /// Xor mask of the resolver: the requested instance is remapped by it.
    flip: u32,
}

#[test]
fn identity_family_resolves_before_and_after_finish() {
    for finalized in [false, true] {
        let (map, vf) = identity_device(
            "IDENTITY",
            |map, _| map.bind_window_resolver(ROUTE, |ctx: &mut Routed, req| Ok(req.request_id ^ ctx.flip)),
            finalized,
        )
        .unwrap();
        let mut ctx = Routed { flip: 1 };
        vf[1].mask.write(0xa5a5_a5a5);

        // The resolved instance serves the access; its write mask applies.
        assert!(map.mmio_write(&mut ctx, A + 4, 0x1234_5678).success());
        assert_eq!((map.mmio_read(&mut ctx, B + 4), vf[0].mask.read()), (0xa534_a578, 0));
        ctx.flip = 0;
        assert!(map.mmio_write(&mut ctx, A + 4, 0xdead_beef).success());
        assert_eq!(vf[0].mask.read(), 0x00ad_00ef);
        ctx.flip = 1;
        assert_eq!(map.mmio_read(&mut ctx, A + 4), 0xa534_a578);

        // The policy of the bus the access arrived on still applies.
        assert_eq!(map.mmio_write(&mut ctx, C + 4, 0).result, RegMemTxResult::Ignored);
        assert_eq!(vf[1].mask.read(), 0xa534_a578);
    }
}

/// State of the hooked identity test.
#[derive(Default)]
struct Hooked {
    phase: u32,
    pre: u32,
    reads: u32,
    writes: u32,
    saved: Option<Seen>,
}

#[test]
fn hooks_see_the_resolved_identity() {
    for finalized in [false, true] {
        let (map, vf) = identity_device(
            "HOOKED_IDENTITY",
            |map, vf| {
                let value = vf[1].value.clone();
                let resolver_value = value.clone();
                map.bind_window_resolver(ROUTE, move |ctx: &mut Hooked, req| {
                    if ctx.phase == 0 {
                        resolver_value.write(35);
                    }
                    if ctx.phase == 2 {
                        resolver_value.write(50);
                    }
                    Ok(req.request_id ^ 1)
                })?;
                map.set_pre_access(move |ctx: &mut Hooked, info| {
                    if ctx.phase != 0 {
                        return;
                    }
                    ctx.pre += 1;
                    ctx.saved = Some(Seen::new(info));
                    value.write(36);
                })?;
                vf[1].value.on_read(|ctx: &mut Hooked, value: u32, info| {
                    if ctx.phase != 1 {
                        return Some(value);
                    }
                    ctx.reads += 1;
                    ctx.saved = Some(Seen::new(info));
                    Some(value + 7)
                });
                vf[1].value.on_write(|ctx: &mut Hooked, old: u32, info| {
                    if ctx.phase != 2 {
                        return;
                    }
                    ctx.writes += 1;
                    assert_eq!(old, 50);
                    ctx.saved = Some(Seen::new(info));
                });
                Ok(())
            },
            finalized,
        )
        .unwrap();
        let mut ctx = Hooked::default();

        // The resolver runs first; the hook sees what it stored.
        assert_eq!(map.mmio_read(&mut ctx, A), 36);
        let first = ctx.saved.clone().unwrap();
        assert_eq!((ctx.pre, first.stored_before, first.request_identity, first.resolved_identity), (1, 35, Some(0), Some(1)));
        assert_eq!((first.size, first.address, first.register_width_bits, first.wide), (4, A, 32, false));

        // Later callbacks replace what the device saved, never an earlier copy.
        ctx.phase = 1;
        assert_eq!(map.mmio_read(&mut ctx, B), 43);
        assert_eq!((ctx.reads, ctx.saved.as_ref().unwrap().address), (1, B));
        assert!(map.mmio_write(&mut ctx, A, 42).success());
        assert_eq!((ctx.reads, vf[1].value.read()), (1, 42));

        ctx.phase = 2;
        assert!(map.mmio_write(&mut ctx, A, 55).success());
        let last = ctx.saved.clone().unwrap();
        assert_eq!(ctx.writes, 1);
        assert_eq!(
            (last.stored_before, last.stored_after, last.raw_data, last.request_identity, last.resolved_identity),
            (50, 55, 55, Some(0), Some(1))
        );
        assert_eq!((first.address, first.stored_before), (A, 35));
    }
}

/// Four `Fields` instances behind an identity family, and one plain `R` at
/// `A + 0x800`, as `MappedLayout` of `tests/fast_path.cpp`.
struct Mapped<Ctx: 'static = ()> {
    vf: Vec<Fields<Ctx>>,
    plain: R<Ctx>,
}

fn mapped_device<Ctx: 'static>(
    name: &str,
    make: impl FnOnce(&mut RegisterMap<Ctx>, &Mapped<Ctx>) -> Result<(), Error>,
    finish: bool,
) -> Result<(RegisterMap<Ctx>, Mapped<Ctx>), Error> {
    let mut map = RegisterMap::<Ctx>::new(SIZE, name)?;
    let mut vf = Vec::new();
    for instance in 0..4 {
        let fields = Fields::new(&mut map, Some(instance))?;
        fields.install(&mut map)?;
        vf.push(fields);
    }
    let plain = R::new(&mut map, None)?;
    let views: Vec<AddressView> = vf.iter().map(|fields| view("REGS", 0x100).map_entity(fields, 0, 0)).collect();
    let device = view("DEVICE", 0x400).map_repeat(
        "VF",
        0,
        repeat(4).stride(0x100),
        |i| views[i].clone().identity(7, IdentityRemapMode::RedirectBank).using_resolver(ROUTE),
        0,
    );
    let space = address_space("ROOT")
        .map(&device, A, 0)
        .map(&device, B, 0)
        .map(&view("REGS", 0x100).map_entity(&plain, 0, 0), A + 0x800, 0);
    map.apply_layout(&space)?;
    let regs = Mapped { vf, plain };
    make(&mut map, &regs)?;
    if finish {
        map.finish()?;
    }
    Ok((map, regs))
}

/// State of the mapped equivalence: `shift` feeds every resolver.
#[derive(Default)]
struct MappedState {
    shift: u32,
    /// Sum the callbacks accumulate; compared engine against engine.
    count: u64,
}

/// Binds the resolvers and the callbacks that both engines compare.
fn make_mapped(map: &mut RegisterMap<MappedState>, regs: &Mapped<MappedState>) -> Result<(), Error> {
    map.bind_window_resolver(ROUTE, |ctx: &mut MappedState, req| Ok((req.request_id + ctx.shift) % 4))?;
    common::bind_fields!(map, shift);
    for fields in &regs.vf {
        let table = &fields.table;
        table.on_write(|ctx: &mut MappedState, old: u32, info| {
            ctx.count += u64::from(old)
                + info.stored_after
                + u64::from(info.resolved_identity().unwrap_or(0))
                + u64::from(info.mapped_as(common::P15).unwrap_or(0));
        });
        table
            .try_on_read(|ctx: &mut MappedState, candidate: u32, info| {
                ctx.count += u64::from(info.request_identity().unwrap_or(0)) + u64::from(info.request_index.linear());
                Ok(Some(candidate ^ 0x1234_5678))
            })
            .unwrap();
        table.on_read_complete(|ctx: &mut MappedState, value: u32, info| {
            ctx.count += u64::from(value) + u64::from(info.index.linear());
        });
    }
    Ok(())
}

#[test]
fn mapped_fast_path_matches_the_generic_engine() {
    let (fast, _) = mapped_device("MAP", make_mapped, true).unwrap();
    // An unfinalized map always takes the generic engine.
    let (generic, _) = mapped_device("MAP", make_mapped, false).unwrap();
    let mut seed = 0x0123_4567_89ab_cdef;
    let (mut fast_ctx, mut generic_ctx) = (MappedState::default(), MappedState::default());
    for _ in 0..6000 {
        let x = random(&mut seed);
        fast_ctx.shift = ((x >> 24) % 4) as u32;
        generic_ctx.shift = fast_ctx.shift;
        let mut address = (if x & 1 != 0 { A } else { B }) + ((x >> 4) % 4) * 0x100 + ((x >> 8) % 4) * 4;
        let width = 1u8 << ((x >> 16) % 3);
        address += (x >> 32) % u64::from(5 - width);

        let expected = generic.mmio_write_sized(&mut generic_ctx, address, x, width).result;
        assert_eq!(fast.mmio_write_sized(&mut fast_ctx, address, x, width).result, expected, "write {address:#x} x{width}");
        let expected = generic.try_mmio_read_sized(&mut generic_ctx, address, width);
        assert_eq!(fast.try_mmio_read_sized(&mut fast_ctx, address, width), expected, "read {address:#x} x{width}");
        assert_eq!(fast_ctx.count, generic_ctx.count);
    }

    // Resolver results stay live after finish; the bindings themselves do not.
    let mut fast = fast;
    fast_ctx.shift = 0;
    assert!(fast.mmio_write(&mut fast_ctx, A, 7).success());
    configuration(fast.clear_access_resolver(common::P0), "frozen");
    configuration(fast.bind_access_resolver(common::P0, |_: &mut MappedState, _: &RegAccessInfo| Ok(0)), "frozen");
    configuration(fast.bind_window_resolver(ROUTE, |_: &mut MappedState, req| Ok(req.request_id)), "frozen");
}

/// State of the plain-register test.
#[derive(Default)]
struct Clean {
    calls: u32,
    clean: bool,
    saved: Option<Seen>,
}

#[test]
fn plain_registers_carry_no_identity_or_index_fields() {
    let (map, _) = mapped_device(
        "CONTEXT",
        |map, regs| {
            map.bind_window_resolver(ROUTE, |_: &mut Clean, req| Ok(req.request_id))?;
            common::bind_fields!(map, same);
            regs.vf[0].table.on_write(|ctx: &mut Clean, _old: u32, info| ctx.saved = Some(Seen::new(info)));
            regs.plain.codec.on_write(|ctx: &mut Clean, _old: Encoded, info| {
                ctx.calls += 1;
                ctx.clean &= !info.has_identity()
                    && info.request_identity().is_none()
                    && info.resolved_identity().is_none()
                    && info.identity_domain().is_none()
                    && info.identity_mode().is_none()
                    && info.identity_source().is_none()
                    && info.source_instance.is_none()
                    && info.access_group.is_empty()
                    && !info.is_wide()
                    && info.index_as(common::L15).is_err()
                    && info.mapped_as(common::P15).is_err();
            });
            regs.plain.wide.on_read(|_: &mut Clean, _value: WideValue<512>, _info| Some(WideValue::from_words(&[77])));
            Ok(())
        },
        true,
    )
    .unwrap();
    let mut ctx = Clean { clean: true, ..Clean::default() };

    assert!(map.mmio_write(&mut ctx, A + 4, 8).success());
    let captured = ctx.saved.clone().unwrap();
    assert!(captured.request_identity.is_some());
    assert_eq!(captured.indices.mapped[15], Some(1));

    // The registers outside the family see no identity and no index fields,
    // whatever was published for the access before.
    assert!(map.mmio_write(&mut ctx, A + 0x800 + 40, 99).success());
    assert_eq!((ctx.calls, ctx.clean), (1, true));
    assert_eq!(map.mmio_read(&mut ctx, A + 0x800 + 128), 77);
    assert!(map.mmio_write(&mut ctx, A + 0x800 + 40, 100).success());
    assert_eq!((ctx.calls, ctx.clean), (2, true));

    // An earlier snapshot is not changed by the later accesses either.
    assert_eq!((captured.indices.mapped[15], captured.resolved_identity), (Some(1), Some(0)));
}

// ---------------------------------------------------------------------------
// resolver_safety.cpp
// ---------------------------------------------------------------------------

/// One 4-byte register.
struct Word<Ctx: 'static = ()> {
    value: RegView<u32, Ctx>,
}

impl<Ctx: 'static> Word<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>, instance: Option<u32>) -> Result<Self, Error> {
        Ok(Self { value: map.create_reg::<u32, 0>(RegDesc::new("VALUE", 0, 32), instance)? })
    }
}

impl<Ctx: 'static> EntityBundle for Word<Ctx> {
    fn bundle(&self) -> EntityBundleInfo {
        EntityBundleInfo {
            base: 0,
            name: "W".to_owned(),
            registers: vec![EntityRef::new(&self.value)],
        }
    }
}

/// Two instances behind an identity family of domain 7, in a 0x200-byte map;
/// the resolver is keyed with `ROUTE` when `keyed` is set, global otherwise.
fn identity_io<Ctx: 'static>(name: &str, keyed: bool) -> Result<(RegisterMap<Ctx>, [Word<Ctx>; 2]), Error> {
    let mut map = RegisterMap::<Ctx>::new(0x200, name)?;
    let vf = [Word::new(&mut map, Some(0))?, Word::new(&mut map, Some(1))?];
    let views: Vec<AddressView> =
        vf.iter().map(|word| view("VF", 0x100).map_entity(word, 0, 0).identity(7, IdentityRemapMode::RedirectBank)).collect();
    let space = address_space("IO").map_repeat(
        "VFS",
        0,
        repeat(2).stride(0x100),
        |i| if keyed { views[i].clone().using_resolver(ROUTE) } else { views[i].clone() },
        0,
    );
    map.apply_layout(&space)?;
    Ok((map, vf))
}

/// State of the identity failure test. `mode` selects what the resolver does.
#[derive(Default)]
struct Failing {
    calls: u32,
    events: u32,
    mode: u32,
}

#[test]
fn identity_failures_follow_the_rejection_policy() {
    let (mut map, vf) = identity_io::<Failing>("IDENTITY", true).unwrap();
    vf[0].value.write(11);
    vf[1].value.write(22);
    configuration(map.finish(), "identity");
    assert!(!map.is_finished());

    vf[0].value.on_write(|ctx: &mut Failing, _old: u32, _info| ctx.events += 1);
    vf[1].value.on_write(|ctx: &mut Failing, _old: u32, _info| ctx.events += 1);
    map.bind_window_resolver(ROUTE, |ctx: &mut Failing, req| {
        ctx.calls += 1;
        match ctx.mode {
            1 => Err(Error::new(ErrorKind::Callback, "route table broken")),
            2 => Ok(2),
            3 => Err(Error::new(ErrorKind::Identity, "identity denied")),
            4 => Ok(u32::MAX),
            _ => Ok(req.request_id),
        }
    })
    .unwrap();
    map.finish().unwrap();
    let mut ctx = Failing::default();

    // The resolver runs for accesses only.
    let _ = map.layout_stats();
    assert_eq!(ctx.calls, 0);

    // A broken resolver is a device error, whatever the policy says.
    ctx.mode = 1;
    assert_eq!(map.try_mmio_read_sized(&mut ctx, 0, 4).result, RegMemTxResult::DeviceError);
    assert_eq!(map.mmio_write(&mut ctx, 0, 33).result, RegMemTxResult::DeviceError);
    let mut data = 0;
    assert_ne!(map.qemu_mmio_read(&mut ctx, 0, &mut data, 4), 0);
    assert_ne!(map.qemu_mmio_write(&mut ctx, 0, 33, 4), 0);

    // An identity outside the family is rejected; the policy picks the status.
    ctx.mode = 2;
    assert_eq!(map.try_mmio_read_sized(&mut ctx, 0, 4).result, RegMemTxResult::AccessError);
    assert_eq!(map.mmio_write(&mut ctx, 0, 33).result, RegMemTxResult::AccessError);
    map.set_identity_rejection_policy(IdentityRejectionPolicy::Ignore);
    let ignored = map.try_mmio_read_sized(&mut ctx, 0, 4);
    assert_eq!((ignored.result, ignored.value), (RegMemTxResult::Ignored, 0xdead_beef));
    assert_eq!(map.mmio_write(&mut ctx, 0, 33).result, RegMemTxResult::Ignored);

    // An explicit rejection and an invalid id are ignored as well.
    ctx.mode = 3;
    assert_eq!(map.mmio_write(&mut ctx, 0, 33).result, RegMemTxResult::Ignored);
    ctx.mode = 4;
    assert_eq!(map.mmio_write(&mut ctx, 0, 33).result, RegMemTxResult::Ignored);
    ctx.mode = 1;
    assert_eq!(map.mmio_write(&mut ctx, 0, 33).result, RegMemTxResult::DeviceError);

    configuration(map.clear_window_resolver(ROUTE), "frozen");
    assert_eq!(map.try_mmio_read_sized(&mut ctx, 0, 4).result, RegMemTxResult::DeviceError);
    // No access reached a register.
    assert_eq!((vf[0].value.read(), vf[1].value.read(), ctx.events), (11, 22, 0));
}

#[test]
fn global_identity_resolvers_reject_like_keyed_ones() {
    for rejected in [5u32, u32::MAX] {
        let (mut map, vf) = identity_io::<()>("GLOBAL_IDENTITY", false).unwrap();
        vf[0].value.write(11);
        vf[1].value.write(22);

        // Without a resolver an access fails as a device error.
        map.clear_identity_resolver().unwrap();
        assert!(!map.has_identity_resolver());
        assert_eq!(map.write(0, 33).result, RegMemTxResult::DeviceError);
        map.set_identity_resolver(move |_: &mut (), _| Ok(rejected)).unwrap();
        assert!(map.has_identity_resolver());

        for finished in [false, true] {
            if finished {
                map.finish().unwrap();
            }
            map.set_identity_rejection_policy(IdentityRejectionPolicy::AccessError);
            assert_eq!(map.try_read_sized(0, 4).result, RegMemTxResult::AccessError);
            assert_eq!(map.write(0, 33).result, RegMemTxResult::AccessError);
            map.set_identity_rejection_policy(IdentityRejectionPolicy::Ignore);
            let read = map.try_read_sized(0, 4);
            assert_eq!((read.result, read.value), (RegMemTxResult::Ignored, 0xdead_beef));
            assert_eq!(map.write(0, 33).result, RegMemTxResult::Ignored);
            assert_eq!((vf[0].value.read(), vf[1].value.read()), (11, 22));
        }
    }
}

#[test]
fn identity_resolvers_may_be_bound_after_a_failed_finish() {
    let (mut map, vf) = identity_io::<()>("LATE_IDENTITY", true).unwrap();
    map.defer_window_resolver(ROUTE).unwrap();
    configuration(map.finish(), "identity");
    assert_eq!(map.write(0, 9).result, RegMemTxResult::DeviceError);
    assert!(!map.has_window_resolver(ROUTE));

    map.bind_window_resolver(ROUTE, |_: &mut (), req| Ok(req.request_id)).unwrap();
    assert!(map.has_window_resolver(ROUTE));
    map.finish().unwrap();
    assert!(map.write(0, 9).success());
    assert_eq!(vf[0].value.read(), 9);
}

/// `VALUE[2]`: the logical index of each element feeds one derived index.
struct Indexed<Ctx: 'static = ()> {
    value: RegView<u32, Ctx, 1>,
}

impl<Ctx: 'static> Indexed<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>, instance: Option<u32>) -> Result<Self, Error> {
        Ok(Self { value: map.create_reg::<u32, 1>(RegDesc::new("VALUE", 0, 32).array(&[2], &[4]), instance)? })
    }

    fn install(&self, map: &mut RegisterMap<Ctx>) -> Result<(), Error> {
        let mut group = map.access_group("POOL")?;
        group = group.member(&self.value).coordinate(LOGICAL, 0);
        group = group.derive(map_index(PHYSICAL).from(LOGICAL).using_resolver(PHYSICAL));
        group.install()
    }
}

impl<Ctx: 'static> EntityBundle for Indexed<Ctx> {
    fn bundle(&self) -> EntityBundleInfo {
        EntityBundleInfo {
            base: 0,
            name: "I".to_owned(),
            registers: vec![EntityRef::new(&self.value)],
        }
    }
}

fn indexed<Ctx: 'static>(name: &str) -> Result<(RegisterMap<Ctx>, Indexed<Ctx>), Error> {
    let mut map = RegisterMap::<Ctx>::new(0x100, name)?;
    let regs = Indexed::new(&mut map, None)?;
    regs.install(&mut map)?;
    Ok((map, regs))
}

#[derive(Default)]
struct IndexState {
    calls: u32,
}

#[test]
fn index_resolvers_are_required_at_finish_and_frozen_after_it() {
    // A resolver no access group refers to is not a dependency.
    let mut unused = RegisterMap::<()>::new(0x100, "UNUSED").unwrap();
    unused.bind_access_resolver(PHYSICAL, |_: &mut (), _: &RegAccessInfo| Ok(0)).unwrap();
    assert!(unused.has_access_resolver(PHYSICAL));
    unused.clear_access_resolver(PHYSICAL).unwrap();
    assert!(!unused.has_access_resolver(PHYSICAL));
    unused.finish().unwrap();

    let (mut map, regs) = indexed::<IndexState>("INDEX").unwrap();
    configuration(map.finish(), "index:Physical");
    assert!(!map.is_finished());
    map.bind_access_resolver(PHYSICAL, |ctx: &mut IndexState, info| {
        ctx.calls += 1;
        Ok(1 - info.index_as(LOGICAL)?)
    })
    .unwrap();
    map.finish().unwrap();
    let mut ctx = IndexState::default();

    // The resolver runs for accesses only.
    let _ = map.layout_stats();
    assert_eq!(ctx.calls, 0);
    assert!(map.mmio_write(&mut ctx, 0, 17).success());
    assert_eq!((regs.value.at(1).read(), regs.value.at(0).read(), ctx.calls), (17, 0, 1));
    configuration(map.clear_access_resolver(PHYSICAL), "frozen");
    configuration(map.bind_access_resolver(PHYSICAL, |_: &mut IndexState, _: &RegAccessInfo| Ok(0)), "frozen");
    assert_eq!(map.mmio_read(&mut ctx, 0), 17);

    // A late binding fails finish, which leaves the layout in place for a retry.
    let (mut map, regs) = indexed::<IndexState>("LATE").unwrap();
    map.defer_access_resolver(PHYSICAL).unwrap();
    configuration(map.finish(), "index:Physical");
    assert_eq!(map.mmio_write(&mut IndexState::default(), 0, 19).result, RegMemTxResult::DeviceError);
    assert!(!map.has_access_resolver(PHYSICAL));
    map.bind_access_resolver(PHYSICAL, |_: &mut IndexState, info| info.index_as(LOGICAL)).unwrap();
    map.finish().unwrap();
    assert!(map.mmio_write(&mut IndexState::default(), 0, 19).success());
    assert_eq!(regs.value.at(0).read(), 19);
}

/// State of the light-resolver test: `output` is what the resolver answers.
#[derive(Default)]
struct Light {
    output: i32,
    calls: u32,
}

#[test]
fn light_resolvers_see_identity_and_logical_index_only() {
    for instance in [None, Some(7)] {
        let mut map = RegisterMap::<Light>::new(4096, "NO_IDENTITY").unwrap();
        let words = map.create_reg::<u32, 2>(RegDesc::new("WORDS", 0, 32).array(&[2, 260], &[1040, 4]), instance).unwrap();
        let mut group = map.access_group("TABLE").unwrap();
        group = group.member(&words).coordinate(LOGICAL, 0).coordinate(COLUMN, 1);
        group = group.derive(map_index(PHYSICAL).from(COLUMN).using_resolver(PHYSICAL));
        group.install().unwrap();

        // The coordinate is narrowed to the type of its field before it is mapped.
        map.bind_index_resolver(PHYSICAL, move |ctx: &mut Light, vf: u32, logical: u32| {
            ctx.calls += 1;
            assert_eq!((vf, logical), (instance.unwrap_or(0), 258 & 0xff));
            match ctx.output {
                -2 => Err(Error::new(ErrorKind::Callback, "device error")),
                output => Ok(output as u32),
            }
        })
        .unwrap();
        map.finish().unwrap();
        let mut ctx = Light::default();
        let address = 1040 + 258 * 4;

        ctx.output = 7;
        assert!(map.mmio_write(&mut ctx, address, 77).success());
        assert_eq!(words.at2(1, 7).read(), 77);
        assert_eq!(map.mmio_read_sized(&mut ctx, address, 2), 77);

        // An index outside the register is an access error; a failure a device error.
        for (output, expected) in [(260, RegMemTxResult::AccessError), (-1, RegMemTxResult::AccessError), (-2, RegMemTxResult::DeviceError)] {
            ctx.output = output;
            assert_eq!(map.mmio_write(&mut ctx, address, 91).result, expected);
        }
        assert_eq!(ctx.calls, 5);
        assert_eq!((words.at2(1, 7).read(), words.at2(1, 258).read()), (77, 0));
    }
}

/// State of `index_observation`: the resolver stores values, then picks an index.
#[derive(Default)]
struct Observation {
    selected: u32,
    calls: u32,
    /// `(stored_before, logical, request identity, resolved identity)` a rich resolver saw.
    resolver: Option<(u64, u32, Option<u32>, Option<u32>)>,
    /// `(stored_before, logical, mapped)` the hook saw.
    pre: Option<(u64, u32, u32)>,
    /// `(stored_before, stored_after)` `on_write` saw.
    write: Option<(u64, u64)>,
}

/// `X[2]` behind an identity family, as `test_resolver_lifetime` uses it.
fn lifetime_device<Ctx: 'static>(name: &str) -> Result<(RegisterMap<Ctx>, [Indexed<Ctx>; 2]), Error> {
    let mut map = RegisterMap::<Ctx>::new(128, name)?;
    let vf = [Indexed::new(&mut map, Some(0))?, Indexed::new(&mut map, Some(1))?];
    for words in &vf {
        words.install(&mut map)?;
    }
    let views: Vec<AddressView> =
        vf.iter().map(|words| view("V", 64).map_entity(words, 0, 0).identity(1, IdentityRemapMode::RedirectBank).using_resolver(ROUTE)).collect();
    let space = address_space("LIFE").map_repeat("VF", 0, repeat(2).stride(64), |i| views[i].clone(), 0);
    map.apply_layout(&space)?;
    Ok((map, vf))
}

#[test]
fn a_hook_sees_the_value_of_the_element_the_resolver_selected() {
    for finished in [false, true] {
        for light in [false, true] {
            for width in [1u8, 2, 4] {
                let (mut map, vf) = lifetime_device::<Observation>("LIFE").unwrap();
                map.bind_window_resolver(ROUTE, |_: &mut Observation, _| Ok(1)).unwrap();
                let words = vf[1].value.clone();
                let selected_words = words.clone();
                // The resolver changes both elements, then selects one.
                let select = move |ctx: &mut Observation| {
                    ctx.calls += 1;
                    selected_words.at(1).write(33);
                    selected_words.at(0).write(44);
                    ctx.selected
                };
                if light {
                    map.bind_index_resolver(PHYSICAL, move |ctx: &mut Observation, vf: u32, logical: u32| {
                        assert_eq!((vf, logical), (1, 1));
                        Ok(select(ctx))
                    })
                    .unwrap();
                } else {
                    map.bind_access_resolver(PHYSICAL, move |ctx: &mut Observation, info: &RegAccessInfo| {
                        ctx.resolver = Some((info.stored_before, info.index.linear(), info.request_identity(), info.resolved_identity()));
                        assert_eq!(info.index_as(LOGICAL), Ok(1));
                        Ok(select(ctx))
                    })
                    .unwrap();
                }
                let pre_words = words.clone();
                map.set_pre_access(move |ctx: &mut Observation, info| {
                    ctx.pre = Some((info.stored_before, info.index.linear(), info.mapped_as(PHYSICAL).unwrap_or(u32::MAX)));
                    pre_words.at(ctx.selected as usize).write(55);
                })
                .unwrap();
                words.on_write(|ctx: &mut Observation, _old: u32, info| ctx.write = Some((info.stored_before, info.stored_after)));
                if finished {
                    map.finish().unwrap();
                }
                let mut ctx = Observation::default();

                for selected in [1u32, 0] {
                    ctx.selected = selected;
                    words.at(1).write(22);
                    assert!(map.mmio_write_sized(&mut ctx, 4, 0xab, width).success());

                    // A rich resolver sees the access as requested, before its own stores.
                    if !light {
                        assert_eq!(ctx.resolver, Some((22, 1, Some(0), Some(1))));
                    }
                    // The hook sees the saved request value when the index is
                    // unchanged, else the value of the element now selected.
                    assert_eq!(ctx.pre, Some((if selected == 1 { 22 } else { 44 }, selected, selected)));

                    assert_eq!(ctx.write, Some((55, 0xab)));
                    assert_eq!(words.at(selected as usize).read(), 0xab);
                }
                assert_eq!(ctx.calls, 2);
            }
        }
    }
}

/// State of the resolver lifetime test.
#[derive(Default)]
struct Lifetime {
    fail: bool,
    redirect: bool,
    index_calls: u32,
    writes: u32,
    reads: u32,
    hooks: u32,
}

/// The frozen operations all report a configuration error.
fn frozen(map: &mut RegisterMap<Lifetime>, words: &[Indexed<Lifetime>; 2]) {
    configuration(map.clear_window_resolver(ROUTE), "frozen");
    configuration(map.bind_window_resolver(ROUTE, |_: &mut Lifetime, req| Ok(req.request_id)), "frozen");
    configuration(map.clear_identity_resolver(), "frozen");
    configuration(map.set_identity_resolver(|_: &mut Lifetime, req| Ok(req.request_id)), "frozen");
    configuration(map.clear_access_resolver(PHYSICAL), "frozen");
    configuration(map.bind_access_resolver(PHYSICAL, |_: &mut Lifetime, _: &RegAccessInfo| Ok(0)), "frozen");
    configuration(map.clear_pre_access(), "frozen");
    configuration(map.set_pre_access(|_: &mut Lifetime, _: &RegAccessInfo| {}), "frozen");
    configuration(map.clear_bound_pre_access(UNUSED), "frozen");
    configuration(map.bind_pre_access(UNUSED, |_: &mut Lifetime, _: &RegAccessInfo| {}), "frozen");
    assert!(words[0].value.try_on_read_complete(|_: &mut Lifetime, _: u32, _| Ok(())).is_err());
}

/// A hook key no view refers to.
pub struct UnusedTag;
pub const UNUSED: register_framework::PreAccessKey<UnusedTag> = register_framework::PreAccessKey::new("unused");

#[test]
fn bindings_are_replaced_before_finish_and_frozen_after_it() {
    for width in [1u8, 2, 4] {
        for hook in [false, true] {
            for throwing in [false, true] {
                let (mut map, vf) = lifetime_device::<Lifetime>("LIFE").unwrap();

                // A binding replaces an earlier one; the first is gone.
                map.bind_window_resolver(ROUTE, |_: &mut Lifetime, req| Ok(req.request_id ^ 0x5555)).unwrap();
                map.bind_window_resolver(ROUTE, |ctx: &mut Lifetime, req| Ok(req.request_id ^ u32::from(ctx.redirect))).unwrap();
                map.bind_access_resolver(PHYSICAL, |ctx: &mut Lifetime, info: &RegAccessInfo| {
                    ctx.index_calls += 1;
                    if ctx.fail {
                        return Err(Error::new(ErrorKind::Callback, "index failure"));
                    }
                    info.index_as(LOGICAL)
                })
                .unwrap();
                if hook {
                    map.set_pre_access(|ctx: &mut Lifetime, _| ctx.hooks += 1).unwrap();
                }
                map.bind_pre_access(UNUSED, |_: &mut Lifetime, _: &RegAccessInfo| {}).unwrap();
                for words in &vf {
                    words.value.on_write(|ctx: &mut Lifetime, _old: u32, _info| ctx.writes += 1);
                    words.value.on_read(|ctx: &mut Lifetime, value: u32, _info| {
                        ctx.reads += 1;
                        Some(value)
                    });
                }

                map.finish().unwrap();
                // Finish is idempotent and does not reopen registration.
                map.finish().unwrap();
                frozen(&mut map, &vf);

                let mut ctx = Lifetime { fail: throwing, ..Lifetime::default() };
                let first = map.mmio_write_sized(&mut ctx, 0, 37, width);
                assert_eq!(first.result, if throwing { RegMemTxResult::DeviceError } else { RegMemTxResult::Ok });
                assert_eq!(ctx.writes, u32::from(!throwing));

                ctx.fail = false;
                assert!(map.mmio_write_sized(&mut ctx, 0, 49, width).success());
                assert_eq!(map.mmio_read_sized(&mut ctx, 0, width), 49);
                assert_eq!((ctx.reads, ctx.index_calls), (1, 3));

                // Frozen bindings do not freeze what a resolver answers.
                ctx.redirect = true;
                assert!(map.mmio_write_sized(&mut ctx, 0, 61, width).success());
                assert_eq!((vf[1].value.at(0).read(), vf[0].value.at(0).read()), (61, 49));
                assert_eq!(ctx.hooks, if hook { 4 - u32::from(throwing) } else { 0 });
            }
        }
    }
}
