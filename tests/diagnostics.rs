//! Diagnostics (C++ `tests/diagnostics.cpp`, `tests/layout_report.cpp`):
//! layout reports, side-effect-free address explanations, register dumps and
//! their hlog output.

use std::cell::Cell;
use std::rc::Rc;

use register_framework::hlog::{self, LogLevel};
use register_framework::{
    address_space, at, entity, map_index, reg_access_fields, reg_device, reg_dump, reg_entity, repeat, space, view,
    Access, EntityBundle, EntityBundleInfo, EntityRef, IdentityRemapMode, IdentityResolveRequest, LayoutDetail,
    RegAccessInfo, RegData, RegDesc, RegDump, RegDumpField, RegDumpFields, RegMemTxResult, RegScope,
    RegTransactionKind, RegView, RegisterBank, RegisterMap, RegisterRaw, RegisterValue, ResetScope, ResetScopeKind,
    TransactionPolicy, TypedRegAccessInfo, WideValue,
};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

fn occurrences(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

// ---------------------------------------------------------------------------
// Reports never run device code
// ---------------------------------------------------------------------------

reg_access_fields! {
    pub LOGICAL: FieldKey<LogicalTag, u32> = "logical";
    pub PHYSICAL: FieldKey<PhysicalTag, u32> = "physical";
}

struct LintRegs<Ctx: 'static = ()> {
    pub item: RegView<u32, Ctx, 1>,
    pub command: RegView<u32, Ctx>,
}

impl<Ctx: 'static> EntityBundle for LintRegs<Ctx> {
    fn bundle(&self) -> EntityBundleInfo {
        EntityBundleInfo {
            base: 0,
            name: "EXPLAIN.REGS".to_owned(),
            registers: vec![EntityRef::new(&self.item), EntityRef::new(&self.command)],
        }
    }
}

