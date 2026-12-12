//! Ports `tests/formula_suite.cpp`: the decoder geometry — array patterns,
//! aliases, priorities, reserves, repeats and far-apart sparse addresses —
//! and the agreement of the generic access path with the prepared one.

mod common;

use register_framework::{
    address_space, map_index, repeat, view, Access, AddressSpace, EntityBundle, EntityBundleInfo, EntityRef, Error,
    ErrorKind, FieldKey, IdentityRemapMode, PreAccessKey, RegAccessInfo, RegDesc, RegMemTxResult, RegView, RegisterMap,
    TransactionPolicy, WideValue, INVALID_READ_VALUE,
};

pub struct RouteTag;
pub const ROUTE: FieldKey<RouteTag, u32> = FieldKey::new("route");
pub struct LogicalTag;
pub const LOGICAL: FieldKey<LogicalTag, u32> = FieldKey::new("logical");
pub struct PhysicalTag;
pub const PHYSICAL: FieldKey<PhysicalTag, u32> = FieldKey::new("physical");
pub struct GateTag;
pub const GATE: PreAccessKey<GateTag> = PreAccessKey::new("gate");

/// `EntityBundle` for a bundle named after its type whose registers are
/// listed in mapping order.
macro_rules! impl_bundle {
    ($ty:ident<$ctx:ident> $($field:ident),+ $(,)?) => {
        impl<$ctx: 'static> EntityBundle for $ty<$ctx> {
            fn bundle(&self) -> EntityBundleInfo {
                EntityBundleInfo {
                    base: 0,
                    name: stringify!($ty).to_owned(),
                    registers: vec![$(EntityRef::new(&self.$field)),+],
                }
            }
        }
    };
}

// ---------------------------------------------------------------------------
// formula_suite.cpp: test_formula_diff
// ---------------------------------------------------------------------------

/// Mixed widths, transactions, nonzero offsets.
struct BasicRegs<Ctx: 'static = ()> {
    r8: RegView<u8, Ctx>,
    r16: RegView<u16, Ctx>,
    rw: RegView<u32, Ctx>,
    mask: RegView<u32, Ctx>,
    w64: RegView<u64, Ctx>,
    big: RegView<WideValue<512>, Ctx>,
    slow: RegView<u32, Ctx>,
    huge: RegView<WideValue<2048>, Ctx>,
}

/// A transposed 512-bit array.
struct GetGroupRegs<Ctx: 'static = ()> {
    ggctl: RegView<u32, Ctx>,
    ggslot: RegView<WideValue<512>, Ctx, 2>,
}

/// An interleaved (non-monotone) 512-bit array.
struct InterleavedRegs<Ctx: 'static = ()> {
    m: RegView<WideValue<512>, Ctx, 2>,
}

/// The VF shape: an access group, an RC register and a 64-element table.
struct VfRegs<Ctx: 'static = ()> {
    table: RegView<u32, Ctx, 2>,
    rc: RegView<u32, Ctx>,
    stat: RegView<u32, Ctx, 1>,
}

/// One register reachable from every VF.
struct SharedRegs<Ctx: 'static = ()> {
    shared: RegView<u32, Ctx>,
}

/// Sparse strided arrays with holes between the elements.
struct SparseRegs<Ctx: 'static = ()> {
    lut: RegView<u32, Ctx, 1>,
    tbl: RegView<u32, Ctx, 2>,
}

impl_bundle!(BasicRegs<Ctx> r8, r16, rw, mask, w64, big, slow, huge);
impl_bundle!(GetGroupRegs<Ctx> ggctl, ggslot);
impl_bundle!(InterleavedRegs<Ctx> m);
impl_bundle!(VfRegs<Ctx> table, rc, stat);
impl_bundle!(SharedRegs<Ctx> shared);
impl_bundle!(SparseRegs<Ctx> lut, tbl);

/// All five regions and four VFs of the battery.
struct Battery<Ctx: 'static = ()> {
    basic: BasicRegs<Ctx>,
    get_group: GetGroupRegs<Ctx>,
    inter: InterleavedRegs<Ctx>,
    vf: Vec<VfRegs<Ctx>>,
    shared: SharedRegs<Ctx>,
    sparse: SparseRegs<Ctx>,
}

impl<Ctx: 'static> Battery<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>) -> Result<Self, Error> {
        let reg = |name, offset, bits| RegDesc::new(name, offset, bits);
        let basic = BasicRegs {
            r8: map.create_reg::<u8, 0>(reg("R8", 0, 8), None)?,
            r16: map.create_reg::<u16, 0>(reg("R16", 4, 16), None)?,
            rw: map.create_reg::<u32, 0>(reg("RW", 0x40, 32), None)?,
            mask: map.create_reg::<u32, 0>(reg("MASK", 0x44, 32).mask(0x00ff_00ff), None)?,
            w64: map.create_reg::<u64, 0>(reg("W64", 0x80, 64), None)?,
            big: map.create_reg::<WideValue<512>, 0>(reg("BIG", 0x100, 512).transaction(TransactionPolicy::LOW_TO_HIGH), None)?,
            slow: map.create_reg::<u32, 0>(reg("SLOW", 0x200, 32).transaction(TransactionPolicy::LOW_TO_HIGH), None)?,
            huge: map.create_reg::<WideValue<2048>, 0>(reg("WIDE2048", 0x300, 2048).transaction(TransactionPolicy::HIGH_TO_LOW), None)?,
        };
        let get_group = GetGroupRegs {
            ggctl: map.create_reg::<u32, 0>(reg("GGCTL", 0, 32), None)?,
            ggslot: map.create_reg::<WideValue<512>, 2>(reg("GGSLOT", 0x1000, 512).array(&[4, 8], &[0x20000, 0x100]), None)?,
        };
        let inter = InterleavedRegs { m: map.create_reg::<WideValue<512>, 2>(reg("M", 0, 512).array(&[2, 3], &[0x180, 0x100]), None)? };
        let mut vf = Vec::new();
        for instance in 0..4 {
            // The logical index is the column of the table; a resolver maps it.
            let table = map.create_reg::<u32, 2>(reg("TABLE", 0, 32).array(&[2, 4], &[16, 4]), Some(instance))?;
            let rc = map.create_reg::<u32, 0>(reg("RC", 0x3c, 32).access(Access::Rc), Some(instance))?;
            let stat = map.create_reg::<u32, 1>(reg("STAT", 0x80, 32).array(&[64], &[4]), Some(instance))?;
            let mut group = map.access_group("MAP")?;
            group = group.member(&table).coordinate(LOGICAL, 1);
            group = group.derive(map_index(PHYSICAL).from(LOGICAL).using_resolver(PHYSICAL));
            group.install()?;
            vf.push(VfRegs { table, rc, stat });
        }
        let shared = SharedRegs { shared: map.create_reg::<u32, 0>(reg("SHARED", 32, 32), None)? };
        let sparse = SparseRegs {
            lut: map.create_reg::<u32, 1>(reg("LUT", 0, 32).array(&[16], &[0x100]), None)?,
            tbl: map.create_reg::<u32, 2>(reg("TBL", 0x10, 32).array(&[8, 2], &[4, 0x20]), None)?,
        };
        Ok(Self { basic, get_group, inter, vf, shared, sparse })
    }

    /// The battery address space: three regions, two VF stride families, and
    /// a shared register with a second PF alias.
    fn layout(&self) -> AddressSpace {
        let vfwin = |i: usize| {
            view("VF", 0x200)
                .identity(1, IdentityRemapMode::RedirectBank)
                .using_resolver(ROUTE)
                .using_pre_access(GATE)
                .vf_to_pf()
                .map_entity(&self.vf[i], 0, 0)
                .map_entity(&self.shared, 0, 0)
        };
        address_space("BAT")
            .map(&view("BASIC", 0x400).map_entity(&self.basic, 0, 0), common::A, 0)
            .map(&view("GG", 0x100000).map_entity(&self.get_group, 0, 0), common::B, 0)
            .map(&view("INTER", 0x400).map_entity(&self.inter, 0, 0), common::C, 0)
            .map(&view("SHARED_TOP", 0x40).map_entity(&self.shared, 0, 0), common::A + 0x1000, 0)
            .map_repeat("VFS", common::A + 0x100000, repeat(4).stride(0x400), vfwin, 0)
            .map_repeat("VFS2", common::B + 0x100000, repeat(4).stride(0x1000), vfwin, 0)
            .map(&view("SPARSE", 0x1000).map_entity(&self.sparse, 0, 0).reserve(0x804, 0xF8, 0), common::C + 0x1000, 0)
    }
}

