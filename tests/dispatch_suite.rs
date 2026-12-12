//! Ports `tests/dispatch_suite.cpp`: declarative 1D/2D index rules with
//! passthrough, the unified `on_read` family, and dispatch across far-apart
//! sparse views with a reserve and per-alias policies.

mod common;

use bilge::prelude::*;
use register_framework::{
    address_space, map_index, repeat, view, Access, AddressView, EntityBundle, EntityBundleInfo, EntityRef, Error, ErrorKind,
    FieldKey, IdentityRemapMode, RegAccessInfo, RegDesc, RegMemTxResult, RegView, RegisterMap, TransactionPolicy, WideValue,
    REG_READ_CALLBACK_ERROR_MAGIC,
};

const VF_DOMAIN: u32 = 1;

pub struct VlPoolTag;
pub const VL_POOL: FieldKey<VlPoolTag, u32> = FieldKey::new("vl_pool");
pub struct LPoolTag;
pub const L_POOL: FieldKey<LPoolTag, u32> = FieldKey::new("l_pool");
pub struct VfRouteTag;
pub const VF_ROUTE: FieldKey<VfRouteTag, u32> = FieldKey::new("vf_route");

/// `value[15:0]`; the upper half is reserved.
#[bitsize(32)]
#[derive(FromBits, DebugBits, Clone, Copy, PartialEq, Eq)]
pub struct Word {
    pub value: u16,
    reserved: u16,
}

/// The registers of `test_index_mapping`.
struct Business<Ctx: 'static = ()> {
    queue: RegView<Word, Ctx, 2>,
    pool_config: RegView<Word, Ctx, 2>,
    unaffected: RegView<Word, Ctx, 2>,
    counter: RegView<Word, Ctx, 1>,
}

impl<Ctx: 'static> Business<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>, instance: Option<u32>) -> Result<Self, Error> {
        Ok(Self {
            queue: map.create_reg::<Word, 2>(RegDesc::new("QUEUE", 0, 32).array(&[2, 4], &[0x20, 4]), instance)?,
            pool_config: map.create_reg::<Word, 2>(RegDesc::new("POOL_CONFIG", 0x80, 32).array(&[2, 4], &[0x20, 4]), instance)?,
            unaffected: map.create_reg::<Word, 2>(RegDesc::new("UNAFFECTED", 0x100, 32).array(&[2, 4], &[0x20, 4]), instance)?,
            counter: map.create_reg::<Word, 1>(RegDesc::new("COUNTER", 0x180, 32).array(&[4], &[4]), instance)?,
        })
    }

    /// `VF_POOL_2D` and `VF_POOL_1D`: the pool coordinate feeds `LPool` for
    /// accesses that carry the VF identity and passes through otherwise.
    fn install(&self, map: &mut RegisterMap<Ctx>) -> Result<(), Error> {
        let rule = |output: FieldKey<LPoolTag, u32>| {
            map_index(output)
                .from(VL_POOL)
                .when_identity_domain(VF_DOMAIN)
                .using_resolver(L_POOL)
                .otherwise_passthrough()
        };
        let mut group = map.access_group("VF_POOL_2D")?;
        group = group.member(&self.queue).member(&self.pool_config).coordinate(VL_POOL, 1);
        group = group.derive(rule(L_POOL));
        group.install()?;
        let mut group = map.access_group("VF_POOL_1D")?;
        group = group.member(&self.counter).coordinate(VL_POOL, 0);
        group = group.derive(rule(L_POOL));
        group.install()
    }
}

impl<Ctx: 'static> EntityBundle for Business<Ctx> {
    fn bundle(&self) -> EntityBundleInfo {
        EntityBundleInfo {
            base: 0,
            name: "B".to_owned(),
            registers: vec![
                EntityRef::new(&self.queue),
                EntityRef::new(&self.pool_config),
                EntityRef::new(&self.unaffected),
                EntityRef::new(&self.counter),
            ],
        }
    }
}

/// State of the index mapping test.
#[derive(Default)]
struct IndexState {
    calls: u32,
    last_vf: u32,
    redirect: bool,
    called: bool,
}

