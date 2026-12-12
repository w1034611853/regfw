//! Multi-beat transactions of 64-bit and wide registers: the beat that starts
//! and completes a read, the beat that commits a write, the native-only
//! protocol and the latching read modes.

use register_framework::{Error, RegData, RegDesc, RegMemTxResult, RegisterMap, RegView, TransactionPolicy, WideValue};

/// How often the callbacks of a register ran.
#[derive(Default)]
struct Beats {
    reads: u32,
    writes: u32,
    completed: u32,
}

/// A 64-bit register at 0x10, a 128-bit register at 0x20 and a 72-bit register
/// at 0x40, all under `policy`; every callback counts its calls.
fn device(
    policy: TransactionPolicy,
) -> Result<(RegisterMap<Beats>, RegView<u64, Beats>, RegView<WideValue<128>, Beats>, RegView<WideValue<72>, Beats>), Error> {
    let mut map = RegisterMap::<Beats>::new(0x100, "TXN")?;
    let split = map.create_reg::<u64, 0>(RegDesc::new("SPLIT", 0x10, 64).transaction(policy), None)?;
    let wide = map.create_reg::<WideValue<128>, 0>(RegDesc::new("WIDE", 0x20, 128).transaction(policy), None)?;
    let odd = map.create_reg::<WideValue<72>, 0>(RegDesc::new("ODD", 0x40, 72).transaction(policy), None)?;
    // Every callback counts its calls.
    fn count<T: register_framework::RegisterValue, const RANK: usize>(view: &RegView<T, Beats, RANK>) {
        view.try_on_read(|ctx: &mut Beats, _value: T, _info| {
            ctx.reads += 1;
            Ok(None)
        })
        .unwrap();
        view.try_on_write(|ctx: &mut Beats, _old: T, _info| {
            ctx.writes += 1;
            Ok(())
        })
        .unwrap();
        view.on_read_complete(|ctx: &mut Beats, _value: T, _info| ctx.completed += 1);
    }
    count(&split);
    count(&wide);
    count(&odd);
    map.finish()?;
    Ok((map, split, wide, odd))
}

const LOW: u64 = 0x1122_3344;
const HIGH: u64 = 0xaabb_ccdd;
const WHOLE: u64 = HIGH << 32 | LOW;

fn word(map: &RegisterMap<Beats>, ctx: &mut Beats, address: u64, size: u8) -> RegData {
    map.try_mmio_read_sized(ctx, address, size).value
}

fn put(map: &RegisterMap<Beats>, ctx: &mut Beats, address: u64, value: u64, size: u8) -> RegMemTxResult {
    map.mmio_write_sized(ctx, address, value, size).result
}

fn status(map: &RegisterMap<Beats>, ctx: &mut Beats, address: u64, size: u8) -> RegMemTxResult {
    map.try_mmio_read_sized(ctx, address, size).result
}

#[test]
fn low_to_high_writes_commit_with_the_top_beat() {
    let (map, split, wide, _) = device(TransactionPolicy::LOW_TO_HIGH).unwrap();
    let mut ctx = Beats::default();

    // The low beat is staged: storage and callbacks wait for the commit.
    assert_eq!(put(&map, &mut ctx, 0x10, LOW, 4), RegMemTxResult::Ok);
    assert_eq!((split.read(), ctx.writes), (0, 0));
    assert_eq!(put(&map, &mut ctx, 0x14, HIGH, 4), RegMemTxResult::Ok);
    assert_eq!((split.read(), ctx.writes), (WHOLE, 1));

    // A whole-register beat is a transaction of one beat.
    assert_eq!(put(&map, &mut ctx, 0x10, 0x5566_7788_99aa_bbcc, 8), RegMemTxResult::Ok);
    assert_eq!((split.read(), ctx.writes), (0x5566_7788_99aa_bbcc, 2));

    // The top beat alone commits only what was staged.
    assert_eq!(put(&map, &mut ctx, 0x14, 0x1234_5678, 4), RegMemTxResult::Ok);
    assert_eq!((split.read(), ctx.writes), (0x1234_5678_99aa_bbcc, 3));

    // A wide register stages as many beats as it has words.
    let words = [0x0102_0304_0506_0708, 0x1112_1314_1516_1718];
    assert_eq!(put(&map, &mut ctx, 0x20, words[0], 8), RegMemTxResult::Ok);
    assert_eq!(wide.read().0[0], 0);
    assert_eq!(put(&map, &mut ctx, 0x28, words[1], 8), RegMemTxResult::Ok);
    assert_eq!((wide.read().0[0], wide.read().0[1], ctx.writes), (words[0], words[1], 4));
}