#[derive(Default)]
struct Traffic {
    shift: u32,
}

/// Builds the battery with its resolvers and hook, finished or not: an
/// unfinished map serves every access through the generic path.
fn battery(finish: bool) -> Result<(RegisterMap<Traffic>, Battery<Traffic>), Error> {
    let mut map = RegisterMap::new(common::SIZE, "BAT")?;
    let device = Battery::new(&mut map)?;
    map.apply_layout(&device.layout())?;
    map.bind_window_resolver(ROUTE, |ctx: &mut Traffic, request| Ok((request.request_id + ctx.shift) % 4))?;
    map.bind_access_resolver(PHYSICAL, |ctx: &mut Traffic, info: &RegAccessInfo| {
        let id = info.resolved_identity().ok_or_else(|| Error::new(ErrorKind::Device, "no resolved identity"))?;
        Ok((info.index_as(LOGICAL)? + ctx.shift + id) % 4)
    })?;
    map.bind_pre_access(GATE, |_: &mut Traffic, _: &RegAccessInfo| {})?;
    for vf in &device.vf {
        vf.rc.on_read(|_: &mut Traffic, value: u32, _| Some(value ^ 0x5a5a));
    }
    if finish {
        map.finish()?;
    }
    Ok((map, device))
}

/// Writes then reads through both engines; everything must match. Returns
/// the read result.
fn probe(
    generic: &RegisterMap<Traffic>,
    prepared: &RegisterMap<Traffic>,
    ctx: &mut Traffic,
    address: u64,
    size: u8,
    write: bool,
    seed: &mut u64,
) -> RegMemTxResult {
    if write {
        let value = u64::from(common::random(seed) as u32);
        let a = generic.mmio_write_sized(ctx, address, value, size);
        let b = prepared.mmio_write_sized(ctx, address, value, size);
        assert_eq!(a.result, b.result, "write {address:#x} size {size}");
    }
    let a = generic.try_mmio_read_sized(ctx, address, size);
    let b = prepared.try_mmio_read_sized(ctx, address, size);
    assert_eq!((a.result, a.value), (b.result, b.value), "read {address:#x} size {size}");
    b.result
}