#[test]
fn lint_and_explain_are_side_effect_free() {
    let calls = Rc::new(Cell::new(0usize));
    let counted = |calls: &Rc<Cell<usize>>| {
        let calls = Rc::clone(calls);
        move |_: &mut (), _: &RegAccessInfo| {
            calls.set(calls.get() + 1);
            Ok(0)
        }
    };
    let mut map: RegisterMap = RegisterMap::new(0x400, "EXPLAIN").unwrap();
    let regs = LintRegs {
        item: map
            .create_reg(RegDesc::new("ITEM", 0, 32).array(&[2], &[4]), None)
            .unwrap(),
        command: map.create_reg(RegDesc::new("COMMAND", 0x40, 32), None).unwrap(),
    };
    map.access_group("POOL")
        .unwrap()
        .member(&regs.item)
        .coordinate(LOGICAL, 0)
        .derive(
            map_index::<_, ()>(PHYSICAL)
                .from(LOGICAL)
                .when_identity_domain(7)
                .using(counted(&calls))
                .otherwise_passthrough(),
        )
        .install()
        .unwrap();
    // A rule on a domain no window declares always falls back.
    let warnings = map.layout_warnings();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].code, "REGFW_MISSING_IDENTITY_DOMAIN");
    assert_eq!(warnings[0].subject, "POOL");
    assert!(map.describe_layout(LayoutDetail::Summary).contains("LAYOUT WARNINGS"));

    let inner = view("INNER", 8)
        .map_register(&regs.item, 0, 0)
        .identity(7, IdentityRemapMode::IdentityOnly);
    map.apply_layout(
        &address_space("IO")
            .map(&view("OUTER", 8).map(&inner, 0, 0), 0x200, 0)
            .map(&view("CMD", 4).map_register(&regs.command, 0, 0), 0x300, 0),
    )
    .unwrap();
    let identity_calls = Rc::clone(&calls);
    map.set_identity_resolver(move |_: &mut (), request: &IdentityResolveRequest| {
        identity_calls.set(identity_calls.get() + 1);
        Ok(request.request_id)
    })
    .unwrap();
    let write_calls = Rc::clone(&calls);
    regs.command
        .on_write(move |_: &mut (), _: u32, _: &TypedRegAccessInfo<'_, 0>| {
            write_calls.set(write_calls.get() + 1);
        });
    map.finish().unwrap();
    assert!(map.layout_warnings().is_empty());

    let before = (regs.item.at(0).read(), regs.command.read());
    let text = map.explain_address(0x200);
    for needle in ["OUTER", "INNER", "IDENTITY", "POOL", "ITEM", "resolved_id=?"] {
        assert!(text.contains(needle), "{needle} missing from:\n{text}");
    }
    assert!(map.explain_address(0x300).contains("COMMAND"));
    assert!(map.explain_address(0x380).contains("unmapped"));
    assert!(map.explain_address(1).contains("unaligned"));
    assert_eq!(calls.get(), 0);
    assert_eq!((regs.item.at(0).read(), regs.command.read()), before);

    // A pending wide read snapshot survives inspection.
    let mut wide_map: RegisterMap = RegisterMap::new(0x100, "WIDE").unwrap();
    let wide: RegView<WideValue<128>> = wide_map
        .create_reg(
            RegDesc::new("SNAPSHOT", 0, 128).transaction(TransactionPolicy::LOW_TO_HIGH),
            None,
        )
        .unwrap();
    let wide_calls = Rc::clone(&calls);
    wide.on_read(move |_: &mut (), _: WideValue<128>, _: &TypedRegAccessInfo<'_, 0>| {
        wide_calls.set(wide_calls.get() + 1);
        let mut value = WideValue::<128>::ZERO;
        value.0[1] = 42 << 32;
        Some(value)
    });
    wide_map.finish().unwrap();
    assert_eq!(wide_map.read_sized(0, 4), 0);
    assert_eq!(calls.get(), 1);
    let _ = wide_map.explain_address(12);
    assert_eq!(wide_map.read_sized(12, 4), 42);
    assert_eq!(calls.get(), 1);
    assert!(wide_map
        .explain_address(8)
        .contains("TRANSACTION first beat byte_offset=0 size=4"));

    // Bank redirection stays symbolic unless the caller supplies an identity.
    let redirect_calls = Rc::clone(&calls);
    let mut redirected: RegisterBank<RedirectLayout> = RegisterBank::build(space(), RedirectLayout::create).unwrap();
    redirected
        .map_mut()
        .set_identity_resolver(move |_: &mut (), _: &IdentityResolveRequest| {
            redirect_calls.set(redirect_calls.get() + 1);
            Ok(1)
        })
        .unwrap();
    redirected.finish().unwrap();
    assert!(redirected.map().explain_address(0).contains("resolved_id=?"));
    assert!(redirected
        .map()
        .explain_access(0, 4, RegTransactionKind::Read, Some(1))
        .contains("VF[1]"));
    assert!(redirected
        .map()
        .explain_access(0, 4, RegTransactionKind::Read, Some(2))
        .contains("out of range"));
    assert_eq!(calls.get(), 1);
    assert_eq!(
        (redirected.regs().vf[0].ITEM.read(), redirected.regs().vf[1].ITEM.read()),
        (0, 0)
    );
}

reg_entity! {
    pub struct LeafRegs<Ctx: 'static = ()> {
        pub ITEM: u32 = at(0);
    }
}

reg_device! {
    pub struct RedirectLayout<Ctx: 'static = ()> {
        repeat_entities {
            pub vf: [LeafRegs<Ctx>; 2] = entity();
        }
        layout |dev| {
            address_space("REDIRECT")
                .map_repeat("VF", 0, repeat(2).stride(0x100), |i| {
                    view("VF", 0x100).identity(3, IdentityRemapMode::RedirectBank).map_entity(&dev.vf[i], 0, 0)
                }, 0)
        }
    }
}

// ---------------------------------------------------------------------------
// Layout reports
// ---------------------------------------------------------------------------