#[test]
fn high_to_low_writes_commit_with_the_low_beat() {
    let (map, split, _, _) = device(TransactionPolicy::HIGH_TO_LOW).unwrap();
    let mut ctx = Beats::default();
    assert_eq!(put(&map, &mut ctx, 0x14, HIGH, 4), RegMemTxResult::Ok);
    assert_eq!((split.read(), ctx.writes), (0, 0));
    assert_eq!(put(&map, &mut ctx, 0x10, LOW, 4), RegMemTxResult::Ok);
    assert_eq!((split.read(), ctx.writes), (WHOLE, 1));

    // The low beat alone commits only what was staged.
    assert_eq!(put(&map, &mut ctx, 0x10, 0x5566_7788, 4), RegMemTxResult::Ok);
    assert_eq!((split.read(), ctx.writes), (HIGH << 32 | 0x5566_7788, 2));
}

#[test]
fn low_to_high_reads_snapshot_at_the_low_beat() {
    let (map, split, wide, _) = device(TransactionPolicy::LOW_TO_HIGH).unwrap();
    let mut ctx = Beats::default();
    split.write(WHOLE);
    assert_eq!(word(&map, &mut ctx, 0x10, 4), LOW);
    assert_eq!((ctx.reads, ctx.completed), (1, 0));

    // The register may change in between: the beats share the snapshot.
    split.write(0);
    assert_eq!(word(&map, &mut ctx, 0x14, 4), HIGH);
    assert_eq!((ctx.reads, ctx.completed), (1, 1));

    // A beat without a start is unsupported.
    assert_eq!(status(&map, &mut ctx, 0x14, 4), RegMemTxResult::Unsupported);
    assert_eq!((ctx.reads, ctx.completed), (1, 1));

    // Every start reads the register again.
    split.write(WHOLE);
    assert_eq!(word(&map, &mut ctx, 0x10, 4), LOW);
    assert_eq!(word(&map, &mut ctx, 0x10, 4), LOW);
    assert_eq!((ctx.reads, ctx.completed), (3, 1));
    assert_eq!(word(&map, &mut ctx, 0x14, 4), HIGH);
    assert_eq!((ctx.reads, ctx.completed), (3, 2));

    // Four beats of a wide register share one read; the last completes it.
    wide.write(WideValue::from_words(&[0x11, 0x22]));
    assert_eq!((word(&map, &mut ctx, 0x20, 4), word(&map, &mut ctx, 0x24, 4)), (0x11, 0));
    assert_eq!((ctx.reads, ctx.completed), (4, 2));
    assert_eq!((word(&map, &mut ctx, 0x28, 4), word(&map, &mut ctx, 0x2c, 4)), (0x22, 0));
    assert_eq!((ctx.reads, ctx.completed), (4, 3));
}