#[test]
fn generic_and_prepared_paths_agree_across_the_battery_layout() {
    let (generic, _) = battery(false).unwrap();
    let (prepared, _) = battery(true).unwrap();
    assert_eq!(generic.layout_warnings().len(), prepared.layout_warnings().len());
    let mut ctx = Traffic { shift: 1 };
    let mut seed = 0x9e37_79b9_7f4a_7c15;
    let mut reached_in_region = [0usize; 10];

    // Every word of each region, plus holes, boundaries and unaligned accesses.
    let ranges: [(u64, u64); 15] = [
        (common::A, common::A + 0x400),
        (common::B, common::B + 0x200),
        (common::B + 0x1000, common::B + 0x1400),
        (common::C, common::C + 0x400),
        (common::A + 0x1000, common::A + 0x1040),
        (common::A + 0x100000, common::A + 0x100200),
        (common::A + 0x101000, common::A + 0x101040),
        (common::B + 0x100000, common::B + 0x100200),
        (common::B + 0x103000, common::B + 0x103040),
        (common::C + 0x1000, common::C + 0x1100),
        (common::C + 0x10800, common::C + 0x10900),
        (common::A - 0x100, common::A),
        (common::A + 0x400, common::A + 0x500),
        (common::B + 0x200, common::B + 0x1000),
        (common::C + 0x400, common::C + 0x800),
    ];
    for &(base, end) in &ranges {
        for address in (base..end).step_by(4) {
            for size in [1u8, 2, 4, 8] {
                if address & u64::from(size - 1) == 0 {
                    probe(&generic, &prepared, &mut ctx, address, size, false, &mut seed);
                }
            }
        }
    }

    // Random mixed traffic under a changing identity shift.
    for _ in 0..20_000 {
        let x = common::random(&mut seed);
        ctx.shift = ((x >> 60) % 4) as u32;
        let (a, b, c) = (common::A, common::B, common::C);
        let (base, span) = match x % 10 {
            0 => (a, 0x400),
            1 => (b, 0x200),
            2 => (b + 0x1000, 0x400),
            3 => (c, 0x400),
            4 => (a + 0x1000, 0x40),
            5 => (a + 0x100000 + (x % 4) * 0x400, 0x100),
            6 => (a + 0x101000 + (x % 4) * 0x400, 0x40),
            7 => (b + 0x100000 + (x % 4) * 0x1000, 0x100),
            8 => (b + 0x103000 + (x % 4) * 0x1000, 0x40),
            _ => (c + 0x1000, 0x100),
        };
        let width = 1u64 << ((x >> 8) % 4);
        let address = base + ((x >> 12) % span & !(width - 1));
        {
            let ok = probe(&generic, &prepared, &mut ctx, address, width as u8, x % 2 == 1, &mut seed).is_success();
            reached_in_region[(x % 10) as usize] += usize::from(ok);
        }
    }
    // The differential must reach the registers behind every family, not
    // only compare holes.
    let regions = reached_in_region;
    assert!(regions[0] > 100 && regions[3] > 100 && regions[5] > 400 && regions[7] > 400 && regions[8] > 100, "{regions:?}");

    // Staged beats of the wide transactions must agree too.
    let beats = |ctx: &mut Traffic, address: u64, size: u8, write: bool, value: u64| {
        let mut one = |map: &RegisterMap<Traffic>| {
            if write {
                map.try_mmio_write_sized(ctx, address, value, size).result
            } else {
                map.try_mmio_read_sized(ctx, address, size).result
            }
        };
        assert_eq!(one(&generic), one(&prepared), "beat {address:#x}");
    };
    for lane in 0..8u64 {
        beats(&mut ctx, common::A + 0x100 + lane * 8, 8, false, 0);
    }
    for lane in 0..8u64 {
        beats(&mut ctx, common::A + 0x100 + lane * 8, 8, true, 0xdead_beef + lane);
    }
    for lane in (0..8u64).step_by(2) {
        beats(&mut ctx, common::A + 0x100 + lane * 8, 8, false, 0);
    }
    for word in 0..64u64 {
        beats(&mut ctx, common::A + 0x300 + word * 4, 4, true, word * 0x0101_0101);
    }
    for word in (0..64u64).rev() {
        beats(&mut ctx, common::A + 0x300 + word * 4, 4, false, 0);
    }
    // A partially staged write stays staged in both engines.
    beats(&mut ctx, common::A + 0x100, 8, true, 0xcafe_babe);
    beats(&mut ctx, common::A + 0x340, 4, true, 0x1234_5678);
    probe(&generic, &prepared, &mut ctx, common::A + 0x40, 4, false, &mut seed);
    probe(&generic, &prepared, &mut ctx, common::B + 0x1000, 4, true, &mut seed);

    // Reset returns every register and every staged transaction to rest.
    generic.reset_all();
    prepared.reset_all();
    // Plain regions decode independently of the identity routing.
    let (direct, device) = battery(true).unwrap();
    let mut ctx = Traffic::default();
    assert!(direct.mmio_write(&mut ctx, common::A + 0x40, 0x1234_5678).success());
    assert_eq!((device.basic.rw.read(), direct.mmio_read(&mut ctx, common::A + 0x40)), (0x1234_5678, 0x1234_5678));
    direct.mmio_write(&mut ctx, common::A + 0x44, 0x1234_5678);
    assert_eq!(direct.mmio_read(&mut ctx, common::A + 0x44), 0x0034_0078);
    device.basic.w64.write(0x1122_3344_5566_7788);
    assert_eq!(direct.mmio_read_sized(&mut ctx, common::A + 0x80, 8), 0x1122_3344_5566_7788);
    // `HIGH_TO_LOW` stages from the top word down and commits on the last one.
    for word in (0..64u64).rev() {
        assert!(direct.mmio_write(&mut ctx, common::A + 0x300 + word * 4, word + 1).success());
    }
    let huge = device.basic.huge.read();
    assert_eq!((huge.0[0], huge.0[31]), (0x0000_0002_0000_0001, 0x0000_0040_0000_003f));
    let sparse = common::C + 0x1000;
    assert!(direct.mmio_write(&mut ctx, sparse + 3 * 0x100, 77).success());
    assert!(direct.mmio_write(&mut ctx, sparse + 0x10 + 2 * 4 + 0x20, 5).success());
    assert_eq!((device.sparse.lut.at(3).read(), device.sparse.tbl.at2(2, 1).read()), (77, 5));
    for hole in [common::A + 8, common::A + 0x1000, sparse + 0x504, sparse + 0x804, sparse + 0x904] {
        assert_eq!(direct.try_mmio_read_sized(&mut ctx, hole, 4).result, RegMemTxResult::DecodeError, "{hole:#x}");
    }
    for &(base, end) in &ranges {
        for address in (base..end).step_by(4) {
            probe(&generic, &prepared, &mut ctx, address, 4, false, &mut seed);
        }
    }
    assert_eq!(INVALID_READ_VALUE & 0xffff_ffff, 0xdead_beef);
}

// ---------------------------------------------------------------------------
// formula_suite.cpp: test_formula_fastpaths
// ---------------------------------------------------------------------------

pub struct TableRouteTag;
pub const TABLE_ROUTE: FieldKey<TableRouteTag, u32> = FieldKey::new("table_route");
pub struct TableLogicalTag;
pub const TABLE_LOGICAL: FieldKey<TableLogicalTag, u32> = FieldKey::new("table_logical");
pub struct TablePhysicalTag;
pub const TABLE_PHYSICAL: FieldKey<TablePhysicalTag, u32> = FieldKey::new("table_physical");
/// Where `ROUTES` is mapped; the third entrance is read-only.
pub const ENTRANCES: [u64; 3] = [0xc1_0000_0000, 0xff71_0000_0000, 0xc2_0000_0000];

pub struct TableCheckTag;
pub const TABLE_CHECK: PreAccessKey<TableCheckTag> = PreAccessKey::new("table_check");

/// The array shapes of `exercise_geometry`.
struct Shapes<Ctx: 'static = ()> {
    dense: RegView<u32, Ctx, 1>,
    strided: RegView<u32, Ctx, 1>,
    inter2: RegView<u32, Ctx, 2>,
    ladder: RegView<u32, Ctx, 3>,
    holes: RegView<u32, Ctx, 1>,
    wide: RegView<u64, Ctx, 1>,
}