const VF_DOMAIN: u32 = 1;

reg_access_fields! {
    pub VF_ROUTE: FieldKey<VfRouteTag, u32> = "vf_route";
    pub LOGICAL_POOL: FieldKey<LogicalPoolTag, u32> = "logical_pool";
    pub PHYSICAL_POOL: FieldKey<PhysicalPoolTag, u32> = "physical_pool";
}

reg_entity! {
    pub struct ModuleRegs<Ctx: 'static = ()> {
        pub DEVICE_ID: u32 = at(0x00).reset(0x6188).access(Access::Ro);
        pub STATUS: u32 = at(0x08);
        pub TIMESTAMP: u64 = at(0x20).access(Access::Ro).transaction(TransactionPolicy::LOW_TO_HIGH);
        pub STATS: u32 = at(0x80).array(&[4], &[4]);
    }
}

reg_entity! {
    pub struct PfRegs<Ctx: 'static = ()> {
        pub CONTROL: u32 = at(0x00);
        pub CPU_SHARED: u32 = at(0x40);
        pub GROUP_SHARED: u32 = at(0x80);
        pub DESC_BASE: u64 = at(0xc0);
    }
}

reg_entity! {
    pub struct VfRegs<Ctx: 'static = ()> {
        pub CONTROL: u32 = at(0x00);
        pub STATUS: u32 = at(0x08).access(Access::Ro);
        pub QUEUE: u32 = at(0x100).array(&[2, 4], &[0x20, 4]);

        groups {
            /// The logical pool selects the physical queue of a VF.
            pub POOLS: AccessGroup = {
                members: [QUEUE],
                coordinates: [dim(LOGICAL_POOL, 1)],
                derive: [map_index(LOGICAL_POOL, PHYSICAL_POOL).when_identity_domain(VF_DOMAIN)
                             .using_resolver(PHYSICAL_POOL).otherwise(LOGICAL_POOL)],
            };
        }
    }
}

reg_entity! {
    pub struct CommandRegs<Ctx: 'static = ()> {
        pub DOORBELL: u32 = at(0x10).access(Access::WriteOnly);
    }
}

/// The device of `examples/pf_vf.cpp`: one PF, eight VFs, shared PF storage
/// inside every VF window and two entrances per VF.
pub mod device {
    use super::*;

    pub const VF_COUNT: usize = 8;
    pub const SPACE_SIZE: u64 = 32 * MIB;
    pub const HEAD_SIZE: u64 = 128 * KIB;
    pub const BUSINESS_SIZE: u64 = 896 * KIB;

