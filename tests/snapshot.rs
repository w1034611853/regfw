//! Snapshots: the versioned checkpoint, the compact stream and the raw value
//! image, with the in-flight transactions they carry and the corruption they
//! reject (C++ `tests/snapshot.cpp`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use register_framework::{
    address_space, at, entity, reg_device, reg_entity, repeat, space, view, Access, Error, ReadMode, RegDesc,
    RegMemTxResult, RegScope, RegisterBank, RegisterMap, SnapshotKind, TransactionPolicy, VersionedSnapshot, WideValue,
    WriteMode, SNAPSHOT_FORMAT_VERSION,
};

reg_entity! {
    /// Registers of one core: 512-bit commands read and written in 16 beats,
    /// every 64-bit transaction policy, wide values, an array, and one
    /// Transient and one Derived register.
    pub struct CoreRegs<Ctx: 'static = ()> {
        pub CMD: WideValue<512> = at(0x000).array(&[2], &[0x40]);
        pub HI: u64 = at(0x80).transaction(TransactionPolicy::LOW_TO_HIGH);
        pub LO: u64 = at(0x88).transaction(TransactionPolicy::HIGH_TO_LOW);
        pub LH: u64 = at(0x90).transaction(TransactionPolicy { read: ReadMode::LowToHigh, write: WriteMode::Independent });
        pub LL: u64 = at(0x98).transaction(TransactionPolicy { read: ReadMode::HighToLow, write: WriteMode::Independent });
        pub T64: u64 = at(0xa0).transaction(TransactionPolicy::LOW_TO_HIGH);
        pub T128: WideValue<128> = at(0xb0).transaction(TransactionPolicy::HIGH_TO_LOW);
        pub FAIL: WideValue<128> = at(0xc0);
        pub W96: WideValue<96> = at(0xd0);
        pub W2048: WideValue<2048> = at(0x100);
        pub ARR: u32 = at(0x200).array(&[2, 3], &[0x20, 4]);
        pub TEMP: WideValue<512> = at(0x280).snapshot(SnapshotKind::Transient);
        pub DERIVED: u32 = at(0x2c0).snapshot(SnapshotKind::Derived);
    }
}

reg_device! {
    /// The core behind two entrances: `CORE` and an alias at 0x1000.
    pub struct DeviceRegs<Ctx: 'static = ()> {
        entities {
            pub core: CoreRegs<Ctx> = entity();
        }
        layout |dev| {
            let core = view("CORE", 0x400).map_entity(&dev.core, 0, 0);
            address_space("ROOT").map(&core, 0, 0).map(&core, 0x1000, 0)
        }
    }
}

type Bank = RegisterBank<DeviceRegs>;
type Words = [u32; 16];

/// Callback traffic of one device.
#[derive(Default)]
struct Counters {
    reads: Cell<u32>,
    writes: Cell<u32>,
    completions: Cell<u32>,
    /// Value `on_read` answers for a command element.
    responses: RefCell<[Words; 2]>,
    /// Register value `on_write` saw for a command element.
    submitted: RefCell<[Words; 2]>,
    /// Value `on_read_complete` saw for a command element.
    consumed: RefCell<[Words; 2]>,
}

/// A 512-bit value out of the 16 words the bus carries.
fn wide(words: &Words) -> WideValue<512> {
    let limbs: Vec<u64> = words
        .chunks(2)
        .map(|pair| u64::from(pair[0]) | (u64::from(pair[1]) << 32))
        .collect();
    WideValue::from_words(&limbs)
}

/// The 16 bus words of a 512-bit value.
fn words(value: WideValue<512>) -> Words {
    let mut out = [0; 16];
    for (k, word) in out.iter_mut().enumerate() {
        let limb = value.words()[k / 2];
        *word = if k % 2 == 0 { limb as u32 } else { (limb >> 32) as u32 };
    }
    out
}

