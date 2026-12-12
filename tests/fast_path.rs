//! Ports `tests/fast_path.cpp`: the fast paths and the generic engine agree,
//! with fixed callback bindings, typed access info, mapped indices and
//! identities.

mod common;

use common::{device, fields_layout, random, Fields, Seen, A, B, C, ENCODED_XOR, R, SIZE};
use register_framework::{
    address_space, view, Error, ErrorKind, RegAccessInfo, RegMemTxResult, RegisterMap, REG_READ_CALLBACK_ERROR_MAGIC,
};

/// Registers the random loop touches, in bytes from the view base.
const OFFSETS: [u64; 16] = [0, 4, 8, 12, 16, 20, 32, 36, 40, 48, 64, 72, 80, 88, 96, 255];

fn nothing<Ctx>(_: &mut RegisterMap<Ctx>, _: &R<Ctx>) -> Result<(), Error> {
    Ok(())
}

#[test]
fn fast_and_generic_engines_are_equivalent() {
    let (fast, regs) = device::<()>("FAST", true, nothing).unwrap();
    // An unfinalized map always takes the generic engine; a finished one keeps
    // its fast paths even with a global hook.
    let generic = device::<()>("GENERIC", false, |map, _| map.set_pre_access(|_: &mut (), _: &RegAccessInfo| {})).unwrap().0;
    let hooked = device::<()>("HOOKED", true, |map, _| map.set_pre_access(|_: &mut (), _: &RegAccessInfo| {})).unwrap().0;

    let mut seed = 0x9876_5432_10ab_cdef;
    for _ in 0..15_000 {
        let n = random(&mut seed);
        let address = [A, B, C][(n % 3) as usize] + OFFSETS[((n >> 8) % 16) as usize] + (n >> 16) % 4;
        let width = 1u8 << ((n >> 24) % 4);
        let expected = generic.write_sized(address, n, width).result;
        assert_eq!(fast.write_sized(address, n, width).result, expected, "write {address:#x} x{width}");
        assert_eq!(hooked.write_sized(address, n, width).result, expected, "write {address:#x} x{width}");
        let expected = generic.try_read_sized(address, width);
        assert_eq!(fast.try_read_sized(address, width), expected, "read {address:#x} x{width}");
        assert_eq!(hooked.try_read_sized(address, width), expected, "read {address:#x} x{width}");
    }

    // The typed views share the storage the buses see.
    assert!(fast.write(A + 40, 0x1234_5678).success());
    assert_eq!(regs.codec.read().0, 0x1234_5678 ^ ENCODED_XOR);
    assert_eq!(fast.read(B + 40), 0x1234_5678);
    regs.value.write(5);
    assert_eq!(fast.read(A), 5);
    regs.value.reset();
    assert_eq!(fast.read(A), 0);
    // The other two engines saw the same random traffic.
    assert_eq!(generic.try_read_sized(B + 40, 4), hooked.try_read_sized(B + 40, 4));
    assert_eq!(generic.try_read_sized(A, 4).value, hooked.try_read_sized(A, 4).value);
}

/// Callback state of the default-layout equivalence.
#[derive(Default)]
struct Legacy {
    fail_read: bool,
    events: Vec<Seen>,
}

/// `reg::RegisterBank<R>(reg::space(0x100).name(name))`: every register at its
/// own offset, bound as in `legacy_scalar_equivalence`.
fn legacy(finish: bool) -> (RegisterMap<Legacy>, R<Legacy>) {
    let mut map = RegisterMap::<Legacy>::new(0x100, "LEGACY").unwrap();
    let regs = R::new(&mut map, None).unwrap();
    map.apply_layout(&address_space("ROOT").map(&view("R", 0x100).map_entity(&regs, 0, 0), 0, 0)).unwrap();
    let array = regs.array.clone();
    let captured = array.clone();
    array.on_write(move |ctx: &mut Legacy, _old: u32, info| {
        ctx.events.push(Seen::new(info));
        let element = captured.at_element(info.index.linear() as usize);
        element.write(element.read() + 1);
    });
    array
        .try_on_read(|ctx: &mut Legacy, value: u32, info| {
            ctx.events.push(Seen::new(info));
            if ctx.fail_read {
                return Err(Error::new(ErrorKind::Callback, "read source failure"));
            }
            Ok(Some(value ^ 0x55))
        })
        .unwrap();
    array.on_read_complete(|ctx: &mut Legacy, _value: u32, info| ctx.events.push(Seen::new(info)));
    regs.mask.on_write(|ctx: &mut Legacy, _old: u32, info| ctx.events.push(Seen::new(info)));
    if finish {
        map.finish().unwrap();
    }
    (map, regs)
}