    reg_device! {
        pub struct DeviceRegs<Ctx: 'static = ()> {
            entities {
                pub module: ModuleRegs<Ctx> = entity().reset_scope(ResetScope::PF);
                pub pf: PfRegs<Ctx> = entity().reset_scope(ResetScope::PF);
            }
            repeat_entities {
                pub vf: [VfRegs<Ctx>; 8] = entity().reset_per_instance(ResetScopeKind::Vf);
            }
            entities {
                pub pf_commands: CommandRegs<Ctx> = entity().reset_scope(ResetScope::PF);
            }
            repeat_entities {
                pub vf_commands: [CommandRegs<Ctx>; 8] = entity().reset_per_instance(ResetScopeKind::Vf);
            }
            layout |dev| {
                let module_view = view("MODULE", HEAD_SIZE).map_entity(&dev.module, 0, 0);
                let business = |pf: &PfRegs<Ctx>, vf: &VfRegs<Ctx>| {
                    view("BUSINESS", BUSINESS_SIZE)
                        .map_entity(vf, 0, 0)
                        .map_register(&pf.CPU_SHARED, 0x40, 10)
                        .map_register(&pf.GROUP_SHARED, 0x80, 10)
                };
                let pf_view = view("PF", 16 * MIB)
                    .map(&module_view, 0, 0)
                    .map(&view("PF_BUSINESS", BUSINESS_SIZE).map_entity(&dev.pf, 0, 0), HEAD_SIZE, 0)
                    .map(&view("PF_COMMAND", MIB).map_entity(&dev.pf_commands, 0, 0), MIB, 0)
                    .reserve(10 * MIB, 6 * MIB, 0);
                let slot = |index: usize| {
                    view("SLOT", MIB)
                        .identity(VF_DOMAIN, IdentityRemapMode::RedirectBank)
                        .using_resolver(VF_ROUTE)
                        .reserve(0, HEAD_SIZE, 0)
                        .map(&business(&dev.pf, &dev.vf[index]).vf_to_pf(), HEAD_SIZE, 0)
                };
                let window = |index: usize| {
                    view("VF_WINDOW", 2 * MIB)
                        .identity(VF_DOMAIN, IdentityRemapMode::RedirectBank)
                        .using_resolver(VF_ROUTE)
                        .map(&module_view.clone().read_only_ignore_writes().vf_to_pf(), 0, 0)
                        .map(&business(&dev.pf, &dev.vf[index]).vf_to_pf(), HEAD_SIZE, 0)
                        .map(&view("VF_COMMAND", MIB).map_entity(&dev.vf_commands[index], 0, 0).vf_to_pf(), MIB, 0)
                };
                address_space("POE")
                    .map(&pf_view, 0, 0)
                    .map_repeat("PF_TO_VF", 2 * MIB, repeat(VF_COUNT as u64).stride(MIB), slot, 0)
                    .map_repeat("VF", 16 * MIB, repeat(VF_COUNT as u64).stride(2 * MIB), window, 0)
            }
        }
    }
}
use device::DeviceRegs;

#[test]
fn pf_vf_report_folds_repeats_and_names_targets() {
    let calls = Rc::new(Cell::new(0usize));
    let route = Rc::clone(&calls);
    let pool = Rc::clone(&calls);
    let mut bank: RegisterBank<DeviceRegs> = RegisterBank::build(space().name("POE"), |map| {
        let regs = DeviceRegs::<()>::create(map)?;
        map.bind_window_resolver(VF_ROUTE, move |_: &mut (), request: &IdentityResolveRequest| {
            route.set(route.get() + 1);
            Ok(request.request_id)
        })?;
        map.bind_index_resolver(PHYSICAL_POOL, move |_: &mut (), _: u32, logical: u32| {
            pool.set(pool.get() + 1);
            Ok(logical)
        })?;
        Ok(regs)
    })
    .unwrap();
    bank.finish().unwrap();

    let summary = bank.map().describe_layout(LayoutDetail::Summary);
    assert!(summary.contains("BUNDLE / ADDRESS LAYOUT"));
    assert!(!summary.contains("VISIBLE REGISTER MAP"));
    assert!(!summary.contains("QUEUE") && !summary.contains("TIMESTAMP"));
    assert!(!summary.contains("ENTITY;"));
    assert_eq!(occurrences(&summary, "VIEW → entity: POE.module;"), 2);
    assert_eq!(occurrences(&summary, "VIEW → entity: POE.pf.CPU_SHARED;"), 2);
    assert_eq!(occurrences(&summary, "VIEW → entity: POE.pf.GROUP_SHARED;"), 2);
    assert!(summary.contains("VIEW → entity: POE.vf[0]; priority=0; reset=VF"));
    assert!(summary.contains("RESERVED; priority=0"));
    assert!(summary.contains("Ranges are mapping bounds"));
    assert!(!summary.contains("VF_WINDOW[1]"));

    let report = bank.map().describe_layout(LayoutDetail::Full);
    assert!(report.contains("VISIBLE REGISTER MAP (compact arrays)"));
    assert!(report.contains("dims=[2,4]") && report.contains("strides=[0x20,0x4]"));
    assert!(report.contains("elements=8/8; linear={0..7}; visible words=8"));
    assert!(!report.contains("QUEUE[1][2]") && !report.contains("VF_WINDOW[1]"));
    assert!(report.contains("i=0..7") && report.contains("W:ignore"));
    assert_eq!(calls.get(), 0);
    assert_eq!(bank.map().describe_layout(LayoutDetail::Full), report);
}