impl<Ctx: 'static> Shapes<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>) -> Result<Self, Error> {
        let reg = |name: &'static str, offset: u64, dims: &'static [u32], strides: &'static [u64]| {
            RegDesc::new(name, offset, 32).array(dims, strides)
        };
        Ok(Self {
            dense: map.create_reg::<u32, 1>(reg("DENSE", 0x10, &[16], &[4]), None)?,
            strided: map.create_reg::<u32, 1>(reg("STRIDED", 0x100, &[8], &[0x10]), None)?,
            inter2: map.create_reg::<u32, 2>(reg("INTER2", 0x200, &[2, 3], &[0x180, 0x100]), None)?,
            ladder: map.create_reg::<u32, 3>(reg("LADDER", 0x1000, &[3, 2, 3], &[0x800, 0x180, 0x100]), None)?,
            holes: map.create_reg::<u32, 1>(reg("HOLES", 0x2400, &[4], &[0x14]), None)?,
            wide: map.create_reg::<u64, 1>(RegDesc::new("WIDE", 0x2500, 64).array(&[4], &[8]), None)?,
        })
    }
}

impl_bundle!(Shapes<Ctx> dense, strided, inter2, ladder, holes, wide);

fn exercise_geometry(finish: bool) {
    let mut map = RegisterMap::<()>::new(0x3000, "FP").unwrap();
    let shapes = Shapes::new(&mut map).unwrap();
    map.apply_layout(&address_space("DYN").map(&view("V", 0x3000).map_entity(&shapes, 0, 0), 0, 0)).unwrap();
    if finish {
        map.finish().unwrap();
    }
    // dense
    for i in 0..16u64 {
        map.write(0x10 + 4 * i, 0x1000 + i);
        assert_eq!(map.read(0x10 + 4 * i), 0x1000 + i);
    }
    // strided
    for i in 0..8u64 {
        map.write(0x100 + 0x10 * i, 0x2000 + i);
        assert_eq!(map.read(0x100 + 0x10 * i), 0x2000 + i);
    }
    // rank-2 interleaved: element (i, j) at 0x200 + i*0x180 + j*0x100
    for i in 0..2u64 {
        for j in 0..3u64 {
            let address = 0x200 + i * 0x180 + j * 0x100;
            map.write(address, 0x3000 + i * 3 + j);
            assert_eq!(map.read(address), 0x3000 + i * 3 + j);
        }
    }
    assert_eq!(shapes.inter2.at2(1, 1).read(), 0x3004);
    // rank-3: interleaved pair under a super-increasing ladder axis
    for k in 0..3u64 {
        for i in 0..2u64 {
            for j in 0..3u64 {
                let address = 0x1000 + k * 0x800 + i * 0x180 + j * 0x100;
                map.write(address, 0x4000 + k * 6 + i * 3 + j);
                assert_eq!(map.read(address), 0x4000 + k * 6 + i * 3 + j);
            }
        }
    }
    assert_eq!(shapes.ladder.at_nd(&[2, 1, 2]).read(), 0x4000 + 2 * 6 + 1 * 3 + 2);
    // holes must decode to nothing: failed reads return the invalid marker
    let invalid = INVALID_READ_VALUE & 0xffff_ffff;
    for hole in [0x104u64, 0x204, 0x1004, 0x1114, 0x2404] {
        assert_eq!(map.read(hole), invalid, "{hole:#x}");
    }
    // non-power-of-two strided array
    for i in 0..4u64 {
        map.write(0x2400 + 0x14 * i, 0x5000 + i);
        assert_eq!(map.read(0x2400 + 0x14 * i), 0x5000 + i);
    }
    assert_eq!(map.read(0x2404), invalid);
    // 64-bit wide array: both words of every element
    for i in 0..4u64 {
        map.write(0x2500 + 8 * i, 0x6000 + i);
        map.write(0x2504 + 8 * i, 0x7000 + i);
    }
    for i in 0..4u64 {
        assert_eq!((map.read(0x2500 + 8 * i), map.read(0x2504 + 8 * i)), (0x6000 + i, 0x7000 + i));
    }
    // one 8-byte transaction reads the whole element
    assert_eq!(map.read_sized(0x2500, 8), 0x7000_0000_6000);
}

#[test]
fn array_shapes_decode_dense_strided_interleaved_and_holed() {
    exercise_geometry(false);
    exercise_geometry(true);
}

/// Two plain registers.
struct PreparedRegs<Ctx: 'static = ()> {
    a: RegView<u32, Ctx>,
    b: RegView<u32, Ctx>,
}

impl<Ctx: 'static> PreparedRegs<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>) -> Result<Self, Error> {
        Ok(Self {
            a: map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None)?,
            b: map.create_reg::<u32, 0>(RegDesc::new("B", 4, 32), None)?,
        })
    }
}

impl_bundle!(PreparedRegs<Ctx> a, b);

#[derive(Default)]
struct Counted {
    reads: u32,
    writes: u32,
}

/// `address_space("PREPARED").map(view("V", 8).map(r), 0)`.
fn prepared(finish: bool) -> Result<(RegisterMap<Counted>, PreparedRegs<Counted>), Error> {
    let mut map = RegisterMap::new(8, "PREPARED")?;
    let regs = PreparedRegs::new(&mut map)?;
    map.apply_layout(&address_space("PREPARED").map(&view("V", 8).map_entity(&regs, 0, 0), 0, 0))?;
    if finish {
        map.finish()?;
    }
    Ok((map, regs))
}

#[test]
fn callbacks_bound_before_finish_join_the_prepared_path() {
    let mut ctx = Counted::default();
    // A plain finished map serves repeated direct decodes.
    let (plain, regs) = prepared(true).unwrap();
    regs.a.write(0x11);
    regs.b.write(0x22);
    for round in 0..3u64 {
        assert_eq!(plain.mmio_read(&mut ctx, 0), if round == 0 { 0x11 } else { 0x33 });
        assert_eq!(plain.mmio_read(&mut ctx, 4), 0x22);
        assert!(plain.mmio_write(&mut ctx, 0, 0x33).success());
        assert_eq!(regs.a.read(), 0x33);
    }

    // Callbacks configured before finish participate in prepared dispatch.
    let (mut hooked, regs) = prepared(false).unwrap();
    regs.a.on_read(|ctx: &mut Counted, value: u32, _| {
        ctx.reads += 1;
        Some(value ^ 0xff)
    });
    regs.b.on_write(|ctx: &mut Counted, _previous: u32, _| ctx.writes += 1);
    hooked.finish().unwrap();
    regs.a.write(0x33);
    assert_eq!((hooked.mmio_read(&mut ctx, 0), ctx.reads), (0xcc, 1));
    assert!(hooked.mmio_write(&mut ctx, 4, 0x44).success());
    assert_eq!((regs.b.read(), ctx.writes), (0x44, 1));

    // Another fresh map: plain reads work again end-to-end.
    let (fresh, regs) = prepared(true).unwrap();
    regs.a.write(0x55);
    for _ in 0..5 {
        assert_eq!(fresh.mmio_read(&mut ctx, 0), 0x55);
    }
}