/// `DeviceLayout`: one PF bank at 0 and eight VF banks at 0x1000 behind the
/// VF identity, every bank fitted with both index rules.
fn index_device() -> Result<(RegisterMap<IndexState>, Business<IndexState>, Vec<Business<IndexState>>), Error> {
    let mut map = RegisterMap::<IndexState>::new(0x3000, "INDEX_MAPPING")?;
    let pf = Business::new(&mut map, Some(0))?;
    pf.install(&mut map)?;
    let mut vf = Vec::new();
    for instance in 0..8 {
        let bank = Business::new(&mut map, Some(instance + 1))?;
        bank.install(&mut map)?;
        vf.push(bank);
    }
    let views: Vec<AddressView> = vf.iter().map(|bank| view("INSTANCE", 0x200).map_entity(bank, 0, 0)).collect();
    let space = address_space("DEVICE")
        .map(&view("PF", 0x200).map_entity(&pf, 0, 0), 0, 0)
        .map_repeat(
            "VF",
            0x1000,
            repeat(8).stride(0x200),
            |i| views[i].clone().identity(VF_DOMAIN, IdentityRemapMode::RedirectBank).using_resolver(VF_ROUTE),
            0,
        );
    map.apply_layout(&space)?;
    Ok((map, pf, vf))
}

#[test]
fn index_rules_select_1d_and_2d_elements_and_pass_through_without_identity() {
    let (mut map, pf, vf) = index_device().unwrap();
    map.bind_window_resolver(VF_ROUTE, |ctx: &mut IndexState, req| {
        Ok(if ctx.redirect && req.request_id == 2 { 6 } else { req.request_id })
    })
    .unwrap();
    map.bind_access_resolver(L_POOL, |ctx: &mut IndexState, info: &RegAccessInfo| {
        ctx.calls += 1;
        ctx.last_vf = info.resolved_identity().unwrap_or(u32::MAX);
        Ok((info.index_as(VL_POOL)? + 1) % 4)
    })
    .unwrap();
    let queue = vf[6].queue.clone();
    queue.on_write(move |ctx: &mut IndexState, _old: Word, info| {
        if !ctx.redirect {
            return;
        }
        // The resolver runs first: the callback sees where the access landed.
        assert_eq!((info.request_identity(), info.resolved_identity()), (Some(2), Some(6)));
        assert_eq!((info.index_as(VL_POOL), info.mapped_as(L_POOL)), (Ok(2), Ok(3)));
        assert_eq!(info.index.get(), (1, 3));
        ctx.called = true;
    });
    map.finish().unwrap();
    let mut ctx = IndexState::default();

    for bank in 0..8u64 {
        let base = 0x1000 + bank * 0x200;
        let (value, regs) = (bank as u16, &vf[bank as usize]);

        // QUEUE[1][2] is selected, the rule moves the access to QUEUE[1][3].
        assert!(map.mmio_write(&mut ctx, base + 0x28, u64::from(10 + bank)).success());
        assert_eq!((regs.queue.at2(1, 3).read().value(), regs.queue.at2(1, 2).read().value()), (10 + value, 0));
        assert!(map.mmio_write(&mut ctx, base + 0xa8, u64::from(20 + bank)).success());
        assert_eq!(regs.pool_config.at2(1, 3).read().value(), 20 + value);

        // A register outside the groups keeps the element that was addressed.
        assert!(map.mmio_write(&mut ctx, base + 0x128, u64::from(30 + bank)).success());
        assert_eq!((regs.unaffected.at2(1, 2).read().value(), regs.unaffected.at2(1, 3).read().value()), (30 + value, 0));

        // The rank-1 rule moves the last element onto itself.
        assert!(map.mmio_write(&mut ctx, base + 0x188, u64::from(40 + bank)).success());
        assert_eq!(regs.counter.at(3).read().value(), 40 + value);
    }
    assert_eq!(ctx.calls, 24);

    // The PF bank carries no identity: the index passes through and the
    // resolver is not consulted.
    assert!(map.mmio_write(&mut ctx, 0x28, 77).success());
    assert_eq!((pf.queue.at2(1, 2).read().value(), ctx.calls), (77, 24));

    // A redirected VF is routed before its index is mapped.
    ctx.redirect = true;
    assert!(map.mmio_write(&mut ctx, 0x1000 + 2 * 0x200 + 0x28, 99).success());
    assert!(ctx.called);
    assert_eq!((ctx.last_vf, vf[6].queue.at2(1, 3).read().value()), (6, 99));
}

/// `count[15:0]`, the rest reserved.
#[bitsize(32)]
#[derive(FromBits, DebugBits, Clone, Copy, PartialEq, Eq)]
struct Status {
    #[allow(dead_code)]
    count: u16,
    reserved: u16,
}

/// State of the read callback test.
#[derive(Default)]
struct Reads {
    use_model: bool,
    busy_count: u16,
    calls: u32,
    notified: u32,
    model: WideValue<512>,
    snapshots: u32,
    completed: u32,
    split_calls: u32,
}

