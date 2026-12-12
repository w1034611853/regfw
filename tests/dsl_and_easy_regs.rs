//! The declaration macros as a device crate uses them: `reg_entity!`,
//! `reg_device!`, `#[easy_regs]`, `#[register_error]` and a dump table, with
//! repeat entities, access groups, wide registers and snapshots.

use bilge::prelude::*;
use register_framework::snafu::prelude::*;
use register_framework::{
    address_space, at, easy_regs, entity, reg_access_fields, reg_device, reg_dump, reg_entity, register_error, repeat,
    space, view, Access, Error, LayoutDetail, RegDump, RegDumpFieldDesc, RegDumpFieldTable, RegMemTxResult,
    RegisterBank, RegisterValue, ResetRequest, ResetScope, ResetScopeKind, SnapshotKind, TransactionPolicy, WideValue,
};

// ---------------------------------------------------------------------------
// Bitfield registers
// ---------------------------------------------------------------------------

#[easy_regs]
pub mod bitfields {
    use bilge::prelude::*;

    /// Command register.
    #[bitsize(32)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Control {
        pub enable: bool,
        pub queue: u4,
        pub level: u5,
        padding: u22,
    }

    /// Status register; `internal` is a field no accessor reaches.
    #[bitsize(16)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Status {
        pub busy: bool,
        pub done: bool,
        #[easy(skip)]
        pub internal: u8,
        reserved: u6,
    }
}

/// The `framework` option names the crate the generated code refers to.
#[easy_regs(framework = register_framework)]
pub mod other_bitfields {
    use bilge::prelude::*;

    /// Reset reason.
    #[bitsize(8)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Reason {
        pub power_on: bool,
        pub watchdog: bool,
        reserved: u6,
    }
}

/// Link status, described for dumps by a table instead of accessors.
#[bitsize(32)]
#[derive(Clone, Copy, DebugBits, FromBits)]
pub struct Link {
    pub speed: u3,
    pub lanes: u3,
    pub up: bool,
    padding: u25,
}

fn speed_text(raw: u64) -> String {
    format!("{}Gb/s", [1, 5, 10, 25, 40, 50, 100, 200][(raw & 7) as usize])
}

impl RegDumpFieldTable for Link {
    const FIELDS: &'static [RegDumpFieldDesc] = &[
        RegDumpFieldDesc::with_debug("speed", 0, 3, speed_text),
        RegDumpFieldDesc::new("lanes", 3, 3),
        RegDumpFieldDesc::new("up", 6, 1),
    ];
}

/// A 128-bit serial number: 96 bits of serial and 32 of bank. It is a
/// register value that bilge does not generate.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Serial(WideValue<128>);

impl RegisterValue for Serial {
    type Raw = WideValue<128>;
    const BITS: usize = 128;

    fn from_raw(raw: Self::Raw) -> Self {
        Self(raw)
    }

    fn into_raw(self) -> Self::Raw {
        self.0
    }
}

impl RegDumpFieldTable for Serial {
    const FIELDS: &'static [RegDumpFieldDesc] = &[
        RegDumpFieldDesc::new("serial", 0, 96),
        RegDumpFieldDesc::new("bank", 96, 32),
    ];
}

// ---------------------------------------------------------------------------
// The device
// ---------------------------------------------------------------------------

reg_access_fields! {
    /// Queue the access selects.
    pub QUEUE: FieldKey<QueueTag, u32> = "queue";
    /// Queue the resolver selected.
    pub ROUTED: FieldKey<RoutedTag, u32> = "routed";
    /// Key of the routing resolver.
    pub ROUTE: FieldKey<RouteTag, u32> = "route";
}