/// One plain register at offset 0.
struct Single<Ctx: 'static = ()> {
    value: RegView<u32, Ctx>,
}

impl<Ctx: 'static> Single<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>, name: &'static str) -> Result<Self, Error> {
        Ok(Self { value: map.create_reg::<u32, 0>(RegDesc::new(name, 0, 32), None)? })
    }
}

impl_bundle!(Single<Ctx> value);

#[test]
fn a_higher_priority_scope_wins_the_overlap_whatever_its_depth() {
    let mut map = RegisterMap::<()>::new(0x10, "OVR").unwrap();
    let low = Single::new(&mut map, "X").unwrap();
    let high = Single::new(&mut map, "Y").unwrap();
    let space = address_space("OVR")
        .map(&view("LOW", 0x10).map_entity(&low, 0, 0), 0, 0)
        // Three wrapping scopes around the register.
        .map(&view("HIGH", 0x10).map(&view("WRAP", 0x10).map(&view("DEEPER", 0x10).map(&view("INNER", 0x10).map_entity(&high, 0, 0), 0, 0), 0, 0), 0, 0), 0, 10);
    map.apply_layout(&space).unwrap();
    map.finish().unwrap();
    map.write(0, 0x77);
    assert_eq!((high.value.read(), low.value.read(), map.read(0)), (0x77, 0, 0x77));
}

/// A 64-element table.
struct Bank<Ctx: 'static = ()> {
    data: RegView<u32, Ctx, 1>,
}

impl<Ctx: 'static> Bank<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>, access: Access, instance: Option<u32>) -> Result<Self, Error> {
        Ok(Self { data: map.create_reg::<u32, 1>(RegDesc::new("DATA", 0, 32).array(&[64], &[4]).access(access), instance)? })
    }
}

impl_bundle!(Bank<Ctx> data);

#[derive(Default)]
struct Mixed {
    selected: u32,
    routes: u32,
}

/// Identity domain 19 routes two equal layouts to different banks.
fn mixed_bank(finished: bool) -> Result<(RegisterMap<Mixed>, Bank<Mixed>, Bank<Mixed>), Error> {
    let mut map = RegisterMap::new(0x200, "MIXED")?;
    let ordinary = Bank::new(&mut map, Access::Rw, Some(0))?;
    let status = Bank::new(&mut map, Access::W1c, Some(1))?;
    let space = address_space("MIXED").map_repeat(
        "VF",
        0,
        repeat(2).stride(0x100),
        |i| {
            let target: &dyn EntityBundle = if i == 0 { &ordinary } else { &status };
            view("V", 0x100).identity(19, IdentityRemapMode::RedirectBank).using_resolver(TABLE_ROUTE).map_entity(target, 0, 0)
        },
        0,
    );
    map.apply_layout(&space)?;
    map.bind_window_resolver(TABLE_ROUTE, |ctx: &mut Mixed, _| {
        ctx.routes += 1;
        Ok(ctx.selected)
    })?;
    if finished {
        map.finish()?;
    }
    Ok((map, ordinary, status))
}

#[test]
fn the_selected_destination_decides_the_behavior_of_a_write() {
    for finished in [false, true] {
        let (map, ordinary, status) = mixed_bank(finished).unwrap();
        let mut ctx = Mixed::default();
        // Both VFs have identical offsets, array shape and storage width.
        assert!(map.mmio_write(&mut ctx, 4, 0xff).success());
        assert_eq!(ordinary.data.at(1).read(), 0xff);
        ctx.selected = 1;
        status.data.at(1).write(0xffff);
        assert!(map.mmio_write(&mut ctx, 4, 0xf0).success());
        assert_eq!(status.data.at(1).read(), 0xff0f);
        assert_eq!((map.mmio_read(&mut ctx, 4), ordinary.data.at(1).read(), ctx.routes), (0xff0f, 0xff, 3));
    }
}

/// A masked 4x32 table whose column a resolver remaps.
struct RoutedTable<Ctx: 'static = ()> {
    data: RegView<u32, Ctx, 2>,
}

impl<Ctx: 'static> RoutedTable<Ctx> {
    fn new(map: &mut RegisterMap<Ctx>, instance: Option<u32>) -> Result<Self, Error> {
        let data = map.create_reg::<u32, 2>(RegDesc::new("DATA", 0x40, 32).array(&[4, 32], &[0xa0, 4]).mask(0x00ff_00ff), instance)?;
        let mut group = map.access_group("INDEX")?;
        group = group.member(&data).coordinate(TABLE_LOGICAL, 1);
        group = group.derive(map_index(TABLE_PHYSICAL).from(TABLE_LOGICAL).using_resolver(TABLE_PHYSICAL));
        group.install()?;
        Ok(Self { data })
    }
}

impl_bundle!(RoutedTable<Ctx> data);

/// State of one routed bank: the resolver shift and what its hook saw.
#[derive(Default)]
struct Routed {
    shift: u32,
    routes: u32,
    hooks: u32,
    saved: Option<common::Seen>,
    /// The logical and the mapped column of the saved access.
    columns: (Option<u32>, Option<u32>),
}