#[test]
fn on_read_serves_scalars_wide_registers_and_transactions() {
    let mut map = RegisterMap::<Reads>::new(4096, "READS").unwrap();

    // A callback that may decline: the stored value is returned then.
    let status = map.create_reg::<Status, 0>(RegDesc::new("STATUS", 0, 32).reset(5), None).unwrap();
    status.on_read(|ctx: &mut Reads, _candidate: Status, _info| {
        ctx.calls += 1;
        ctx.use_model.then(|| Status::from(u32::from(ctx.busy_count)))
    });

    // The candidate is the value the behavior produced; storage is cleared.
    let rc = map.create_reg::<Status, 0>(RegDesc::new("RC", 4, 32).reset(9).access(Access::Rc), None).unwrap();
    rc.on_read(|_ctx: &mut Reads, candidate: Status, info| {
        assert_eq!((candidate, info.stored_after), (Status::from(9u32), 0));
        None
    });

    let direct = map.create_reg::<Status, 0>(RegDesc::new("DIRECT", 8, 32), None).unwrap();
    direct.on_read(|_: &mut Reads, _candidate: Status, _info| Some(Status::from(17u32)));

    // A callback that only observes the access.
    let notification = map.create_reg::<Status, 0>(RegDesc::new("NOTIFY", 12, 32).reset(3), None).unwrap();
    notification.on_read_info(|ctx: &mut Reads, _info| {
        ctx.notified += 1;
        None
    });

    // A wide register hands its whole value out and completes on the last beat.
    let wide = map.create_reg::<WideValue<512>, 0>(RegDesc::new("WIDE", 0x100, 512), None).unwrap();
    wide.on_read(|ctx: &mut Reads, _candidate: WideValue<512>, _info| {
        ctx.snapshots += 1;
        Some(ctx.model)
    });
    wide.on_read_complete(|ctx: &mut Reads, snapshot: WideValue<512>, _info| {
        assert_eq!((snapshot.0[0], snapshot.0[7]), (0x1122_3344, 0xaabb_ccdd_0000_0000));
        ctx.completed += 1;
    });

    // One value serves both beats of a 64-bit transaction.
    let split = map.create_reg::<u64, 0>(RegDesc::new("SPLIT", 0x200, 64).transaction(TransactionPolicy::LOW_TO_HIGH), None).unwrap();
    split.on_read(|ctx: &mut Reads, _candidate: u64, _info| {
        ctx.split_calls += 1;
        Some(0xaabb_ccdd_1122_3344)
    });

    // A callback that needs only the element coordinates.
    let indexed = map.create_reg::<Status, 2>(RegDesc::new("ARRAY", 0x300, 32).array(&[2, 3], &[0x20, 4]), None).unwrap();
    indexed.on_read_info(|_: &mut Reads, info| {
        let (row, column) = info.index.get();
        Some(Status::from(row * 10 + column))
    });

    let failure = map.create_reg::<Status, 0>(RegDesc::new("FAIL", 0x400, 32), None).unwrap();
    failure
        .try_on_read(|_: &mut Reads, _candidate: Status, _info| Err(Error::new(ErrorKind::Callback, "model unavailable")))
        .unwrap();

    // One read callback per register.
    assert!(status.try_on_read(|_: &mut Reads, _: Status, _| Ok(None)).is_err());
    map.finish().unwrap();

    let mut ctx = Reads { use_model: true, busy_count: 42, ..Reads::default() };
    ctx.model.0[0] = 0x1122_3344;
    ctx.model.0[7] = 0xaabb_ccdd_0000_0000;
    assert_eq!((map.mmio_read(&mut ctx, 0), ctx.calls, status.read()), (42, 1, Status::from(5u32)));
    ctx.use_model = false;
    assert_eq!((map.mmio_read(&mut ctx, 0), ctx.calls), (5, 2));
    assert_eq!((map.mmio_read(&mut ctx, 4), rc.read()), (9, Status::from(0)));
    assert_eq!(map.mmio_read(&mut ctx, 8), 17);
    assert_eq!((map.mmio_read(&mut ctx, 12), ctx.notified), (3, 1));

    // The first beat snapshots the register; the last one completes it.
    assert_eq!((map.mmio_read_sized(&mut ctx, 0x100, 8), ctx.snapshots, ctx.completed), (0x1122_3344, 1, 0));
    ctx.model.0[7] = 0x9999_9999_0000_0000;
    assert_eq!(map.mmio_read_sized(&mut ctx, 0x138, 8), 0xaabb_ccdd_0000_0000);
    assert_eq!((ctx.snapshots, ctx.completed), (1, 1));
    // The snapshot a callback returns does not overwrite the storage.
    assert_eq!(wide.read().0[0], 0);

    assert_eq!((map.mmio_read(&mut ctx, 0x200), map.mmio_read(&mut ctx, 0x204)), (0x1122_3344, 0xaabb_ccdd));
    assert_eq!(ctx.split_calls, 1);
    assert_eq!(map.mmio_read(&mut ctx, 0x328), 12);
    assert_eq!(map.mmio_read(&mut ctx, 0x400), REG_READ_CALLBACK_ERROR_MAGIC);
}