#[test]
fn repeated_reserves_and_unequal_overlays_report_their_families() {
    // A repeated family of reserves has one row with a symbolic index.
    let mut map: RegisterMap = RegisterMap::new(0x400, "RESERVED").unwrap();
    map.apply_layout(&address_space("IO").map_repeat(
        "HEADS",
        0,
        repeat(4).stride(0x100),
        |_| view("HEAD", 0x20).reserve(0, 0x20, 0),
        0,
    ))
    .unwrap();
    map.finish().unwrap();
    let report = map.describe_layout(LayoutDetail::Summary);
    assert!(
        report.contains("IO.HEADS.HEAD[i]") && report.contains("i=0..3"),
        "{report}"
    );
    assert!(!report.contains("HEAD[1]"));
    assert_eq!(map.try_read_sized(0x300, 4).result, RegMemTxResult::DecodeError);

    // An overlay on one instance keeps every instance explicit.
    let mut map: RegisterMap = RegisterMap::new(0x1000, "UNEQUAL").unwrap();
    let regs = UnequalLayout::<()>::build(&mut map, RegScope::root()).unwrap();
    map.apply_layout(&UnequalLayout::layout(&regs)).unwrap();
    map.finish().unwrap();
    let full = map.describe_layout(LayoutDetail::Full);
    let visible = &full[full.find("VISIBLE REGISTER MAP").unwrap()..];
    assert!(
        visible.contains("INSTANCE[0]") && visible.contains("INSTANCE[2]"),
        "{visible}"
    );
    assert!(!visible.contains("INSTANCE[i]"));
    assert!(visible.contains("OVERRIDE"));
}

reg_device! {
    pub struct UnequalLayout<Ctx: 'static = ()> {
        repeat_entities {
            pub vf: [LeafRegs<Ctx>; 3] = entity();
        }
        entities {
            pub shared: LeafRegs<Ctx> = entity();
        }
        layout |dev| {
            address_space("UNEQUAL")
                .map_repeat("VF", 0, repeat(3).stride(0x100), |index| {
                    view("INSTANCE", 0x100).map_entity(&dev.vf[index], 0, 0)
                }, 0)
                .map(&view("OVERRIDE", 4).map_entity(&dev.shared, 0, 0), 0x100, 10)
        }
    }
}

reg_entity! {
    pub struct PartialRegs<Ctx: 'static = ()> {
        pub VALUES: u32 = at(0x00).array(&[16], &[4]);
    }
}

reg_device! {
    pub struct PartialViews<Ctx: 'static = ()> {
        entities {
            pub regs: PartialRegs<Ctx> = entity();
        }
        layout |dev| {
            address_space("IO")
                .map(&view("whole", 0x40).map_entity(&dev.regs, 0, 0), 0x400, 0)
                .map(&view("middle", 0x10).map_register(&dev.regs.VALUES.subspan(4, Some(4)), 0, 0), 0x500, 0)
                .map(&view("readonly", 0x40).map_entity(&dev.regs, 0, 0).read_only_ignore_writes(), 0x600, 0)
        }
    }
}