fn word(at: usize, bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// A device whose command register answers `1000 + element * 100 + word` and
/// counts its callbacks.
fn device() -> Result<(Bank, Rc<Counters>), Error> {
    let counters = Rc::new(Counters::default());
    for e in 0u32..2 {
        for (k, response) in counters.responses.borrow_mut()[e as usize].iter_mut().enumerate() {
            *response = 1000 + e * 100 + k as u32;
        }
    }
    let mut bank: Bank = RegisterBank::build(space().name("DEV"), DeviceRegs::<()>::create)?;
    let cmd = bank.regs().core.CMD;
    cmd.on_read({
        let counters = Rc::clone(&counters);
        move |_: &mut (), _: WideValue<512>, info| -> Option<WideValue<512>> {
            counters.reads.set(counters.reads.get() + 1);
            Some(wide(&counters.responses.borrow()[info.index.get() as usize]))
        }
    });
    cmd.on_write({
        let counters = Rc::clone(&counters);
        move |_: &mut (), _: WideValue<512>, info| {
            let index = info.index.get() as usize;
            counters.writes.set(counters.writes.get() + 1);
            counters.submitted.borrow_mut()[index] = words(cmd.at(index).read());
        }
    });
    cmd.on_read_complete({
        let counters = Rc::clone(&counters);
        move |_: &mut (), value, info| {
            counters.completions.set(counters.completions.get() + 1);
            counters.consumed.borrow_mut()[info.index.get() as usize] = words(value);
        }
    });
    bank.finish()?;
    Ok((bank, counters))
}

fn slot(snapshot: &VersionedSnapshot, ending: &str) -> usize {
    snapshot
        .schema
        .slots
        .iter()
        .position(|slot| slot.stable_id.ends_with(ending))
        .expect("snapshot slot")
}

#[test]
fn duplex_and_stream() {
    let (mut source, _) = device().unwrap();
    let (mut target, target_counters) = device().unwrap();
    let map = source.map();
    // Eight of the sixteen write beats, then the first read beat of each element.
    for e in 0u64..2 {
        for k in 0u64..8 {
            assert_eq!(map.write(e * 0x40 + k * 4, e * 100 + k + 1).result, RegMemTxResult::Ok);
        }
        assert_eq!(map.read(e * 0x40), 1000 + e * 100);
    }
    let core = &source.regs().core;
    let mut limbs = [0; 32];
    limbs[31] = 0xfedc_ba98_7654_3210;
    core.W96.write(WideValue::from_words(&[0, 0x1234_5678]));
    core.W2048.write(WideValue::from_words(&limbs));
    core.ARR.at2(1, 2).write(99);
    core.TEMP.write(wide(&[1; 16]));
    target.regs().core.TEMP.write(wide(&[2; 16]));
    core.DERIVED.write(17);
    target.regs().core.DERIVED.write(18);

    let checkpoint = source.save().unwrap();
    assert_eq!(checkpoint.runtime.len(), checkpoint.schema.slots.len());
    let (cmd, arr, w96, w2048) = (
        &checkpoint.schema.slots[slot(&checkpoint, ".CMD")],
        &checkpoint.schema.slots[slot(&checkpoint, ".ARR")],
        &checkpoint.schema.slots[slot(&checkpoint, ".W96")],
        &checkpoint.schema.slots[slot(&checkpoint, ".W2048")],
    );
    // Aliases add no slot, and Transient and Derived registers add none.
    assert_eq!(checkpoint.schema.slots.len(), 11);
    // Slots follow the register names.
    let names: Vec<&str> = checkpoint
        .schema
        .slots
        .iter()
        .map(|slot| slot.stable_id.rsplit('.').next().unwrap())
        .collect();
    assert_eq!(
        names,
        ["ARR", "CMD", "FAIL", "HI", "LH", "LL", "LO", "T128", "T64", "W2048", "W96"]
    );
    assert_eq!(checkpoint.runtime[slot(&checkpoint, ".CMD")].transactions.len(), 2);
    assert_eq!((cmd.len_words, cmd.transaction_read, cmd.transaction_write), (16, 1, 1));
    assert_eq!((&arr.dimensions[..], &arr.strides[..]), (&[2, 3][..], &[0x20, 4][..]));
    assert_eq!((w96.len_words, w96.wide_width_bits, w96.value_width_bits), (2, 96, 96));
    assert_eq!(
        (w2048.len_words, w2048.start_word + 32, w2048.wide_width_bits),
        (32, 63, 2048)
    );
    assert_eq!((checkpoint.data.len(), checkpoint.schema.total_words), (65, 65));

    let stream = source.save_compact().unwrap();
    target.load_compact(&stream).unwrap();
    assert_eq!(target.save().unwrap(), checkpoint);
    let core = &target.regs().core;
    assert_eq!((words(core.TEMP.read())[0], core.DERIVED.read()), (2, 18));
    assert_eq!(core.W96.read().words()[1], 0x1234_5678);
    assert_eq!(core.W2048.read().words()[31], 0xfedc_ba98_7654_3210);
    assert_eq!(core.ARR.at2(1, 2).read(), 99);
    let counters = target_counters.as_ref();
    assert_eq!(
        (counters.reads.get(), counters.writes.get(), counters.completions.get()),
        (0, 0, 0)
    );

    // The beats after the load resume the transactions of both elements
    // through the shared alias, from the response frozen at the first beat.
    for e in 0u64..2 {
        counters.responses.borrow_mut()[e as usize] = [0; 16];
        let map = target.map();
        for k in 8u64..16 {
            assert_eq!(
                map.write(0x1000 + e * 0x40 + k * 4, e * 100 + k + 1).result,
                RegMemTxResult::Ok
            );
        }
        for k in 1u64..16 {
            assert_eq!(map.read(0x1000 + e * 0x40 + k * 4), 1000 + e * 100 + k);
        }
        let range = |base: u64| (0..16).map(|k| (base + k) as u32).collect::<Vec<u32>>();
        assert_eq!(&counters.submitted.borrow()[e as usize][..], &range(e * 100 + 1)[..]);
        assert_eq!(&counters.consumed.borrow()[e as usize][..], &range(1000 + e * 100)[..]);
    }
    assert_eq!(
        (counters.reads.get(), counters.writes.get(), counters.completions.get()),
        (0, 2, 2)
    );

    // A same-instance restore keeps views valid and replays nothing.
    let handle = source.regs().core.CMD.at(0);
    source.load(&checkpoint).unwrap();
    assert_eq!(source.save().unwrap(), checkpoint);
    // The half-written command is still pending, not stored.
    assert_eq!(words(handle.read())[0], 0);
}

#[test]
fn transaction_policies() {
    /// Callback traffic of the policy test.
    #[derive(Default)]
    struct Policy {
        first_reads: Cell<u32>,
        resumed_reads: Cell<u32>,
        completed: Cell<u32>,
        written: Cell<u32>,
        high_reads: Cell<u32>,
        high_done: Cell<u32>,
        high_writes: Cell<u32>,
        failed_done: Cell<u32>,
    }
    let bank = |incoming: bool| -> Result<(Bank, Rc<Policy>), Error> {
        let policy = Rc::new(Policy::default());
        let mut bank: Bank = RegisterBank::build(space().name("DEV"), DeviceRegs::<()>::create)?;
        let core = &bank.regs().core;
        for register in [core.HI, core.LO, core.LH, core.LL, core.T64] {
            let policy = Rc::clone(&policy);
            register.on_read(move |_: &mut (), _: u64, _| -> Option<u64> {
                if incoming {
                    policy.resumed_reads.set(policy.resumed_reads.get() + 1);
                    Some(0xaaaa_aaaa_5555_5555)
                } else {
                    policy.first_reads.set(policy.first_reads.get() + 1);
                    Some(0x1122_3344_5566_7788)
                }
            });
        }
        if incoming {
            for register in [core.HI, core.LO, core.T64] {
                let (completed, written) = (Rc::clone(&policy), Rc::clone(&policy));
                register.on_read_complete(move |_: &mut (), _: u64, _| {
                    completed.completed.set(completed.completed.get() + 1)
                });
                register.on_write(move |_: &mut (), _: u64, _| written.written.set(written.written.get() + 1));
            }
        }
        core.T128.on_read({
            let policy = Rc::clone(&policy);
            move |_: &mut (), _: WideValue<128>, _| -> Option<WideValue<128>> {
                policy.high_reads.set(policy.high_reads.get() + 1);
                Some(if incoming {
                    WideValue::from_words(&[])
                } else {
                    WideValue::from_words(&[0x99aa_bbcc_ddee_ff00, 0x1122_3344_5566_7788])
                })
            }
        });
        if incoming {
            core.T128.on_read_complete({
                let policy = Rc::clone(&policy);
                move |_: &mut (), _: WideValue<128>, _| policy.high_done.set(policy.high_done.get() + 1)
            });
            core.T128.on_write({
                let policy = Rc::clone(&policy);
                move |_: &mut (), _: WideValue<128>, _| policy.high_writes.set(policy.high_writes.get() + 1)
            });
            core.FAIL.on_read_complete({
                let policy = Rc::clone(&policy);
                move |_: &mut (), _: WideValue<128>, _| policy.failed_done.set(policy.failed_done.get() + 1)
            });
        }
        if !incoming {
            core.FAIL
                .try_on_read(|_: &mut (), _: WideValue<128>, _| Err(Error::device("source unavailable")))
                .unwrap();
        }
        bank.finish()?;
        Ok((bank, policy))
    };
    let (source, source_policy) = bank(false).unwrap();
    let (mut target, target_policy) = bank(true).unwrap();

    // Every transaction stops in the middle: a read after its first beat, a
    // write after its first staged beat.
    let m = source.map();
    assert_eq!(m.read(0x80), 0x5566_7788);
    assert_eq!(m.write(0x80, 0xabcd_ef01).result, RegMemTxResult::Ok);
    assert_eq!(m.read(0x8c), 0x1122_3344);
    assert_eq!(m.write(0x8c, 0xabcd_ef02).result, RegMemTxResult::Ok);
    assert_eq!(m.read(0x90), 0x5566_7788);
    assert_eq!(m.read(0x9c), 0x1122_3344);
    assert_eq!(m.read(0xa0), 0x5566_7788);
    assert_eq!(m.write(0xa0, 0xabcd_ef03).result, RegMemTxResult::Ok);
    assert_eq!(m.read_sized(0xb8, 8), 0x1122_3344_5566_7788);
    assert_eq!(m.write_sized(0xb8, 0x8877_6655_4433_2211, 8).result, RegMemTxResult::Ok);
    assert_eq!(m.read(0xc0), 0); // The failed source flag travels, no completion later.

    let checkpoint = source.save().unwrap();
    target.load(&checkpoint).unwrap();
    let (t, core, policy) = (target.map(), &target.regs().core, target_policy.as_ref());
    assert_eq!(t.read(0x84), 0x1122_3344);
    assert_eq!(t.read(0x88), 0x5566_7788);
    assert_eq!(t.read(0x94), 0x1122_3344);
    assert_eq!(t.read(0x98), 0x5566_7788);
    assert_eq!(t.read(0xa4), 0x1122_3344);
    assert_eq!((policy.completed.get(), policy.resumed_reads.get()), (3, 0));
    assert_eq!(t.write(0x84, 0x1234_5678).result, RegMemTxResult::Ok);
    assert_eq!(core.HI.read(), 0x1234_5678_abcd_ef01);
    assert_eq!(t.write(0x88, 0x1234_5679).result, RegMemTxResult::Ok);
    assert_eq!(core.LO.read(), 0xabcd_ef02_1234_5679);
    assert_eq!(t.write(0xa4, 0x1234_567a).result, RegMemTxResult::Ok);
    assert_eq!(core.T64.read(), 0x1234_567a_abcd_ef03);
    assert_eq!(policy.written.get(), 3);
    assert_eq!(t.try_read_sized(0xb0, 8).value, 0x99aa_bbcc_ddee_ff00);
    assert_eq!((policy.high_reads.get(), policy.high_done.get()), (0, 1));
    assert_eq!(t.write_sized(0xb0, 0x1234_5678_9abc_def0, 8).result, RegMemTxResult::Ok);
    assert_eq!(policy.high_writes.get(), 1);
    assert_eq!(
        core.T128.read().words()[..2],
        [0x1234_5678_9abc_def0, 0x8877_6655_4433_2211]
    );
    assert_eq!(t.read(0xcc), 0);
    assert_eq!((policy.failed_done.get(), source_policy.first_reads.get()), (0, 5));
}

fn reject(mutate: impl FnOnce(&mut VersionedSnapshot), snapshot: &VersionedSnapshot, bank: &mut Bank, expected: &str) {
    let mut copy = snapshot.clone();
    mutate(&mut copy);
    assert_eq!(bank.load(&copy).unwrap_err().to_string(), expected);
    assert_eq!(&bank.save().unwrap(), snapshot);
}

#[test]
fn malformed_and_raw() {
    let (mut bank, _) = device().unwrap();
    assert_eq!(bank.map().write(0, 0xaabb_ccdd).result, RegMemTxResult::Ok);
    assert_eq!(bank.map().read(0), 1000);
    // Element 1 keeps a read snapshot and a half-written command.
    for k in 0u64..8 {
        assert_eq!(bank.map().write(0x40 + k * 4, 101 + k).result, RegMemTxResult::Ok);
    }
    assert_eq!(bank.map().read(0x40), 1100);
    let good = bank.save().unwrap();
    let cmd = slot(&good, ".CMD");
    assert_eq!(good.runtime[cmd].transactions.len(), 2);
    let mismatch = "snapshot: snapshot version/hash/layout mismatch";
    reject(|x| x.schema.format_version = 1, &good, &mut bank, mismatch);
    reject(|x| x.schema.layout_hash ^= 1, &good, &mut bank, mismatch);
    reject(
        |x| {
            x.data.pop();
        },
        &good,
        &mut bank,
        "snapshot: snapshot data/runtime length mismatch",
    );
    reject(
        |x| {
            x.runtime.pop();
        },
        &good,
        &mut bank,
        "snapshot: snapshot data/runtime length mismatch",
    );
    let transactions = |x: &VersionedSnapshot| x.runtime[cmd].transactions[0].clone();
    // Two elements cannot hold three states.
    reject(
        |x| {
            let first = transactions(x);
            x.runtime[cmd].transactions.push(first);
        },
        &good,
        &mut bank,
        "snapshot: too many snapshot element states",
    );
    reject(
        |x| x.runtime[cmd].transactions[0].element = 2,
        &good,
        &mut bank,
        "snapshot: snapshot element states must be unique, ascending and in range",
    );
    reject(
        |x| {
            x.runtime[cmd].transactions[0].read_snapshot.pop();
        },
        &good,
        &mut bank,
        "snapshot: snapshot payload width mismatch",
    );
    let invalid_write = "snapshot: invalid pending write mask/data";
    reject(
        |x| x.runtime[cmd].transactions[1].write_mask[0] = 1,
        &good,
        &mut bank,
        invalid_write,
    );
    reject(
        |x| x.runtime[cmd].transactions[1].write_pending[7] = 1,
        &good,
        &mut bank,
        invalid_write,
    );
    reject(
        |x| x.runtime[cmd].transactions[1].write_pending.clear(),
        &good,
        &mut bank,
        "snapshot: incomplete pending write payload",
    );
    // A mask that is consistent but does not cover whole bytes.
    reject(
        |x| {
            let record = &mut x.runtime[cmd].transactions[1];
            record.write_mask = vec![1; 8];
            record.write_pending = vec![1; 8];
        },
        &good,
        &mut bank,
        "snapshot: pending write mask must cover whole bytes",
    );
    reject(
        |x| x.schema.slots[cmd].dimensions = vec![1, 2],
        &good,
        &mut bank,
        mismatch,
    );
    reject(
        |x| {
            let at = x.schema.slots[slot(x, ".W96")].start_word + 1;
            x.data[at] |= 1 << 40;
        },
        &good,
        &mut bank,
        "snapshot: snapshot payload has bits beyond register width",
    );

    // The module stream is checked before anything is parsed.
    let stream = bank.save_compact().unwrap();
    let mut short = stream.clone();
    short.pop();
    assert_eq!(
        bank.load_compact(&short).unwrap_err().to_string(),
        "snapshot: invalid compact register snapshot length"
    );
    let mut wrong = stream;
    wrong[0] ^= 1;
    assert!(bank.load_compact(&wrong).is_err());
    assert_eq!(bank.save().unwrap(), good);

    // The value image drops transactions: the pending command word is gone
    // and a read needs a new first beat.
    let image = bank.map().dump_state().unwrap();
    bank.map_mut().restore_state(&image).unwrap();
    assert_eq!(bank.map().try_read_sized(60, 4).result, RegMemTxResult::Unsupported);
    assert_eq!(bank.map().write(60, 7).result, RegMemTxResult::Ok);
    let command = words(bank.regs().core.CMD.at(0).read());
    assert_eq!((command[0], command[15]), (0, 7));
    let mut foreign = image.clone();
    foreign.pop();
    assert_eq!(
        bank.map_mut().restore_state(&foreign).unwrap_err().to_string(),
        "snapshot: snapshot size mismatch"
    );
}

#[test]
fn compact_validation() {
    let (source, _) = device().unwrap();
    let (mut target, _) = device().unwrap();
    source.map().write(0, 0x1234_5678);
    source.map().read(0);
    let checkpoint = source.save().unwrap();
    let good = source.map().dump_state_compact().unwrap();
    // Word 2 of the header is the layout hash of the versioned schema.
    assert_eq!(word(16, &good), checkpoint.schema.layout_hash);
    // The bank stream is the word count, then the same payload.
    assert_eq!(word(0, &source.save_compact().unwrap()), (good.len() / 8) as u64);
    assert_eq!(source.save_compact().unwrap()[8..], good);
    target.load_compact(&source.save_compact().unwrap()).unwrap();
    assert_eq!(target.save().unwrap(), checkpoint);

    let mut rejects = |mutate: &dyn Fn(&mut Vec<u8>), expected: &str| {
        let mut copy = good.clone();
        mutate(&mut copy);
        assert_eq!(
            target.map_mut().restore_state_compact(&copy).unwrap_err().to_string(),
            expected
        );
        assert_eq!(target.save().unwrap(), checkpoint);
    };
    let header = "snapshot: invalid compact register snapshot header/version";
    rejects(&mut |x| x[0] ^= 1, header);
    rejects(&mut |x| x[8] += 1, header);
    rejects(&mut |x| x[16] ^= 1, "snapshot: compact snapshot layout hash mismatch");
    rejects(
        &mut |x| x[24] = x[24].wrapping_sub(1),
        "snapshot: truncated compact snapshot",
    );
    rejects(&mut |x| x[32] += 1, "snapshot: compact snapshot value length mismatch");
    rejects(&mut |x| x[40] += 1, "snapshot: truncated compact snapshot");
    rejects(
        &mut |x| {
            x.pop();
        },
        "snapshot: invalid compact snapshot byte length",
    );

    // The record header directly follows the packed value region.
    let value_bytes = word(32, &good) as usize;
    let change_word = |x: &mut [u8], at: usize, value: u64| x[at..at + 8].copy_from_slice(&value.to_le_bytes());
    rejects(
        &mut |x| change_word(x, 48 + value_bytes, u64::MAX),
        "snapshot: invalid compact snapshot transaction record",
    );
    rejects(
        &mut |x| change_word(x, 48 + value_bytes + 8, u64::MAX),
        "snapshot: invalid compact snapshot transaction record",
    );
    // A latch record is shorter than the read-and-write record it replaces.
    rejects(
        &mut |x| change_word(x, 48 + value_bytes + 16, 8),
        "snapshot: extra bytes in compact snapshot",
    );

    // A record count the stream cannot hold is rejected before it is read.
    let (idle, _) = device().unwrap();
    let mut extra = idle.map().dump_state_compact().unwrap();
    extra[40] += 1;
    assert_eq!(
        target.map_mut().restore_state_compact(&extra).unwrap_err().to_string(),
        "snapshot: invalid compact register snapshot transaction count"
    );
    assert_eq!(target.save().unwrap(), checkpoint);

    // A declared word count is checked against the layout before it is read.
    assert_eq!(
        target.load_compact(&[0xff; 8]).unwrap_err().to_string(),
        "snapshot: invalid compact register snapshot length"
    );
    assert_eq!(target.save().unwrap(), checkpoint);
}

reg_entity! {
    /// Registers of one VF: a 256-entry table, a read-only status, a byte and
    /// a 96-bit value.
    pub struct VfRegs<Ctx: 'static = ()> {
        pub TABLE: u32 = at(0x000).array(&[256], &[4]);
        pub STATUS: u32 = at(0x800).access(Access::Ro);
        pub SMALL: u8 = at(0x804);
        pub WIDE: WideValue<96> = at(0x810);
    }
}