#[test]
fn default_layout_engines_report_the_same_access_info() {
    let (fast, regs) = legacy(true);
    let (generic, _) = legacy(false);
    const OFFSETS: [u64; 19] = [0, 4, 8, 12, 16, 20, 32, 36, 40, 48, 64, 72, 80, 88, 68, 95, 96, 255, 256];
    let mut seed = 0x0123_4567_89ab_cdef;
    let (mut fast_ctx, mut generic_ctx) = (Legacy::default(), Legacy::default());
    for k in 0..900u64 {
        fast_ctx.fail_read = k % 17 == 0;
        generic_ctx.fail_read = fast_ctx.fail_read;
        let value = random(&mut seed);
        let address = OFFSETS[(value % OFFSETS.len() as u64) as usize];
        let width = 1u8 << ((value >> 9) % 4);
        let expected = generic.mmio_write_sized(&mut generic_ctx, address, value, width).result;
        assert_eq!(fast.mmio_write_sized(&mut fast_ctx, address, value, width).result, expected, "write {address:#x} x{width}");
        let expected = generic.try_mmio_read_sized(&mut generic_ctx, address, width);
        assert_eq!(fast.try_mmio_read_sized(&mut fast_ctx, address, width), expected, "read {address:#x} x{width}");
        assert_eq!(fast_ctx.events, generic_ctx.events, "events of step {k}");
        fast_ctx.events.clear();
        generic_ctx.events.clear();
    }
    // Callable state and native storage remain mutable after finish.
    assert!(fast.mmio_write_sized(&mut fast_ctx, 72, 0x1234_5678, 4).success());
    assert!(generic.mmio_write_sized(&mut generic_ctx, 72, 0x1234_5678, 4).success());
    assert_eq!(regs.array.at(1).read(), 0x1234_5679);
    let expected = 0x1234_5679 ^ 0x55;
    assert_eq!(fast.mmio_read_sized(&mut fast_ctx, 72, 4), expected);
    assert_eq!(generic.mmio_read_sized(&mut generic_ctx, 72, 4), expected);
    assert_eq!(fast_ctx.events, generic_ctx.events);
}

#[test]
fn unfinished_maps_and_unmapped_addresses_fail_cleanly() {
    // No layout before finish: every access fails to decode.
    let mut map = RegisterMap::<()>::new(0x200, "EMPTY").unwrap();
    let _ = R::new(&mut map, None).unwrap();
    assert_eq!(map.try_read_sized(0, 4).result, RegMemTxResult::DecodeError);
    assert_eq!(map.try_read_sized(0, 3).result, RegMemTxResult::Unsupported);
    assert!(!map.is_finished());
    map.finish().unwrap();
    assert!(map.is_finished());
    assert_eq!(map.read(0x10), 0);
    assert_eq!(map.try_read_sized(0x100, 4).result, RegMemTxResult::DecodeError);
}

#[test]
fn storage_round_trips_through_every_bus() {
    let (map, regs) = device::<()>("STORAGE", true, nothing).unwrap();
    assert_eq!(map.read(A), 0);
    assert!(map.write(A, 42).success());
    assert_eq!((map.read(A), map.read(B), regs.value.read()), (42, 42, 42));

    // The third bus ignores writes.
    assert_eq!(map.write(C, 7).result, RegMemTxResult::Ignored);
    assert_eq!(map.read(C), 42);

    // A write mask keeps the other bytes, and a custom raw type encodes storage.
    assert!(map.write(A + 4, 0x1234_5678).success());
    assert_eq!(map.read(A + 4), 0x1234_5678 & 0x00ff_00ff);
    assert!(map.write(A + 40, 0x1234_5678).success());
    assert_eq!(regs.codec.read().0, 0x1234_5678 ^ ENCODED_XOR);

    // Only 1, 2, 4 and 8 byte lanes at their natural alignment are legal.
    assert_eq!(map.try_read_sized(A, 3).result, RegMemTxResult::Unsupported);
    assert_eq!(map.try_read_sized(A + 1, 4).result, RegMemTxResult::Unsupported);
    assert_eq!(map.try_read_sized(A + 2, 8).result, RegMemTxResult::Unsupported);
}