#[test]
fn partial_views_report_their_selection_and_policy() {
    let calls = Rc::new(Cell::new(0usize));
    let mut bank: RegisterBank<PartialViews> =
        RegisterBank::build(space().name("PARTIAL"), PartialViews::<()>::create).unwrap();
    let counted = Rc::clone(&calls);
    bank.regs()
        .regs
        .VALUES
        .on_read(move |_: &mut (), value: u32, _: &TypedRegAccessInfo<'_, 1>| {
            counted.set(counted.get() + 1);
            Some(value)
        });
    bank.finish().unwrap();
    let report = bank.map().describe_layout(LayoutDetail::Full);
    assert!(report.contains("VISIBLE REGISTER MAP") && report.contains("middle") && report.contains("W:ignore"));
    assert!(report.contains("elements=4/16; linear={4..7}"), "{report}");
    assert!(report.contains("elements=16/16; linear={0..15}"));
    assert_eq!((calls.get(), bank.regs().regs.VALUES.at(0).read()), (0, 0));
    assert_eq!(bank.map().write(0x500, 7).result, RegMemTxResult::Ok);
    assert_eq!(bank.regs().regs.VALUES.at(4).read(), 7);
    assert_eq!(bank.map().write(0x610, 9).result, RegMemTxResult::Ignored);
    assert_eq!(bank.regs().regs.VALUES.at(4).read(), 7);
}

reg_entity! {
    pub struct SortRegs<Ctx: 'static = ()> {
        pub Z_FIRST: u32 = at(0x00);
        pub A_LAST: u32 = at(0x10);
        pub M_ARRAY: u32 = at(0x40).array(&[2, 2], &[0x20, 4]);
        pub B_MIDDLE: u32 = at(0x50);
    }
}

reg_entity! {
    pub struct SortCover<Ctx: 'static = ()> {
        pub VALUE: u64 = at(0x00);
    }
}

reg_device! {
    pub struct SortLayout<Ctx: 'static = ()> {
        entities {
            pub regs: SortRegs<Ctx> = entity();
            pub cover: SortCover<Ctx> = entity();
        }
        layout |dev| {
            let registers = view("V", 0x100).map_entity(&dev.regs, 0, 0);
            address_space("SORT")
                .map(&view("A_HIGH", 0x100).map(&registers, 0, 0), 0xff71_f000_0000, 0)
                .map(&view("Z_LOW", 0x100).map(&registers, 0, 0), 0xc1_0000_0000, 0)
                .map(&view("OVERRIDE", 8).map_entity(&dev.cover, 0, 0), 0xc1_0000_0040, 10)
        }
    }
}

#[test]
fn visible_rows_use_numeric_addresses() {
    // The overlay wins by priority, so this layout follows the dynamic rules.
    let mut map: RegisterMap = RegisterMap::new(u64::MAX & !3, "SORT").unwrap();
    let regs = SortLayout::<()>::build(&mut map, RegScope::root()).unwrap();
    map.apply_layout(&SortLayout::layout(&regs)).unwrap();
    map.finish().unwrap();
    let full = map.describe_layout(LayoutDetail::Full);
    let visible = &full[full.find("VISIBLE REGISTER MAP").unwrap()..];
    let rows: Vec<&str> = visible.lines().filter(|line| line.starts_with("│ SORT.")).collect();
    assert_eq!(rows.len(), 9, "{visible}");
    for (index, row) in rows.iter().enumerate() {
        let entrance = if index == 2 {
            "OVERRIDE"
        } else if index < 5 {
            "Z_LOW"
        } else {
            "A_HIGH"
        };
        assert!(row.contains(entrance), "{row}");
    }
    for (index, name) in [
        (0, "Z_FIRST"),
        (1, "A_LAST"),
        (3, "B_MIDDLE"),
        (4, "M_ARRAY"),
        (6, "A_LAST"),
        (7, "M_ARRAY"),
        (8, "B_MIDDLE"),
    ] {
        assert!(rows[index].contains(name), "{} lacks {name}", rows[index]);
    }
    assert!(rows[4].contains("linear={2..3}") && rows[4].contains("dims=[2,2]"));
}

reg_entity! {
    pub struct LargeRegs<Ctx: 'static = ()> {
        pub MATRIX: u32 = at(0x100).array(&[32, 64], &[0x200, 4]);
        pub PACKETS: WideValue<512> = at(0x8000).array(&[8, 16], &[0x400, 0x40]);
    }
}