reg_device! {
    /// Nine independent VFs behind nine windows, and one alias of the first.
    pub struct NineInstances<Ctx: 'static = ()> {
        repeat_entities {
            pub vf: [VfRegs<Ctx>; 9] = entity();
        }
        layout |dev| {
            let windows = address_space("NINE").map_repeat(
                "VF",
                0,
                repeat(9).stride(0x1000),
                |index| view("REGS", 0x1000).map_entity(&dev.vf[index], 0, 0),
                0,
            );
            windows.map(&view("ALIAS", 0x1000).map_entity(&dev.vf[0], 0, 0), 0x10000, 0)
        }
    }
}

#[test]
fn packed_nine_instances() {
    let mut source: RegisterBank<NineInstances> =
        RegisterBank::build(space().name("NINE"), NineInstances::<()>::create).unwrap();
    let mut target: RegisterBank<NineInstances> =
        RegisterBank::build(space().name("NINE"), NineInstances::<()>::create).unwrap();
    source.finish().unwrap();
    target.finish().unwrap();
    for v in 0u64..9 {
        let regs = &source.regs().vf[v as usize];
        for i in 0u64..256 {
            regs.TABLE.at(i as usize).write((v * 1000 + i) as u32);
        }
        regs.STATUS.write(0xaabb_0000 + v as u32);
        regs.SMALL.write(v as u8 + 1);
        regs.WIDE.write(WideValue::from_words(&[0, 0x1234_5678 + v]));
    }
    // 8 prefix bytes, the header, every value at its real width, padding.
    let value_bytes = 9 * (256 * 4 + 4 + 1 + 12);
    let stream = source.save_compact().unwrap();
    assert_eq!(stream.len(), 8 + ((48 + value_bytes + 7) / 8) * 8);
    // The bound allows every element one record of its widest state.
    let record = |width: usize| 24 + 3 * width + 8;
    let most = 48 + 9 * (1041 + 256 * record(4) + record(4) + record(1) + record(12));
    assert_eq!(
        source.map().max_compact_snapshot_bytes().unwrap(),
        most + (8 - most % 8) % 8
    );
    target.load_compact(&stream).unwrap();
    assert_eq!(target.save().unwrap(), source.save().unwrap());
    assert_eq!(target.regs().vf[8].STATUS.read(), 0xaabb_0008);
    assert_eq!(target.map().write(0x10000, 99).result, RegMemTxResult::Ok);
    assert_eq!(target.regs().vf[0].TABLE.at(0).read(), 99);

    let mut padded = source.map().dump_state_compact().unwrap();
    assert_eq!(padded[24] % 8, 1);
    let before = target.save().unwrap();
    *padded.last_mut().unwrap() = 0xff;
    assert_eq!(
        target.map_mut().restore_state_compact(&padded).unwrap_err().to_string(),
        "snapshot: nonzero compact snapshot padding"
    );
    assert_eq!(target.save().unwrap(), before);
}