/// Three routed VFs behind three entrances. The finished bank gets the light
/// resolver of `(identity, logical index)`, the other one the full access info.
fn routed_bank(overlay: bool, finish: bool) -> Result<(RegisterMap<Routed>, Vec<RoutedTable<Routed>>, Option<Single<Routed>>), Error> {
    let mut map = RegisterMap::<Routed>::new(common::SIZE, "TABLE_ROUTE")?;
    let mut vf = Vec::new();
    for instance in 0..3 {
        vf.push(RoutedTable::new(&mut map, Some(instance))?);
    }
    let vfwin = |i: usize| {
        view("VF_REGS", 0x600)
            .map_entity(&vf[i], 0, 0)
            .identity(19, IdentityRemapMode::RedirectBank)
            .using_resolver(TABLE_ROUTE)
            .using_pre_access(TABLE_CHECK)
    };
    let mut root = view("ROUTES", 0x2000).map_repeat("VF", 0, repeat(3).stride(0x600), vfwin, 0);
    let mut status = None;
    if overlay {
        let regs = Single { value: map.create_reg::<u32, 0>(RegDesc::new("STATUS", 0, 32).access(Access::W1c).reset(0xffff), None)? };
        status = Some(regs);
        root = root
            .map(&view("OVERLAY", 4).map_entity(status.as_ref().unwrap(), 0, 0), 0x650, 10)
            .map(&view("RESERVED", 4).reserve(0, 4, 0), 0xc54, 10);
    }
    let space = address_space("TABLE_ROUTE")
        .map(&root, ENTRANCES[0], 0)
        .map(&root, ENTRANCES[1], 0)
        .map(&root.clone().read_only_ignore_writes(), ENTRANCES[2], 0);
    map.apply_layout(&space)?;
    map.bind_window_resolver(TABLE_ROUTE, |ctx: &mut Routed, request| {
        ctx.routes += 1;
        Ok((request.request_id + ctx.shift) % 3)
    })?;
    let convert = |vf: u32, logical: u32, shift: u32| (vf + logical + shift) % 32;
    if finish {
        map.bind_index_resolver(TABLE_PHYSICAL, move |ctx: &mut Routed, vf, logical| Ok(convert(vf, logical, ctx.shift)))?;
    } else {
        map.bind_access_resolver(TABLE_PHYSICAL, move |ctx: &mut Routed, info: &RegAccessInfo| {
            Ok(convert(info.resolved_identity().unwrap(), info.index_as(TABLE_LOGICAL)?, ctx.shift))
        })?;
    }
    map.bind_pre_access(TABLE_CHECK, |ctx: &mut Routed, info: &RegAccessInfo| {
        ctx.hooks += 1;
        ctx.saved = Some(common::Seen::new(info));
        ctx.columns = (info.index_as(TABLE_LOGICAL).ok(), info.mapped_as(TABLE_PHYSICAL).ok());
    })?;
    if finish {
        map.finish()?;
    }
    Ok((map, vf, status))
}

fn routed_tables(overlay: bool) {
    let (fast, fast_vf, fast_overlay) = routed_bank(overlay, true).unwrap();
    let (generic, generic_vf, generic_overlay) = routed_bank(overlay, false).unwrap();
    let (mut a, mut b) = (Routed { shift: 1, ..Routed::default() }, Routed { shift: 1, ..Routed::default() });
    let expect = |map: &RegisterMap<Routed>, ctx: &mut Routed, vf: &[RoutedTable<Routed>], status: Option<&Single<Routed>>| {
        let base = ENTRANCES[0];
        if let Some(status) = status {
            // VF0's plain table word redirects to a higher-priority W1C register in VF1.
            let before = ctx.routes;
            assert!(map.mmio_write(ctx, base + 0x50, 0xf0).success());
            assert_eq!(status.value.read(), 0xff0f);
            assert_eq!((map.mmio_read(ctx, base + 0x50), ctx.routes), (0xff0f, before + 2));
        }
        assert!(map.mmio_write(ctx, base + 0x40, 0x1234_5678).success());
        assert_eq!(vf[1].data.at2(0, 2).read(), 0x0034_0078);
        assert_eq!(map.mmio_read(ctx, base + 0x40), 0x0034_0078);
        // Holes between the table rows stay undecoded.
        for hole in [0x30u64, 0xc0, 0x2a0] {
            assert_eq!(map.try_mmio_read_sized(ctx, base + hole, 4).result, RegMemTxResult::DecodeError);
        }
        // The read-only entrance drops the write.
        assert_eq!(map.mmio_write(ctx, 0xc2_0000_0040, 0).result, RegMemTxResult::Ignored);
        assert_eq!(vf[1].data.at2(0, 2).read(), 0x0034_0078);
    };
    expect(&fast, &mut a, &fast_vf, fast_overlay.as_ref());
    expect(&generic, &mut b, &generic_vf, generic_overlay.as_ref());

    // Both banks report the same access to the hook, whatever path served it.
    let check_hooks = |a: &Routed, b: &Routed| {
        assert_eq!(a.hooks, b.hooks);
        if a.hooks != 0 {
            assert_eq!(a.saved, b.saved);
            assert_eq!(a.columns, b.columns);
        }
    };
    for shift in 0..3u32 {
        (a.shift, b.shift) = (shift, shift);
        for &base in &ENTRANCES {
            for vf in 0..3u64 {
                for offset in (0..0x300u64).step_by(4) {
                    let address = base + vf * 0x600 + offset;
                    let data = 0x1234_0000 + offset + vf;
                    let x = fast.mmio_write(&mut a, address, data);
                    let y = generic.mmio_write(&mut b, address, data);
                    assert_eq!(x.result, y.result, "write {address:#x}");
                    check_hooks(&a, &b);
                    let x = fast.try_mmio_read_sized(&mut a, address, 4);
                    let y = generic.try_mmio_read_sized(&mut b, address, 4);
                    assert_eq!((x.result, x.value), (y.result, y.value), "read {address:#x}");
                    check_hooks(&a, &b);
                }
            }
        }
    }
    assert!(a.hooks > 0);
}

#[test]
fn routed_tables_match_between_the_light_and_the_full_resolver() {
    routed_tables(false);
    routed_tables(true);
}

// ---------------------------------------------------------------------------
// formula_suite.cpp: test_formula_geometry
// ---------------------------------------------------------------------------

/// Declares a bundle of `u32` registers and arrays from their descriptors.
/// `field[rank]` gives the rank of the array; `0` is a scalar.
macro_rules! registers {
    ($name:ident { $($field:ident [$rank:literal] = $desc:expr),+ $(,)? }) => {
        struct $name<Ctx: 'static = ()> {
            $($field: RegView<u32, Ctx, $rank>,)+
        }

        impl<Ctx: 'static> $name<Ctx> {
            fn new(map: &mut RegisterMap<Ctx>, instance: Option<u32>) -> Result<Self, Error> {
                Ok(Self { $($field: map.create_reg::<u32, $rank>($desc, instance)?,)+ })
            }
        }

        impl_bundle!($name<Ctx> $($field),+);
    };
}

registers!(CoordA { a[1] = RegDesc::new("A", 0, 32).array(&[4], &[0x100]) });
registers!(CoordB { b[1] = RegDesc::new("B", 0, 32).array(&[2], &[0x100]) });
registers!(ShadowRegs {
    hidden[0] = RegDesc::new("HIDDEN", 0x100, 32),
    visible[0] = RegDesc::new("VISIBLE", 0x200, 32),
});
registers!(RowMajor { data[2] = RegDesc::new("DATA", 0, 32).array(&[4, 16], &[64, 4]) });
registers!(ColMajor { data[2] = RegDesc::new("DATA", 0, 32).array(&[4, 16], &[4, 16]) });
registers!(PartitionRegs { data[1] = RegDesc::new("DATA", 0, 32).array(&[64], &[8]) });