// ---------------------------------------------------------------------------
// dispatch_suite.cpp: test_dispatch_index
// ---------------------------------------------------------------------------

const BASE: u64 = 0x100_0000_0000;
const STEP: u64 = 1 << 38;
const HIGH: u64 = 0xffff_fff0_0000_0000;

/// A page of 128 words.
struct Values<Ctx: 'static = ()> {
    grid: RegView<u32, Ctx, 1>,
}

impl<Ctx: 'static> Values<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>) -> Result<Self, Error> {
        let grid = map.create_reg::<u32, 1>(RegDesc::new("GRID", 0, 32).array(&[128], &[4]), None)?;
        Ok(Self { grid })
    }
}

impl<Ctx: 'static> EntityBundle for Values<Ctx> {
    fn bundle(&self) -> EntityBundleInfo {
        EntityBundleInfo {
            base: 0,
            name: "VALUES".to_owned(),
            registers: vec![EntityRef::new(&self.grid)],
        }
    }
}

#[derive(Default)]
struct Sparse {
    events: u32,
    pre: u32,
    correct: bool,
    observe: bool,
    pre_enabled: bool,
    read_adjust: bool,
}

#[test]
fn sparse_aliases_reserve_and_policies_dispatch_correctly() {
    let mut map = RegisterMap::<Sparse>::new(common::SIZE, "INDEX").unwrap();
    let values = Values::new(&mut map).unwrap();

    // Every seventh alias of the page drops writes; a reserve closes the page.
    let page = view("PAGE", 4096).map_entity(&values, 0, 0).reserve(512, 4, 0);
    let mut root = address_space("SPARSE");
    for i in 0..128u64 {
        let alias = if i % 7 == 0 { page.clone().read_only_ignore_writes() } else { page.clone() };
        root = root.map(&alias, BASE + i * STEP, 0);
    }
    let root = root.map(&page, HIGH, 0);
    map.apply_layout(&root).unwrap();

    values.grid.on_write(|ctx: &mut Sparse, _previous: u32, info| {
        if !ctx.observe {
            return;
        }
        ctx.events += 1;
        ctx.correct &= info.address == BASE + STEP + 4 && info.index.linear() == 1 && info.stored_after == 55;
    });
    map.set_pre_access(|ctx: &mut Sparse, _info| {
        if ctx.pre_enabled {
            ctx.pre += 1;
        }
    })
    .unwrap();
    values.grid.on_read(|ctx: &mut Sparse, value: u32, info| {
        if ctx.read_adjust {
            ctx.correct &= info.index.get() == 1;
        }
        Some(value + u32::from(ctx.read_adjust))
    });
    map.finish().unwrap();

    let mut ctx = Sparse { correct: true, ..Sparse::default() };
    for i in 0..128u32 {
        let address = BASE + u64::from(i) * STEP + u64::from(i) * 4;
        let previous = values.grid.at(i as usize).read();
        let ignored = i % 7 == 0;
        let written = map.mmio_write(&mut ctx, address, u64::from(1000 + i));
        assert_eq!(written.result, if ignored { RegMemTxResult::Ignored } else { RegMemTxResult::Ok });
        // The high alias sees the same storage through a writable view.
        let expected = if ignored { previous } else { 1000 + i };
        assert_eq!(map.mmio_read(&mut ctx, HIGH + u64::from(i) * 4), u64::from(expected));
        // The reserve and the rest of the page stay unmapped.
        let (reserve, tail) = (BASE + u64::from(i) * STEP + 512, BASE + u64::from(i) * STEP + 4096);
        assert_eq!(map.try_mmio_read_sized(&mut ctx, reserve, 4).result, RegMemTxResult::DecodeError);
        assert_eq!(map.try_mmio_read_sized(&mut ctx, tail, 4).result, RegMemTxResult::DecodeError);
    }

    // Callbacks bound before `finish` stay live once they start observing.
    ctx.observe = true;
    assert!(map.mmio_write(&mut ctx, BASE + STEP + 4, 55).success());
    assert_eq!((ctx.events, ctx.correct), (1, true));
    ctx.pre_enabled = true;
    assert_eq!((map.mmio_read(&mut ctx, BASE + STEP + 4), ctx.pre), (55, 1));
    ctx.pre_enabled = false;
    ctx.read_adjust = true;
    assert_eq!(map.mmio_read(&mut ctx, BASE + STEP + 4), 56);
    assert_eq!((ctx.correct, ctx.pre), (true, 1));
    values.grid.reset();
    assert_eq!(values.grid.at(1).read(), 0);
}