reg_entity! {
    /// One 128-bit register whose low beat latches the window above it.
    pub struct LatchRegs<Ctx: 'static = ()> {
        pub WINDOW: WideValue<128> = at(0x00)
            .transaction(TransactionPolicy { read: ReadMode::LatchHighOnLowRead, write: WriteMode::Independent });
    }
}

#[test]
fn latched_reads_travel_with_the_snapshot() {
    let latch = |map: &mut RegisterMap<()>| {
        let regs = LatchRegs::<()>::build(map, RegScope::root())?;
        map.finish()?;
        Ok(regs)
    };
    let source = RegisterBank::build(space().name("LATCH"), latch).unwrap();
    let mut target = RegisterBank::build(space().name("LATCH"), latch).unwrap();
    let mut resumed = RegisterBank::build(space().name("LATCH"), latch).unwrap();
    let (latched, fresh) = (
        WideValue::<128>::from_words(&[0x1111_1111_1111_1111, 0x2222_2222_2222_2222]),
        WideValue::<128>::from_words(&[0x3333_3333_3333_3333, 0x4444_4444_4444_4444]),
    );
    source.regs().WINDOW.write(latched);
    assert_eq!(source.map().try_read_sized(0, 8).value, 0x1111_1111_1111_1111);
    // The register changes after the beat that latched its top window.
    source.regs().WINDOW.write(fresh);
    assert_eq!(source.map().try_read_sized(8, 8).value, 0x2222_2222_2222_2222);
    // The latch is consumed: the same window now reads the register.
    assert_eq!(source.map().try_read_sized(8, 8).value, 0x4444_4444_4444_4444);
    source.regs().WINDOW.write(latched);
    assert_eq!(source.map().try_read_sized(0, 8).value, 0x1111_1111_1111_1111);
    source.regs().WINDOW.write(fresh);

    let snapshot = source.save().unwrap();
    let record = &snapshot.runtime[0].transactions[0];
    assert!(record.has_read_snapshot == false);
    assert_eq!(record.latch, Some((8, 8)));
    assert_eq!(record.read_snapshot, [0x1111_1111_1111_1111, 0x2222_2222_2222_2222]);
    // In the stream the record carries flags 8, the latched value, then the window.
    let stream = source.save_compact().unwrap();
    assert_eq!(stream.len(), 8 + 48 + 16 + (24 + 16 + 8));
    assert_eq!(word(8 + 40, &stream), 1);
    assert_eq!(word(8 + 48 + 16 + 16, &stream), 8);
    assert_eq!(word(8 + 48 + 16 + 24 + 16, &stream), 8 | (8 << 32));
    target.load(&snapshot).unwrap();
    resumed.load_compact(&stream).unwrap();
    for bank in [&mut target, &mut resumed] {
        assert_eq!(bank.map().try_read_sized(8, 8).value, 0x2222_2222_2222_2222);
        assert_eq!(bank.map().try_read_sized(8, 8).value, 0x4444_4444_4444_4444);
    }

    let before = target.save().unwrap();
    let mut copy = snapshot.clone();
    copy.runtime[0].transactions[0].latch = None;
    assert_eq!(
        target.load(&copy).unwrap_err().to_string(),
        "snapshot: read payload without an active snapshot"
    );
    let mut copy = snapshot.clone();
    copy.runtime[0].transactions[0].has_read_snapshot = true;
    assert_eq!(
        target.load(&copy).unwrap_err().to_string(),
        "snapshot: latched payload conflicts with read policy"
    );
    assert_eq!(target.save().unwrap(), before);
}