#[test]
fn resolve_address_reports_the_canonical_bus() {
    let (map, _) = device::<()>("RESOLVE", true, nothing).unwrap();
    assert_eq!(map.resolve_address(B + 72, 4).unwrap(), A + 72);
    assert_eq!(map.resolve_address(C + 72, 4).unwrap(), A + 72);
    assert_eq!(map.resolve_address(A + 72, 4).unwrap(), A + 72);
    assert_eq!(map.resolve_address(A + 3, 4).unwrap_err().kind, ErrorKind::Unsupported);
    assert_eq!(map.resolve_address(A, 3).unwrap_err().kind, ErrorKind::Unsupported);
}

/// Callback state of `callback_state_and_frames`.
#[derive(Default)]
struct Frames {
    calls: u32,
    observed: u32,
    complete: u32,
    info_ok: bool,
    seen: Option<Seen>,
}

impl Frames {
    fn new() -> Self {
        Self { info_ok: true, ..Self::default() }
    }
}

#[test]
fn callbacks_keep_state_and_see_every_frame() {
    let (map, _) = device("FRAMES", true, |_, regs| {
        regs.value.write(100);
        regs.value.on_read(|ctx: &mut Frames, candidate: u32, info| {
            ctx.info_ok &= candidate == 100
                && info.is_read()
                && info.stored_before == 100
                && info.stored_after == 100
                && info.index.linear() == 0
                && info.request_index.linear() == 0
                && !info.has_identity()
                && info.access_group.is_empty()
                && !info.is_wide();
            ctx.seen = Some(Seen::new(info));
            ctx.calls += 1;
            Some(ctx.calls)
        });
        regs.mask.on_write(|ctx: &mut Frames, _old: u32, _info| ctx.observed += 1);
        Ok(())
    })
    .unwrap();

    let mut ctx = Frames::new();
    assert_eq!(map.mmio_read_sized(&mut ctx, A, 1), 1);
    assert_eq!(map.mmio_read(&mut ctx, B), 2);
    assert_eq!(map.mmio_read_sized(&mut ctx, A, 2), 3);
    assert!(ctx.info_ok);
    let seen = ctx.seen.as_ref().unwrap();
    assert_eq!((seen.address, seen.size, seen.bus_mask), (A, 2, 0xffff));

    assert_eq!(map.mmio_read(&mut ctx, B), 4);
    let seen = ctx.seen.as_ref().unwrap();
    assert!(ctx.info_ok);
    assert_eq!(
        (seen.address, seen.size, seen.bus_mask, seen.register_width_bits, seen.raw_data),
        (B, 4, 0xffff_ffff, 32, 0)
    );

    // A snapshot taken by an earlier callback keeps its own values.
    let earlier = ctx.seen.clone().unwrap();
    assert_eq!(map.mmio_read(&mut ctx, A), 5);
    assert_eq!(map.mmio_read(&mut ctx, B), 6);
    assert_eq!((ctx.seen.as_ref().unwrap().address, earlier.address), (B, B));

    map.mmio_write_sized(&mut ctx, A + 4, 1, 1);
    assert_eq!(ctx.observed, 1);
    map.mmio_write(&mut ctx, B + 4, 2);
    assert_eq!(ctx.observed, 2);
    map.mmio_write_sized(&mut ctx, A + 4, 3, 2);
    assert_eq!(ctx.observed, 3);

    // `on_read_complete` sees the value `on_read` produced.
    let (late, _) = device("COMPLETE", true, |_, regs| {
        regs.value.on_read(|_: &mut Frames, _value: u32, _info| Some(77));
        regs.value.on_read_complete(|ctx: &mut Frames, value: u32, info| {
            if value == 77 && info.stored_after == 0 && info.size == 4 {
                ctx.complete += 1;
            }
        });
        Ok(())
    })
    .unwrap();
    let mut ctx = Frames::new();
    assert_eq!(late.mmio_read(&mut ctx, A), 77);
    assert_eq!(ctx.complete, 1);
    assert_eq!(late.mmio_read(&mut ctx, B), 77);
    assert_eq!(ctx.complete, 2);
}