reg_device! {
    pub struct Large<Ctx: 'static = ()> {
        repeat_entities {
            pub vf: [LargeRegs<Ctx>; 4] = entity();
        }
        layout |dev| {
            let entrance = |index: usize| view("VF", 0x10000).map_entity(&dev.vf[index], 0, 0);
            address_space("LARGE")
                .map_repeat("A", 0xff71_f000_0000, repeat(4).stride(0x10000), entrance, 0)
                .map_repeat("B", 0xc1_0000_0000, repeat(4).stride(0x10000), entrance, 0)
        }
    }
}

fn log_text() -> String {
    hlog::flush_all();
    std::fs::read_to_string(hlog::current_log_file().unwrap().expect("hlog writes a file")).unwrap()
}

#[test]
fn large_layout_stays_compact_and_finish_logs_by_level() {
    let debug = hlog::create_module_logger("layout-debug-only", LogLevel::Debug).unwrap();
    let trace = hlog::create_module_logger("layout-trace-full", LogLevel::Trace).unwrap();
    let mut summary_logger: RegisterBank<Large> =
        RegisterBank::build(space().name("LARGE"), Large::<()>::create).unwrap();
    summary_logger.map_mut().set_logger(&debug);
    summary_logger.finish().unwrap();
    let mut full_logger: RegisterBank<Large> = RegisterBank::build(space().name("LARGE"), Large::<()>::create).unwrap();
    full_logger.map_mut().set_logger(&trace);
    full_logger.finish().unwrap();

    let summary = summary_logger.map().describe_layout(LayoutDetail::Summary);
    let full = summary_logger.map().describe_layout(LayoutDetail::Full);
    assert!(!summary.contains("MATRIX") && !summary.contains("PACKETS"));
    assert!(!summary.contains("VF[1]"));
    assert!(summary.contains("VIEW → entity: LARGE.vf[0]"));
    assert_eq!(occurrences(&full, "dims=[32,64]"), 2);
    assert_eq!(occurrences(&full, "dims=[8,16]"), 2);
    assert!(full.contains("strides=[0x200,0x4]"));
    assert!(full.contains("elements=2048/2048; linear={0..2047}; visible words=2048"));
    assert!(full.contains("x0*0x00000200 + x1*0x00000004 + i*0x00010000"));
    assert!(!full.contains("MATRIX[0][0]") && !full.contains("PACKETS[7][15]"));
    assert!(
        full.len() < 24_000 && summary.len() < 12_000,
        "{} {}",
        full.len(),
        summary.len()
    );

    let mut saw_debug = false;
    let mut saw_trace = false;
    let log = log_text();
    for line in log
        .lines()
        .filter(|line| line.contains("layout-debug-only") || line.contains("layout-trace-full"))
    {
        let registers = line.contains("MATRIX") || line.contains("PACKETS");
        if line.contains("layout-debug-only") {
            // A `Debug` logger gets the summary only.
            assert!(!registers && line.contains("[debug]"), "{line}");
            saw_debug |= line.contains("BUNDLE / ADDRESS LAYOUT");
        }
        if line.contains("layout-trace-full") && registers {
            assert!(line.contains("[trace]"), "{line}");
            saw_trace = true;
        }
    }
    assert!(saw_debug && saw_trace, "debug={saw_debug} trace={saw_trace}");
}

// ---------------------------------------------------------------------------
// Register dumps
// ---------------------------------------------------------------------------

/// A value whose dump lists its fields.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Config(u32);

#[derive(Clone, Copy)]
struct ConfigRaw(u32);

impl RegisterRaw for ConfigRaw {
    const BITS: usize = 32;
    fn from_reg_data(value: RegData) -> Self {
        Self(value as u32)
    }
    fn into_reg_data(self) -> RegData {
        u64::from(self.0)
    }
}

impl RegisterValue for Config {
    type Raw = ConfigRaw;
    const BITS: usize = 32;
    fn from_raw(raw: ConfigRaw) -> Self {
        Self(raw.0)
    }
    fn into_raw(self) -> ConfigRaw {
        ConfigRaw(self.0)
    }
}