#[test]
fn snapshot_ids_are_unique_and_ordered() {
    reg_entity! {
        /// `FIRST` and `LAST` carry an order; `PLAIN` follows by its id.
        pub struct OrderedRegs<Ctx: 'static = ()> {
            pub LAST: u32 = at(0x0c).order(2);
            pub PLAIN: u32 = at(0x00);
            pub FIRST: u32 = at(0x08).order(1);
        }
    }
    let mut bank: RegisterBank<OrderedRegs> = RegisterBank::build(space().name("ORDERED"), |map| {
        OrderedRegs::<()>::build(map, RegScope::root())
    })
    .unwrap();
    bank.finish().unwrap();
    let schema = bank.map().snapshot_schema().unwrap();
    assert_eq!(schema.format_version, SNAPSHOT_FORMAT_VERSION);
    let ids: Vec<String> = schema.slots.iter().map(|slot| slot.stable_id.clone()).collect();
    assert!(
        ids[0].ends_with("FIRST") && ids[1].ends_with("LAST") && ids[2].ends_with("PLAIN"),
        "{ids:?}"
    );
    assert_eq!(
        schema.slots.iter().map(|slot| slot.start_word).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert_eq!(
        (&schema.slots[0].dimensions[..], &schema.slots[0].strides[..]),
        (&[1][..], &[0][..])
    );
    assert_eq!(bank.map().dump_state_versioned().unwrap().schema, schema);

    reg_entity! {
        /// Two registers that claim one snapshot id.
        pub struct TwinnedRegs<Ctx: 'static = ()> {
            pub A: u32 = at(0x00).stable_id("TWIN");
            pub B: u32 = at(0x04).stable_id("TWIN");
        }
    }
    let mut map = RegisterMap::<()>::new(0x100, "TWINNED").unwrap();
    TwinnedRegs::<()>::build(&mut map, RegScope::root()).unwrap();
    map.finish().unwrap();
    let duplicate = "snapshot: duplicate/empty snapshot id or order";
    assert_eq!(map.dump_state_versioned().unwrap_err().to_string(), duplicate);
    assert_eq!(map.dump_state_compact().unwrap_err().to_string(), duplicate);
    assert_eq!(map.snapshot_schema().unwrap_err().to_string(), duplicate);
}