/// State of `fixed_bindings`.
#[derive(Default)]
struct Fixed {
    pre: u32,
    writes: u32,
    reads: u32,
    completed: u32,
    info_ok: bool,
    pre_enabled: bool,
    observe_write: bool,
    observe_read: bool,
    reject: bool,
}

#[test]
fn bindings_are_fixed_at_finish_and_their_state_stays_live() {
    let (map, regs) = device("FIXED", true, |map, regs| {
        let value = regs.value.clone();
        let pre_value = value.clone();
        map.try_set_pre_access(move |ctx: &mut Fixed, info| {
            if ctx.reject {
                return Err(Error::new(ErrorKind::Callback, "reject").with_result(RegMemTxResult::Ignored));
            }
            if ctx.pre_enabled {
                ctx.pre += 1;
                ctx.info_ok &= info.stored_before == 5;
                pre_value.write(10);
            }
            Ok(())
        })?;
        value.on_write(|ctx: &mut Fixed, old: u32, info| {
            if !ctx.observe_write {
                return;
            }
            ctx.writes += 1;
            ctx.info_ok &= old == 11 && info.stored_before == 11 && info.stored_after == 12;
        });
        let read_value = value.clone();
        value
            .try_on_read(move |ctx: &mut Fixed, candidate: u32, _info| {
                if ctx.observe_read {
                    ctx.reads += 1;
                    ctx.info_ok &= candidate == 12;
                    read_value.write(42);
                }
                Ok(None)
            })
            .unwrap();
        value.on_read_complete(|ctx: &mut Fixed, response: u32, _info| {
            if ctx.observe_read {
                ctx.completed += 1;
                ctx.info_ok &= response == 12;
            }
        });
        Ok(())
    })
    .unwrap();

    let mut ctx = Fixed { info_ok: true, pre_enabled: true, ..Fixed::default() };
    regs.value.write(5);
    assert_eq!(map.mmio_read(&mut ctx, A), 10);
    assert_eq!((ctx.pre, ctx.info_ok), (1, true));

    // The flags the callbacks read live in the device, not in the binding.
    ctx.pre_enabled = false;
    assert!(map.mmio_write(&mut ctx, B, 11).success());
    assert_eq!(ctx.pre, 1);
    ctx.observe_write = true;
    assert!(map.mmio_write(&mut ctx, A, 12).success());
    assert_eq!((ctx.writes, ctx.info_ok), (1, true));
    ctx.observe_read = true;
    assert_eq!(map.mmio_read(&mut ctx, B), 12);
    assert_eq!((regs.value.read(), ctx.reads, ctx.completed, ctx.info_ok), (42, 1, 1, true));

    // A failing hook ends the access before the register changes.
    ctx.reject = true;
    assert_eq!(map.mmio_write(&mut ctx, A, 99).result, RegMemTxResult::Ignored);
    assert_eq!((regs.value.read(), ctx.writes), (42, 1));

    // Nothing can be bound once the map is finished.
    let mut map = map;
    assert_eq!(map.set_pre_access(|_: &mut Fixed, _: &RegAccessInfo| {}).unwrap_err().kind, ErrorKind::Configuration);
    assert_eq!(regs.value.try_on_read(|_: &mut Fixed, _: u32, _| Ok(None::<u32>)).err().unwrap().kind, ErrorKind::Configuration);
    assert_eq!(regs.value.try_on_write(|_: &mut Fixed, _: u32, _| Ok(())).err().unwrap().kind, ErrorKind::Configuration);
}

#[derive(Default)]
struct Counted {
    completed: u32,
}