impl RegDumpFields for Config {
    fn reg_dump_fields(self) -> Vec<RegDumpField> {
        vec![
            RegDumpField::unsigned("mode", u64::from(self.0 & 7), 3),
            RegDumpField::boolean("enable", self.0 & 8 != 0),
            RegDumpField::debug("text", "n/a"),
        ]
    }
}

#[test]
fn reg_dump_formats_scalars_arrays_bitfields_and_wide_values() {
    let mut map: RegisterMap = RegisterMap::new(0x1000, "D").unwrap();
    let status: RegView<u32, (), 1> = map
        .create_reg(RegDesc::new("STATUS", 0, 32).array(&[2], &[4]), None)
        .unwrap();
    let config: RegView<Config> = map.create_reg(RegDesc::new("CONFIG", 0x10, 32), None).unwrap();
    let wide: RegView<WideValue<128>> = map.create_reg(RegDesc::new("WIDE128", 0x20, 128), None).unwrap();
    let byte: RegView<u8> = map.create_reg(RegDesc::new("BYTE", 0x30, 8), None).unwrap();
    map.finish().unwrap();
    status.at(1).write(7);
    config.write(Config(0xd));
    let mut value = WideValue::<128>::ZERO;
    value.0[0] = 0x0123_4567_89ab_cdef;
    value.0[1] = 0x0000_0000_00fe_dcba;
    wide.write(value);
    byte.write(0x5a);

    assert_eq!(RegDump::new().to_string(), "  <no registers>");
    assert_eq!(
        reg_dump!(&status.at(0), &status.at(1)).to_string(),
        "  D.STATUS[0] = 0x00000000\n  D.STATUS[1] = 0x00000007\n"
    );
    assert_eq!(
        reg_dump!(&config).to_string(),
        "  D.CONFIG = 0x0000000d {mode=0x5, enable=1, text=n/a}\n"
    );
    assert_eq!(
        reg_dump!(&wide).to_string(),
        "  D.WIDE128 = 0x0000000000fedcba0123456789abcdef\n"
    );
    assert_eq!(reg_dump!(&byte).to_string(), "  D.BYTE = 0x5a\n");
    let all = RegDump::new().with_all(&status).with_range(&status, 1..2);
    assert_eq!(all.len(), 3);
    assert_eq!(all.entries()[0].raw, 0);
    assert_eq!(all.entries()[2].name, "D.STATUS[1]");
    assert_eq!(RegDumpField::unsigned("two", 2, 8).value.to_string(), "0x2");
    assert_eq!(RegDumpField::boolean("flag", false).value.to_string(), "0");
}

#[test]
fn dumps_and_hexdumps_reach_the_hlog_file() {
    let logger = hlog::create_module_logger("dump-and-hexdump", LogLevel::Info).unwrap();
    let mut map: RegisterMap = RegisterMap::new(0x100, "D").unwrap();
    let control: RegView<u32> = map.create_reg(RegDesc::new("CTRL", 0, 32), None).unwrap();
    map.set_logger(&logger);
    map.finish().unwrap();
    control.write(0x201);
    map.log_dump(LogLevel::Info, &reg_dump!(&control));
    let words = [0x1122_3344u32, 0x5566_7788, 0x99aa_bbcc];
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    map.log_hexdump(LogLevel::Info, "CTRL words", &bytes);
    let text = log_text();
    let own: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("D.CTRL") || line.contains("CTRL words") || line.contains("11223344"))
        .collect();
    assert!(own.iter().any(|line| line.contains("D.CTRL = 0x00000201")), "{text}");
    assert!(own.iter().any(|line| line.contains("CTRL words")), "{text}");
    assert!(own.iter().any(|line| line.contains("11223344")), "{text}");
    eprintln!("{}", own.join("\n"));
}