#[test]
fn geometry_and_widths_must_match() {
    let mut maps: [RegisterMap; 4] = [
        RegisterMap::new(0x100, "A").unwrap(),
        RegisterMap::new(0x100, "B").unwrap(),
        RegisterMap::new(0x100, "C").unwrap(),
        RegisterMap::new(0x100, "D").unwrap(),
    ];
    let x = maps[0]
        .create_reg::<u32, 2>(
            RegDesc::new("SAME", 0, 32).array(&[2, 3], &[0x20, 4]).stable_id("SAME"),
            None,
        )
        .unwrap();
    let y = maps[1]
        .create_reg::<u32, 2>(RegDesc::new("SAME", 0, 32).array(&[3, 2], &[0x20, 4]), None)
        .unwrap();
    maps[2].create_reg::<u32, 0>(RegDesc::new("SAME", 0, 32), None).unwrap();
    maps[3].create_reg::<u64, 0>(RegDesc::new("SAME", 0, 64), None).unwrap();
    for map in &mut maps {
        map.finish().unwrap();
    }
    // Same name, same word count: only the schema tells them apart.
    let schema = maps[0].snapshot_schema().unwrap();
    assert_eq!(schema.total_words, maps[1].snapshot_schema().unwrap().total_words);
    // The digest is the one the C++ reference computes for this register.
    assert_eq!(schema.slots[0].dimensions, [2, 3]);
    assert_eq!(
        (schema.layout_hash, schema.slots[0].stable_id.as_str()),
        (0xa72b_f266_0abe_2687, "SAME")
    );
    x.at2(0, 0).write(99);
    let snapshot = maps[0].dump_state_versioned().unwrap();
    assert!(maps[1].restore_state_versioned(&snapshot).is_err());
    assert_eq!(y.at2(0, 0).read(), 0);
    let snapshot = maps[2].dump_state_versioned().unwrap();
    assert!(maps[3].restore_state_versioned(&snapshot).is_err());
    assert!(maps[3]
        .restore_state_compact(&maps[2].dump_state_compact().unwrap())
        .is_err());

    let mut open = RegisterMap::<()>::new(0x100, "OPEN").unwrap();
    open.create_reg::<u32, 0>(RegDesc::new("R", 0, 32), None).unwrap();
    assert!(open.dump_state_versioned().is_err());
    open.finish().unwrap();
    assert_eq!(open.dump_state().unwrap(), [0]);
}