#[test]
fn overlapping_view_envelopes_with_disjoint_registers_are_legal() {
    let mut map = RegisterMap::<()>::new(0x400, "COORD").unwrap();
    let a = CoordA::new(&mut map, None).unwrap();
    let b = CoordB::new(&mut map, None).unwrap();
    // A covers [0x000,0x304); B covers [0x0f0,0x1f4). Their envelopes overlap,
    // but A{0,0x100,0x200,0x300}+4 and B{0xf0,0x1f0}+4 are disjoint.
    let space = address_space("COORD")
        .map(&view("A", 0x400).map_entity(&a, 0, 0), 0, 0)
        .map(&view("B", 0x200).map_entity(&b, 0, 0), 0xf0, 0);
    map.apply_layout(&space).unwrap();
    map.finish().unwrap();
    assert!(map.layout_warnings().is_empty());
    a.a.at(0).write(0x1111_1111);
    a.a.at(1).write(0x2222_2222);
    b.b.at(0).write(0xa0a0_a0a0);
    b.b.at(1).write(0xb0b0_b0b0);
    assert_eq!(
        (map.read(0x000), map.read(0x100), map.read(0x0f0), map.read(0x1f0)),
        (0x1111_1111, 0x2222_2222, 0xa0a0_a0a0, 0xb0b0_b0b0)
    );
    assert!(map.write(0x100, 0x3333_3333).success());
    assert_eq!(a.a.at(1).read(), 0x3333_3333);
}

/// Each large VF keeps its own prepared view; an overlay, three reserves and
/// 48 root reserves sit around them.
fn partitioned() -> (RegisterMap<()>, Vec<PartitionRegs<()>>, PartitionRegs<()>) {
    let mut map = RegisterMap::<()>::new(common::SIZE, "PARTITION_ROOT").unwrap();
    let mut vf = Vec::new();
    for instance in 0..3 {
        vf.push(PartitionRegs::new(&mut map, Some(instance)).unwrap());
    }
    let overlay = PartitionRegs::new(&mut map, Some(3)).unwrap();
    let vfwin = |i: usize| view("REGS", 0x400).map_entity(&vf[i], 0, 0);
    let mut root = view("PARTITIONS", 0x3000)
        .map_repeat("VF", 0x1000, repeat(3).stride(0x400), vfwin, 0)
        // The overlay takes the odd words of VF0 only.
        .map(&view("OVERLAY", 0x200).map_entity(&overlay, 0, 0), 0x1004, 10)
        .map(&view("BLOCK_VF0", 4).reserve(0, 4, 0), 0x1008, 20)
        // A reserve below the registers hides nothing.
        .map(&view("LOWER_VF1", 4).reserve(0, 4, 0), 0x1410, -1)
        .map(&view("BLOCK_VF2", 4).reserve(0, 4, 0), 0x1818, 20);
    for i in 0..48u64 {
        root = root.reserve(i * 8, 4, 0);
    }
    let space = address_space("PARTITION_ROOT").map(&root, ENTRANCES[0], 0).map(&root, ENTRANCES[1], 0);
    map.apply_layout(&space).unwrap();
    map.finish().unwrap();
    (map, vf, overlay)
}

#[test]
fn reserves_of_one_entrance_do_not_mask_another() {
    let (map, vf, overlay) = partitioned();
    for base in [ENTRANCES[0], ENTRANCES[1]] {
        for vf_id in 0..3u64 {
            for i in 0..64u64 {
                let address = base + 0x1000 + vf_id * 0x400 + i * 8;
                let blocked = (vf_id == 0 && i == 1) || (vf_id == 2 && i == 3);
                let written = map.write(address, vf_id * 1000 + i + 1);
                let read = map.try_read_sized(address, 4);
                assert_eq!(written.result, if blocked { RegMemTxResult::DecodeError } else { RegMemTxResult::Ok }, "{address:#x}");
                assert_eq!(read.result, written.result);
                if !blocked {
                    assert_eq!(read.value, vf_id * 1000 + i + 1);
                }
                // The high-priority overlay occupies only VF0's odd words.
                let hole = address + 4;
                if vf_id == 0 {
                    assert!(map.write(hole, 0x8000 + i).success());
                    assert_eq!(overlay.data.at(i as usize).read() as u64, 0x8000 + i);
                } else {
                    assert_eq!(map.try_read_sized(hole, 4).result, RegMemTxResult::DecodeError);
                }
            }
        }
        for offset in [0u64, 0x17fc, 0x1a00, 0x2ffc, 0x3000] {
            assert_eq!(map.try_read_sized(base + offset, 4).result, RegMemTxResult::DecodeError, "{offset:#x}");
        }
    }
    assert_eq!((vf[0].data.at(1).read(), vf[2].data.at(3).read()), (0, 0));
}

#[test]
fn one_table_serves_row_major_and_column_major_views() {
    let mut map = RegisterMap::<()>::new(0x4000, "GEOMETRY").unwrap();
    let a = RowMajor::new(&mut map, Some(0)).unwrap();
    let b = ColMajor::new(&mut map, Some(1)).unwrap();
    let c = RowMajor::new(&mut map, Some(2)).unwrap();
    let space = address_space("GEOMETRY")
        .map(&view("A", 0x100).map_entity(&a, 0, 0), 0, 0)
        .map(&view("B", 0x100).map_entity(&b, 0, 0), 0x1000, 0)
        .map(&view("C", 0x100).map_entity(&c, 0, 0), 0x2000, 0)
        .map(&view("ALIAS", 0x100).map_entity(&a, 0, 0), 0x3000, 0);
    map.apply_layout(&space).unwrap();
    map.finish().unwrap();
    for row in 0..4u64 {
        for col in 0..16u64 {
            let linear = row * 16 + col;
            a.data.at2(row as usize, col as usize).write(100 + linear as u32);
            b.data.at2(row as usize, col as usize).write(200 + linear as u32);
            c.data.at2(row as usize, col as usize).write(300 + linear as u32);
        }
    }
    for row in 0..4u64 {
        for col in 0..16u64 {
            let linear = row * 16 + col;
            assert_eq!(map.read(linear * 4), 100 + linear);
            assert_eq!(map.read(0x1000 + row * 4 + col * 16), 200 + linear);
            assert_eq!(map.read(0x2000 + linear * 4), 300 + linear);
            // The alias reads the first table again.
            assert_eq!(map.read(0x3000 + linear * 4), 100 + linear);
        }
    }
}