reg_entity! {
    /// Registers of one port.
    pub struct PortRegs<Ctx: 'static = ()> {
        pub control: bitfields::Control = at(0x00);
        pub status: bitfields::Status = at(0x04);
        pub link: Link = at(0x08);
        /// Read from the low beat to the high one.
        pub fingerprint: WideValue<256> = at(0x10).transaction(TransactionPolicy::LOW_TO_HIGH);
        pub counters: u32 = at(0x40).array(&[4], &[4]);
        pub serial: Serial = at(0x60);
        pub scratch: u32 = at(0x80).snapshot(SnapshotKind::Transient);
        pub temperature: u32 = at(0x84).access(Access::Ro).snapshot(SnapshotKind::Derived);
        pub reason: other_bitfields::Reason = at(0x88);

        groups {
            /// The logical queue selects the counter of the physical queue.
            pub QUEUES: AccessGroup = {
                members: [counters],
                coordinates: [dim(QUEUE, 0)],
                derive: [map_index(QUEUE, ROUTED).using_resolver(ROUTE).otherwise_passthrough()],
            };
        }
    }
}

reg_device! {
    /// One physical port and four virtual ports, each in a window of its own.
    pub struct SwitchRegs<Ctx: 'static = ()> {
        entities {
            pub pf: PortRegs<Ctx> = entity().reset_scope(ResetScope::PF);
        }
        repeat_entities {
            pub vf: [PortRegs<Ctx>; 4] = entity().reset_per_instance(ResetScopeKind::Vf);
        }
        layout |dev| {
            let port = |index: usize| view("PORT", 0x100).map_entity(&dev.vf[index], 0, 0);
            address_space("SWITCH")
                .map(&view("PORT", 0x100).map_entity(&dev.pf, 0, 0), 0, 0)
                .map_repeat("VF", 0x1000, repeat(4).stride(0x100), port, 0)
        }
    }
}

use bitfields::{ControlEasyRegExt, StatusEasyRegExt};
use other_bitfields::ReasonEasyRegExt;

/// Context of the device: the routing resolver answers `shift` queues up.
#[derive(Default)]
struct Route {
    shift: u32,
    calls: u32,
}

type Bank = RegisterBank<SwitchRegs<Route>, Route>;

const PORTS: usize = 9;

fn device() -> Result<Bank, Error> {
    let mut bank: Bank = RegisterBank::build(space().name("SWITCH"), SwitchRegs::<Route>::create)?;
    bank.map_mut()
        .bind_index_resolver(ROUTE, |route: &mut Route, _: u32, logical: u32| {
            route.calls += 1;
            Ok((logical + route.shift) % 4)
        })?;
    bank.finish()?;
    Ok(bank)
}

const VF: u64 = 0x1000;
const STRIDE: u64 = 0x100;

#[test]
fn easy_regs_accessors_store_through_the_view() {
    let bank = device().unwrap();
    let control = bank.regs().pf.control;
    control.set_enable(true).set_queue(u4::new(15)).set_level(u5::new(3));
    assert!((control.enable(), control.queue(), control.level()) == (true, u4::new(15), u5::new(3)));
    // Unsigned fields wrap at their width.
    control.queue_inc();
    assert_eq!((control.queue(), control.raw()), (u4::new(0), 0x61));
    control.queue_dec();
    assert_eq!(control.queue(), u4::new(15));
    control.level_inc_by(u5::new(30)).level_dec_by(u5::new(1));
    assert_eq!((control.level(), control.raw()), (u5::new(0), 0x1f));

    // The bus reaches the same register, and the accessors are no bus access.
    let mut route = Route::default();
    assert_eq!(bank.map().mmio_read_sized(&mut route, 0, 4), 0x1f);
    assert!(bank.map().mmio_write(&mut route, 0, 0x64).success());
    assert!((control.enable(), control.queue(), control.level()) == (false, u4::new(2), u5::new(3)));
    assert_eq!(route.calls, 0);

    let status = bank.regs().vf[0].status;
    status.set_busy(true);
    assert!(status.busy());

    // The `framework` option generates the same accessors.
    let reason = bank.regs().vf[3].reason;
    reason.set_watchdog(true);
    assert!((reason.power_on(), reason.watchdog(), reason.raw()) == (false, true, 2));
}