#[test]
fn high_to_low_reads_snapshot_at_the_top_beat() {
    let (map, split, _, _) = device(TransactionPolicy::HIGH_TO_LOW).unwrap();
    let mut ctx = Beats::default();
    split.write(WHOLE);
    assert_eq!(status(&map, &mut ctx, 0x10, 4), RegMemTxResult::Unsupported);
    assert_eq!(word(&map, &mut ctx, 0x14, 4), HIGH);
    assert_eq!((ctx.reads, ctx.completed), (1, 0));
    assert_eq!(word(&map, &mut ctx, 0x10, 4), LOW);
    assert_eq!((ctx.reads, ctx.completed), (1, 1));
    assert_eq!(status(&map, &mut ctx, 0x10, 4), RegMemTxResult::Unsupported);
}

#[test]
fn native_only_registers_serve_whole_aligned_words() {
    let (map, split, wide, _) = device(TransactionPolicy::NATIVE_ONLY).unwrap();
    let mut ctx = Beats::default();
    split.write(WHOLE);
    assert_eq!(status(&map, &mut ctx, 0x10, 4), RegMemTxResult::Unsupported);
    assert_eq!(put(&map, &mut ctx, 0x14, 0, 4), RegMemTxResult::Unsupported);
    // The gap behind the register is unmapped.
    assert_eq!(status(&map, &mut ctx, 0x18, 8), RegMemTxResult::DecodeError);
    assert_eq!(word(&map, &mut ctx, 0x10, 8), WHOLE);
    assert_eq!((ctx.reads, ctx.completed), (1, 1));

    // Each word of a wide register is read and written on its own.
    assert_eq!(put(&map, &mut ctx, 0x28, 7, 8), RegMemTxResult::Ok);
    assert_eq!((wide.read().0[0], wide.read().0[1], ctx.writes, ctx.completed), (0, 7, 1, 1));
    assert_eq!(status(&map, &mut ctx, 0x24, 8), RegMemTxResult::Unsupported);
}

#[test]
fn the_top_word_of_an_odd_width_register_uses_its_exact_tail() {
    let (map, _, _, odd) = device(TransactionPolicy::NATIVE_ONLY).unwrap();
    let mut ctx = Beats::default();
    // Nine bytes: `0x01_0203_0405_0607_0809`.
    odd.write(WideValue::from_words(&[0x0203_0405_0607_0809, 0x01]));
    assert_eq!(word(&map, &mut ctx, 0x40, 8), 0x0203_0405_0607_0809);
    assert_eq!(word(&map, &mut ctx, 0x48, 1), 0x01);
    assert_eq!(status(&map, &mut ctx, 0x48, 8), RegMemTxResult::Unsupported);

    assert_eq!(put(&map, &mut ctx, 0x48, 0xff00_0000_0000_0001, 8), RegMemTxResult::Unsupported);
    assert_eq!(put(&map, &mut ctx, 0x48, 0x01, 1), RegMemTxResult::Ok);
    assert_eq!((word(&map, &mut ctx, 0x48, 1), odd.read().0[1]), (1, 1));
}

#[test]
fn reset_drops_in_flight_transactions() {
    let (map, split, _, _) = device(TransactionPolicy::LOW_TO_HIGH).unwrap();
    let mut ctx = Beats::default();
    split.write(WHOLE);
    assert_eq!(word(&map, &mut ctx, 0x10, 4), LOW);
    assert_eq!(map.reset_all(), 3);
    assert_eq!(status(&map, &mut ctx, 0x14, 4), RegMemTxResult::Unsupported);
    assert_eq!((ctx.reads, ctx.completed), (1, 0));
}

#[test]
fn latching_reads_return_the_neighbor_window() {
    // A low beat latches the window above it for the next beat.
    let (map, split, _, _) = device(TransactionPolicy::LATCH_HIGH_ON_LOW_READ).unwrap();
    let mut ctx = Beats::default();
    split.write(WHOLE);
    assert_eq!(word(&map, &mut ctx, 0x10, 4), LOW);
    split.write(0);
    assert_eq!(word(&map, &mut ctx, 0x14, 4), HIGH);
    assert_eq!(word(&map, &mut ctx, 0x14, 4), 0);
    assert_eq!((ctx.reads, ctx.completed), (3, 3));

    // A top beat latches the window below it for the next beat.
    let (map, split, _, _) = device(TransactionPolicy::LATCH_LOW_ON_HIGH_READ).unwrap();
    let mut ctx = Beats::default();
    split.write(WHOLE);
    assert_eq!(word(&map, &mut ctx, 0x14, 4), HIGH);
    split.write(0);
    assert_eq!(word(&map, &mut ctx, 0x10, 4), LOW);
    assert_eq!(word(&map, &mut ctx, 0x10, 4), 0);
}