#[test]
fn a_reserve_is_placed_relative_to_its_view() {
    let mut map = RegisterMap::<()>::new(0x5000, "RESV").unwrap();
    let regs = Single::new(&mut map, "TABLE").unwrap();
    // Offset 0x100 inside a view mounted at 0x1000 is [0x1100,0x3100); the
    // table at absolute 0x1000 stays before it.
    let space = address_space("RESV").map(&view("V", 0x4000).map_entity(&regs, 0, 0).reserve(0x100, 0x2000, 0), 0x1000, 0);
    map.apply_layout(&space).unwrap();
    map.finish().unwrap();
    assert!(map.write(0x1000, 0x1234_5678).success());
    assert_eq!((regs.value.read() as u64, map.read(0x1000)), (0x1234_5678, 0x1234_5678));
    // Reserved bytes still reject.
    assert!(!map.write(0x2800, 1).success());
    assert!(!map.try_read_sized(0x2810, 4).success());
    assert!(map.layout_warnings().is_empty());
}

#[test]
fn a_reserve_between_overlapping_views_shadows_exactly_one_register() {
    let mut map = RegisterMap::<()>::new(0x400, "PRUNE").unwrap();
    let a = CoordA::new(&mut map, None).unwrap();
    let b = CoordB::new(&mut map, None).unwrap();
    // The first mount ends after the second; a reserve near its end must not
    // be pruned using only the preceding mount's end.
    let space = address_space("PRUNE")
        .map(&view("A", 0x400).map_entity(&a, 0, 0), 0, 0)
        .map(&view("B", 0x200).map_entity(&b, 0, 0), 0xf0, 0)
        .map(&view("RES", 4).reserve(0, 4, 0), 0x300, 10)
        .map(&view("GAP", 4).reserve(0, 4, 0), 0x304, 10);
    map.apply_layout(&space).unwrap();
    map.finish().unwrap();
    assert!(map.write(0x200, 11).success());
    assert!(map.write(0x1f0, 12).success());
    assert_eq!((a.a.at(2).read(), b.b.at(1).read()), (11, 12));
    assert!(!map.try_read_sized(0x300, 4).success());
    assert_eq!(map.layout_warnings().len(), 1);
}

#[test]
fn equal_priority_views_must_agree_and_a_reserve_shadows_a_register() {
    // One view mapped twice at one place exposes the same bytes twice.
    let mut map = RegisterMap::<()>::new(0x400, "TWICE").unwrap();
    let regs = ShadowRegs::new(&mut map, None).unwrap();
    let v = view("V", 0x400).map_entity(&regs, 0, 0);
    map.apply_layout(&address_space("TWICE").map(&v, 0, 0).map(&v, 0, 0)).unwrap();
    map.finish().unwrap();
    assert!(map.write(0x200, 3).success());
    assert_eq!((map.read(0x200), regs.visible.read()), (3, 3));
    assert!(map.layout_warnings().is_empty());

    // Two registers of equal priority at the same bytes disagree.
    let mut map = RegisterMap::<()>::new(0x400, "CONFLICT").unwrap();
    let first = ShadowRegs::new(&mut map, None).unwrap();
    let second = ShadowRegs::new(&mut map, None).unwrap();
    let space = address_space("CONFLICT")
        .map(&view("A", 0x400).map_entity(&first, 0, 0), 0, 0)
        .map(&view("B", 0x400).map_entity(&second, 0, 0), 0, 0);
    let error = map.apply_layout(&space).err().expect("two registers at one place conflict");
    assert_eq!(error.kind, ErrorKind::Configuration);
    assert!(
        error.message.contains("same-priority register address conflict:\n  CONFLICT.A.ShadowRegs\n  CONFLICT.B.ShadowRegs\n  address=256"),
        "{}",
        error.message
    );

    // A reserve is terminal. At the priority of the register it covers it
    // conflicts with it; only a higher-priority reserve shadows it.
    let shadow = |reserve: i32| {
        let mut map = RegisterMap::<()>::new(0x400, "SHADOW").unwrap();
        let regs = ShadowRegs::new(&mut map, None).unwrap();
        let inner = view("S", 0x400).map_entity(&regs, 0, 0).reserve(0x100, 0x100, reserve);
        map.apply_layout(&address_space("SHADOW").map(&inner, 0, 0))?;
        map.finish()?;
        Ok::<_, Error>((map, regs))
    };
    let error = shadow(0).err().expect("an equal-priority reserve conflicts with the register");
    assert_eq!((error.kind, error.result), (ErrorKind::Configuration, RegMemTxResult::DeviceError));
    assert!(
        error.message.contains("same-priority entity/reserved mapping conflict:\n  SHADOW.S.RESERVED\n  SHADOW.S.ShadowRegs"),
        "{}",
        error.message
    );
    let (map, regs) = shadow(10).unwrap();
    assert!(map.write(0x200, 0x55).success());
    assert_eq!(regs.visible.read(), 0x55);
    assert!(!map.try_read_sized(0x100, 4).success());
    assert!(!map.write(0x100, 1).success());
    assert_eq!(regs.hidden.read(), 0);
    assert_eq!(map.layout_warnings().len(), 1);
    assert_eq!(map.layout_warnings()[0].message, "register bytes are shadowed by a reserved view");
}

#[test]
fn a_reserve_conflicts_with_every_register_it_covers_at_its_own_priority() {
    // The higher view shadows the register below it, but the reserve still
    // shares its bytes with a mount of its own priority.
    let mut map = RegisterMap::<()>::new(0x400, "PRIO_RESERVE").unwrap();
    let low = ShadowRegs::new(&mut map, None).unwrap();
    let high = ShadowRegs::new(&mut map, Some(1)).unwrap();
    let layout = |reserve: i32| {
        address_space("PRIO_RESERVE")
            .map(&view("LOW", 0x400).map_entity(&low, 0, 0), 0, 0)
            .map(&view("HIGH", 0x400).map_entity(&high, 0, 0), 0, 5)
            .map(&view("RES", 0x100).reserve(0, 0x100, reserve), 0x100, reserve)
    };
    let error = map.apply_layout(&layout(0)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Configuration);
    assert!(error.message.contains("same-priority entity/reserved mapping conflict"), "{}", error.message);
    // Above every register it covers, the same reserve only shadows.
    map.apply_layout(&layout(10)).unwrap();
    map.finish().unwrap();
    assert!(!map.try_read_sized(0x100, 4).success());
    assert!(map.write(0x200, 7).success());
    assert_eq!((high.visible.read(), high.hidden.read(), low.hidden.read(), low.visible.read()), (7, 0, 0, 0));
}