#[test]
fn dumps_list_hidden_fields_and_tables() {
    let bank = device().unwrap();
    let pf = &bank.regs().pf;
    // A reserved field has no accessor, and `#[easy(skip)]` hides one; the
    // dump lists both.
    pf.status.write(bitfields::Status::new(true, false, u8::new(0x5a)));
    pf.link.write(Link::new(u3::new(2), u3::new(2), true));
    pf.serial
        .write(Serial(WideValue::from_words(&[0x1122_3344_5566_7788, 0x99aa_bbcc])));
    let dump = reg_dump!(&pf.status, &pf.link, &pf.serial);
    let expected = concat!(
        "  SWITCH.pf.status = 0x0169 {busy=1, done=0, internal=0x5a, reserved_i=0}\n",
        "  SWITCH.pf.link = 0x00000052 {speed=10Gb/s, lanes=0x2, up=1}\n",
        "  SWITCH.pf.serial = 0x0000000099aabbcc1122334455667788 {serial=0x99aabbcc1122334455667788, bank=0}\n",
    );
    assert_eq!(dump.to_string(), expected);
    // A register without fields dumps as its raw value only.
    assert_eq!(
        RegDump::new().with_all(&pf.counters).to_string(),
        concat!(
            "  SWITCH.pf.counters[0] = 0x00000000\n",
            "  SWITCH.pf.counters[1] = 0x00000000\n",
            "  SWITCH.pf.counters[2] = 0x00000000\n",
            "  SWITCH.pf.counters[3] = 0x00000000\n",
        )
    );
}

#[test]
fn wide_registers_read_in_beats_and_travel_in_snapshots() {
    let bank = device().unwrap();
    let limbs = [
        0x1122_3344_5566_7788u64,
        0x99aa_bbcc_ddee_ff00,
        0xdead_beef_cafe_babe,
        0x7fff_f000_0000_0001,
    ];
    bank.regs().pf.fingerprint.write(WideValue::from_words(&limbs));
    let mut route = Route::default();
    let map = bank.map();
    // The low beat takes the snapshot; the others consume it.
    for (beat, limb) in limbs.iter().enumerate() {
        assert_eq!(map.mmio_read_sized(&mut route, 0x10 + 8 * beat as u64, 8), *limb);
    }

    // A checkpoint between two beats carries the open read.
    assert_eq!(map.mmio_read_sized(&mut route, 0x10, 8), limbs[0]);
    assert_eq!(map.mmio_read_sized(&mut route, 0x18, 8), limbs[1]);
    bank.regs().vf[1].scratch.write(7);
    let checkpoint = bank.save().unwrap();
    let stream = bank.save_compact().unwrap();
    // Derived and Transient registers are no snapshot slot.
    assert_eq!(checkpoint.schema.slots.len(), 5 * (PORTS - 2));
    // Five ports of 74 value bytes, then the open read: 24 bytes and its 32.
    assert_eq!(stream.len(), 8 + 480);
    bank.regs().pf.fingerprint.write(WideValue::from_words(&[0; 4]));

    let mut target = device().unwrap();
    let mut resumed = device().unwrap();
    target.regs().pf.scratch.write(9);
    target.load(&checkpoint).unwrap();
    resumed.load_compact(&stream).unwrap();
    assert_eq!(target.save().unwrap(), checkpoint);
    assert_eq!(resumed.save().unwrap(), checkpoint);
    for loaded in [&target, &resumed] {
        assert_eq!(&loaded.regs().pf.fingerprint.read().words()[..4], &limbs[..]);
        let mut route = Route::default();
        let map = loaded.map();
        assert_eq!(map.mmio_read_sized(&mut route, 0x20, 8), limbs[2]);
        assert_eq!(map.mmio_read_sized(&mut route, 0x28, 8), limbs[3]);
    }
    // Loading leaves the Transient registers of the target alone.
    assert_eq!(
        (target.regs().pf.scratch.read(), target.regs().vf[1].scratch.read()),
        (9, 0)
    );
}