#[test]
fn the_value_on_read_returns_reaches_every_beat() {
    let mut map = RegisterMap::<Beats>::new(0x100, "SOURCE").unwrap();
    let split = map.create_reg::<u64, 0>(RegDesc::new("SPLIT", 0x10, 64).transaction(TransactionPolicy::LOW_TO_HIGH), None).unwrap();
    split
        .try_on_read(|ctx: &mut Beats, _value: u64, _info| {
            ctx.reads += 1;
            Ok(Some(0xaabb_ccdd_1122_3344))
        })
        .unwrap();
    split.on_read_complete(|ctx: &mut Beats, _value: u64, _info| ctx.completed += 1);
    map.finish().unwrap();
    let mut ctx = Beats::default();
    split.write(0x5555_5555_5555_5555);

    // Both beats return what `on_read` produced; storage keeps its value.
    assert_eq!((word(&map, &mut ctx, 0x10, 4), word(&map, &mut ctx, 0x14, 4)), (LOW, HIGH));
    assert_eq!((split.read(), ctx.reads, ctx.completed), (0x5555_5555_5555_5555, 1, 1));
}

#[test]
fn a_failing_on_read_skips_the_completion() {
    let mut map = RegisterMap::<Beats>::new(0x100, "FAILING").unwrap();
    let split = map.create_reg::<u64, 0>(RegDesc::new("SPLIT", 0x10, 64).transaction(TransactionPolicy::LOW_TO_HIGH), None).unwrap();
    split
        .try_on_read(|ctx: &mut Beats, _value: u64, _info| {
            ctx.reads += 1;
            Err(Error::new(register_framework::ErrorKind::Callback, "model unavailable"))
        })
        .unwrap();
    split.on_read_complete(|ctx: &mut Beats, _value: u64, _info| ctx.completed += 1);
    map.finish().unwrap();
    let mut ctx = Beats::default();
    split.write(WHOLE);

    // The start beat returns the callback magic; the beats still share the snapshot.
    assert_eq!((word(&map, &mut ctx, 0x10, 4), ctx.reads), (0, 1));
    assert_eq!(word(&map, &mut ctx, 0x14, 4), 0);
    assert_eq!((ctx.reads, ctx.completed), (1, 0));
}

#[test]
fn an_eight_byte_access_needs_a_register_that_holds_it() {
    let mut map = RegisterMap::<()>::new(0x100, "SMALL").unwrap();
    let half = map.create_reg::<u16, 0>(RegDesc::new("HALF", 0x10, 16), None).unwrap();
    map.finish().unwrap();

    // Below 64 bits every beat is independent.
    assert!(map.write_sized(0x10, 0x3412, 2).success());
    assert_eq!((map.read_sized(0x10, 1), map.read_sized(0x11, 1), half.read()), (0x12, 0x34, 0x3412));

    // Three bytes are not a size, an unaligned 8-byte access is unsupported
    // and an 8-byte access leaves the register's lookup word.
    assert_eq!(map.try_read_sized(0x10, 3).result, RegMemTxResult::Unsupported);
    assert_eq!(map.try_read_sized(0x11, 2).result, RegMemTxResult::Unsupported);
    assert_eq!(map.try_read_sized(0x12, 8).result, RegMemTxResult::Unsupported);
    assert_eq!(map.try_read_sized(0x10, 8).result, RegMemTxResult::Unsupported);
}