#[test]
fn callback_errors_do_not_fail_the_access() {
    let (map, regs) = device("ERRORS", true, |_, regs| {
        regs.value
            .try_on_write(|_: &mut Counted, _old: u32, _info| Err(Error::new(ErrorKind::Callback, "write event")))
            .unwrap();
        regs.value
            .try_on_read(|_: &mut Counted, _value: u32, _info| Err(Error::new(ErrorKind::Callback, "read source")))
            .unwrap();
        regs.value.on_read_complete(|ctx: &mut Counted, _value: u32, _info| ctx.completed += 1);
        Ok(())
    })
    .unwrap();
    let mut ctx = Counted::default();

    // `on_write` only observes: the write completes.
    assert_eq!(map.mmio_write(&mut ctx, A, 7).result, RegMemTxResult::Ok);
    assert_eq!(regs.value.read(), 7);

    // A failing `on_read` returns the callback magic and skips `on_read_complete`.
    let read = map.try_mmio_read_sized(&mut ctx, A, 4);
    assert_eq!((read.result, read.value), (RegMemTxResult::Ok, REG_READ_CALLBACK_ERROR_MAGIC));
    assert_eq!(ctx.completed, 0);
}

/// State of the access-group tests: `shift` feeds every resolver.
#[derive(Default)]
struct Mapping {
    shift: u32,
    saved: Option<Seen>,
    captured: bool,
    plain: Option<Seen>,
}

fn with_fields(
    name: &str,
    finish: bool,
    make: impl FnOnce(&mut RegisterMap<Mapping>, &Fields<Mapping>) -> Result<(), Error>,
) -> Result<(RegisterMap<Mapping>, common::Fields<Mapping>), Error> {
    let mut map = RegisterMap::<Mapping>::new(SIZE, name)?;
    let regs = Fields::new(&mut map, None)?;
    map.apply_layout(&fields_layout(&regs))?;
    regs.install(&mut map)?;
    common::bind_fields!(&mut map, shift);
    make(&mut map, &regs)?;
    if finish {
        map.finish()?;
    }
    Ok((map, regs))
}

#[test]
fn access_info_keeps_sixteen_index_fields() {
    let (map, regs) = with_fields("FIELDS", true, |_, regs| {
        regs.table.on_write(|ctx: &mut Mapping, _old: u32, info| {
            ctx.saved = Some(Seen::new(info));
            ctx.captured = true;
        });
        regs.plain.on_write(|ctx: &mut Mapping, _old: u32, info| ctx.plain = Some(Seen::new(info)));
        Ok(())
    })
    .unwrap();
    let mut ctx = Mapping { shift: 1, ..Mapping::default() };

    assert!(map.mmio_write_sized(&mut ctx, A, 123, 4).success());
    assert!(ctx.captured);
    assert_eq!(regs.table.at(1).read(), 123);
    let first = ctx.saved.clone().unwrap();

    assert!(map.mmio_write_sized(&mut ctx, A + 4, 456, 4).success());
    let second = ctx.saved.clone().unwrap();
    // An earlier snapshot is unaffected by the later access.
    assert_eq!(first.indices.logical, vec![Some(0); 16]);
    assert_eq!(first.indices.mapped, vec![Some(1); 16]);
    assert_eq!(second.indices.logical, vec![Some(1); 16]);
    assert_eq!(second.indices.mapped, vec![Some(2); 16]);
    assert_eq!(regs.table.at(2).read(), 456);

    // A register outside the group carries no index fields.
    assert!(map.mmio_write_sized(&mut ctx, A + 32, 7, 4).success());
    let plain = ctx.plain.clone().unwrap();
    assert_eq!(plain.indices.logical, vec![None; 16]);
    assert_eq!(plain.indices.mapped, vec![None; 16]);
    assert!(plain.access_group.is_empty());

    // Later accesses keep the snapshots taken before them.
    assert!(map.mmio_write_sized(&mut ctx, A + 8, 8, 4).success());
    let third = ctx.saved.clone().unwrap();
    assert_eq!(third.indices.mapped, vec![Some(3); 16]);
    assert_eq!(first.indices.mapped, vec![Some(1); 16]);
    assert_eq!(regs.table.at(3).read(), 8);
}