#[test]
fn every_instance_routes_through_its_own_group() {
    let bank = device().unwrap();
    let mut route = Route { shift: 1, calls: 0 };
    let map = bank.map();
    // The logical queue 3 selects counter 0, in the port the access reaches.
    assert!(map.mmio_write(&mut route, 0x40 + 3 * 4, 71).success());
    assert!(map.mmio_write(&mut route, VF + 2 * STRIDE + 0x40 + 3 * 4, 73).success());
    assert_eq!(route.calls, 2);
    let regs = bank.regs();
    assert_eq!((regs.pf.counters.at(0).read(), regs.pf.counters.at(3).read()), (71, 0));
    assert_eq!(
        (regs.vf[2].counters.at(0).read(), regs.vf[2].counters.at(3).read()),
        (73, 0)
    );
    assert_eq!(regs.vf[1].counters.at(0).read(), 0);
    // A read selects the same way; the resolver sees every access.
    assert_eq!(map.mmio_read_sized(&mut route, VF + 2 * STRIDE + 0x40 + 3 * 4, 4), 73);
    assert_eq!(route.calls, 3);
    // A write to a read-only register completes as ignored, and the register
    // keeps its value.
    assert_eq!(map.mmio_write(&mut route, 0x84, 1).result, RegMemTxResult::Ignored);
    assert_eq!(regs.pf.temperature.read(), 0);
}

#[test]
fn reset_follows_the_declared_scopes() {
    let bank = device().unwrap();
    for (index, port) in bank.regs().vf.iter().enumerate() {
        port.counters.at(0).write(10 + index as u32);
    }
    bank.regs().pf.counters.at(0).write(1);
    let map = bank.map();
    let counters = |bank: &Bank| {
        bank.regs()
            .vf
            .iter()
            .map(|port| port.counters.at(0).read())
            .collect::<Vec<u32>>()
    };
    assert_eq!(map.reset_matching(ResetRequest::vf_flr(2)), PORTS);
    assert_eq!(counters(&bank), [10, 11, 0, 13]);
    assert_eq!(map.reset_matching(ResetRequest::pf_function()), PORTS);
    assert_eq!(bank.regs().pf.counters.at(0).read(), 0);
    assert_eq!(counters(&bank), [10, 11, 0, 13]);
    assert_eq!(map.reset_all(), 5 * PORTS);
    assert_eq!(counters(&bank), [0; 4]);
}

#[test]
fn reports_and_explanations_name_the_declared_device() {
    let bank = device().unwrap();
    let map = bank.map();
    assert_eq!(map.entity_count(), 5 * PORTS);
    let report = map.describe_layout(LayoutDetail::Summary);
    assert!(
        report.contains("SWITCH.VF.PORT[i]") && report.contains("i=0..3"),
        "{report}"
    );
    // The four VFs fold into one row of the register map.
    let full = map.describe_layout(LayoutDetail::Full);
    assert!(full.contains("0x00001040 + x0*0x00000004 + i*0x00000100"), "{full}");
    assert_eq!(full.matches("SWITCH.vf[0].counters").count(), 1);

    // The explanation stops where a resolver would have to run.
    let explanation = map.explain_address(VF + 2 * STRIDE + 0x44);
    let expected = concat!(
        "  -> REGISTER SWITCH.VF.PORT[2].vf.counters[1] width=32 bits byte_offset=0\n",
        "     entity=SWITCH.vf[2].counters request_element=1\n",
        "  -> INDEX QUEUES: queue=index[0] -> routed via route (not executed)\n",
        "  -> DESTINATION SWITCH.vf[2].counters element=? (index resolver result required)\n",
    );
    assert!(explanation.contains(expected), "{explanation}");
    assert!(map.layout_warnings().is_empty());
}

#[register_error]
#[derive(Debug, Snafu)]
enum DeviceError {
    #[snafu(display("queue {queue} has no buffer"))]
    NoBuffer { queue: u8 },
    /// A layer without a format is named after itself.
    Timeout,
    #[snafu(transparent)]
    Framework { source: Error },
}

#[test]
fn register_error_reports_where_each_layer_was_built() {
    let text = NoBufferSnafu { queue: 3u8 }.build().to_string();
    assert!(
        text.starts_with("queue 3 has no buffer\n  at tests/dsl_and_easy_regs.rs:"),
        "{text}"
    );
    let text = TimeoutSnafu.build().to_string();
    assert!(text.starts_with("Timeout\n  at tests/dsl_and_easy_regs.rs:"), "{text}");
    // A transparent layer is no frame of its own.
    let error: DeviceError = Error::configuration("bad layout").into();
    assert_eq!(error.to_string(), "configuration: bad layout");
}
