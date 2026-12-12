use std::cell::{Cell, OnceCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::{Rc, Weak};

use register_framework::*;

#[test]
fn expired_handles_and_wrong_contexts_fail_without_dangling_access() {
    let mut map = RegisterMap::<()>::new(32, "").unwrap();
    let register = map.create_reg::<u32, 0>(RegDesc::new("R", 0, 32), None).unwrap();
    let reference = EntityRef::new(&register);
    let wrong = catch_unwind(AssertUnwindSafe(|| RegView::<u32, Vec<u8>>::adopt(reference)));
    assert!(wrong.is_err());
    let view = view("bad", 32)
        .map_register(&register, 0, 0)
        .pre_access(|ctx: &mut Vec<u8>, _| ctx.push(1));
    assert!(map.apply_layout(&address_space("bad").map(&view, 0, 0)).is_err());
    assert!(register.try_on_read_value(|_, _| Err(Error::device("unused"))).is_ok());
    drop(map);
    assert!(!register.is_alive());
    assert!(catch_unwind(AssertUnwindSafe(|| register.raw())).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| register.write(1))).is_err());
    assert!(register.try_on_read_value(|_, _| Err(Error::device("unused"))).is_err());
}

#[derive(Clone, Copy)]
struct BadValue;
impl RegisterValue for BadValue {
    type Raw = u64;
    const BITS: usize = 32;
    fn from_raw(_: u64) -> Self { Self }
    fn into_raw(self) -> u64 { 0 }
}

#[test]
fn register_value_and_raw_widths_must_agree() {
    let mut map = RegisterMap::<()>::new(32, "D").unwrap();
    assert!(map.create_reg::<BadValue, 0>(RegDesc::new("BAD", 0, 32), None).is_err());
}

#[test]
fn over_aligned_zst_callbacks_are_callable() {
    #[repr(align(64))]
    struct Aligned;
    let zst = Aligned;
    let calls = Rc::new(Cell::new(0));
    let observed = calls.clone();
    let mut map = RegisterMap::<()>::new(32, "D").unwrap();
    let register = map.create_reg::<u32, 0>(RegDesc::new("R", 0, 32), None).unwrap();
    register.on_read_value(move |_, value| {
        let _ = &zst;
        observed.set(observed.get() + 1);
        Some(value)
    });
    map.finish().unwrap();
    assert_eq!(map.read(0), 0);
    assert_eq!(calls.get(), 1);
}

#[test]
fn nested_wide_callbacks_do_not_invalidate_transaction_slots() {
    let mut map = RegisterMap::<()>::new(128, "D").unwrap();
    let array = map.create_reg::<u64, 1>(
        RegDesc::new("A", 0, 64).array(&[8], &[8]).transaction(TransactionPolicy::LOW_TO_HIGH),
        None,
    ).unwrap();
    let owner = Rc::new(OnceCell::<Weak<RegisterMap<()>>>::new());
    let callback_owner = owner.clone();
    array.on_read(move |_, value: u64, info| {
        if info.index.linear() == 0 {
            let map = callback_owner.get().unwrap().upgrade().unwrap();
            for index in 1..8 {
                assert!(map.write(index * 8, index).success());
            }
        }
        Some(value)
    });
    map.finish().unwrap();
    let map = Rc::new(map);
    owner.set(Rc::downgrade(&map)).unwrap();
    assert_eq!(map.read(0), 0);
    assert_eq!(map.read(4), 0);
    for index in 1..8u64 {
        assert!(map.write(index * 8 + 4, 0).success());
        assert_eq!(array.at(index as usize).read(), index);
    }
}

#[test]
fn nested_repeat_identity_and_irregular_slice_decode_correctly() {
    let mut map = RegisterMap::<Vec<u32>>::new(128, "DEV").unwrap();
    let a = map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32).reset(11), None).unwrap();
    let b = map.create_reg::<u32, 0>(RegDesc::new("B", 4, 32).reset(22), None).unwrap();
    let regs = [a, b];
    let root = address_space("ROOT").map_repeat("r", 0, repeat(2).stride(64), |i| {
        view("parent", 64).map(
            &view("child", 16).map_register(&regs[i], 0, 0).identity(9, IdentityRemapMode::RedirectBank),
            0,
            0,
        )
    }, 0);
    map.apply_layout(&root).unwrap();
    map.set_identity_resolver(|ids, request| {
        ids.push(request.request_id);
        Ok(request.request_id ^ 1)
    }).unwrap();
    map.finish().unwrap();
    let mut ids = vec![];
    assert_eq!(map.try_mmio_read_sized(&mut ids, 0, 4).value, 22);
    assert_eq!(map.try_mmio_read_sized(&mut ids, 64, 4).value, 11);
    assert_eq!(ids, [0, 1]);

    let mut map = RegisterMap::<()>::new(128, "DEV").unwrap();
    let array = map.create_reg::<u32, 2>(RegDesc::new("A", 0, 32).array(&[2, 2], &[16, 4]), None).unwrap();
    array.at2(1, 0).write(99);
    let slice = array.subspan(0, Some(3));
    map.apply_layout(&address_space("ROOT").map(&view("parent", 64).map_register(&slice, 0, 0), 0, 0)).unwrap();
    map.finish().unwrap();
    assert_eq!(map.try_read_sized(8, 4).result, RegMemTxResult::DecodeError);
    assert_eq!(map.try_read_sized(16, 4).value, 99);
}

reg_access_fields! {
    pub I: FieldKey<ITag, u32> = "i";
    pub O: FieldKey<OTag, u32> = "o";
    pub P: FieldKey<PTag, u32> = "p";
    pub Q: FieldKey<QTag, u32> = "q";
    pub S: FieldKey<STag, u32> = "s";
}
reg_pre_access_keys! {
    pub GATE: PreAccessKey<GateTag> = "gate";
}

#[test]
fn groups_reject_foreign_members_conflicts_and_failed_publication() {
    let mut map = RegisterMap::<[u32; 2]>::new(128, "DEV").unwrap();
    let array = map.create_reg::<u32, 1>(RegDesc::new("A", 0, 32).array(&[2], &[4]), None).unwrap();
    let mut other = RegisterMap::<[u32; 2]>::new(128, "ALT").unwrap();
    assert!(other.access_group("bad").unwrap().member(&array).install().is_err());
    map.bind_index_resolver(P, |ctx, _, _| { ctx[0] += 1; Ok(1) }).unwrap();
    map.bind_index_resolver(Q, |ctx, _, _| { ctx[1] += 1; Ok(0) }).unwrap();
    map.access_group("a").unwrap().member(&array).coordinate(I, 0)
        .derive(map_index(O).using_resolver(P)).install().unwrap();
    map.access_group("b").unwrap().member(&array).coordinate(I, 0)
        .derive(map_index(S).using_resolver(Q)).install().unwrap();
    map.finish().unwrap();
    let mut hits = [0; 2];
    assert_eq!(map.mmio_write(&mut hits, 0, 123).result, RegMemTxResult::DeviceError);
    assert_eq!(hits, [1, 1]);

    let mut map = RegisterMap::<()>::new(128, "DEV").unwrap();
    let register = map.create_reg::<u32, 1>(RegDesc::new("A", 0, 32).array(&[2], &[4]), None).unwrap();
    assert!(map.access_group("bad").unwrap().member(&register).coordinate(I, 2)
        .derive(map_index(O).using_resolver(P)).install().is_err());
    map.access_group("good").unwrap().member(&register).coordinate(I, 0)
        .derive(map_index(O).using_resolver(P)).install().unwrap();
    map.bind_index_resolver(P, |_, _, logical| Ok(logical)).unwrap();
    map.finish().unwrap();
}

#[test]
fn failed_layout_rolls_back_required_pre_hooks_for_retry() {
    let mut map = RegisterMap::<()>::new(128, "DEV").unwrap();
    let register = map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
    let conflict = map.create_reg::<u32, 0>(RegDesc::new("B", 4, 32), None).unwrap();
    let hooked = view("hooked", 4).map_register(&register, 0, 0).using_pre_access(GATE);
    let other = view("other", 4).map_register(&conflict, 0, 0);
    let bad = address_space("ROOT").map(&hooked, 0, 0).map(&other, 0, 0);
    assert!(map.apply_layout(&bad).is_err());
    let good = view("good", 4).map_register(&register, 0, 0);
    map.apply_layout(&address_space("ROOT").map(&good, 0, 0)).unwrap();
    map.finish().unwrap();
    assert!(map.write(0, 1).success());
}

#[test]
fn read_only_raw_data_and_invalid_sizes_match_bus_contract() {
    let mut map = RegisterMap::<u32>::new(64, "DEV").unwrap();
    map.create_reg::<u32, 0>(RegDesc::new("R", 0, 32).access(Access::Ro), None).unwrap();
    map.set_pre_access(|calls, _| *calls += 1).unwrap();
    map.finish().unwrap();
    let mut calls = 0;
    assert_eq!(map.mmio_write(&mut calls, 0, 1).result, RegMemTxResult::Ignored);
    assert_eq!(calls, 0);
    assert_eq!(map.try_mmio_read_sized(&mut calls, 32, 3), RegMmioReadResult {
        value: 0,
        result: RegMemTxResult::Unsupported,
    });

    let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
    map.create_reg::<u32, 0>(RegDesc::new("X", 0, 32), None).unwrap();
    map.set_pre_access(|_, info| {
        assert_eq!(info.raw_data, 0);
        assert_eq!(info.bus_mask, 0xffff_ffff);
    }).unwrap();
    map.finish().unwrap();
    assert!(map.write(0, 0x1_0000_0000).success());
}

#[test]
fn wide_tail_snapshot_and_rejected_pre_read_round_trip() {
    let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
    let wide = map.create_reg::<WideValue<72>, 0>(RegDesc::new("W", 0, 72), None).unwrap();
    let next = map.create_reg::<u32, 0>(RegDesc::new("NEXT", 12, 32).reset(0x1234_5678), None).unwrap();
    map.finish().unwrap();
    assert_eq!(map.write_sized(8, 0xdead_beef_0000_00ab, 8).result, RegMemTxResult::Unsupported);
    assert_eq!(next.read(), 0x1234_5678);
    assert!(map.write_sized(8, 0xab, 1).success());
    assert_eq!(wide.raw().0[1], 0xab);

    let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
    map.create_reg::<WideValue<72>, 0>(RegDesc::new("A", 0, 72).transaction(TransactionPolicy::HIGH_TO_LOW), None).unwrap();
    map.finish().unwrap();
    assert!(map.write_sized(8, 0xab, 1).success());
    let versioned = map.dump_state_versioned().unwrap();
    map.restore_state_versioned(&versioned).unwrap();
    let compact = map.dump_state_compact().unwrap();
    map.restore_state_compact(&compact).unwrap();

    let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
    map.create_reg::<u64, 0>(RegDesc::new("X", 0, 64).transaction(TransactionPolicy::LOW_TO_HIGH), None).unwrap();
    map.try_set_pre_access(|_, _| Err(Error::device("fail"))).unwrap();
    map.finish().unwrap();
    assert_eq!(map.try_read_sized(0, 4), RegMmioReadResult {
        value: REG_READ_CALLBACK_ERROR_MAGIC,
        result: RegMemTxResult::Ok,
    });
}

#[test]
fn panicking_custom_write_preserves_staged_transaction() {
    let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
    let register = map.create_reg::<u64, 0>(
        RegDesc::new("X", 0, 64).stable_id("X").transaction(TransactionPolicy::LOW_TO_HIGH),
        None,
    ).unwrap();
    register.custom_behavior(|_, _, _, _| panic!("test"), |_, value, _| *value).unwrap();
    map.finish().unwrap();
    assert!(map.write(0, 321).success());
    let before = map.dump_state_compact().unwrap();
    let failed = catch_unwind(AssertUnwindSafe(|| map.write(4, 10)));
    assert!(failed.is_err());
    assert_eq!(map.dump_state_compact().unwrap().len(), before.len());
    assert_eq!(register.raw(), 0);
}

#[test]
fn wide_custom_and_high_limb_rules_override_builtin_access() {
    let mut map = RegisterMap::<u32>::new(64, "DEV").unwrap();
    let wide = map.create_reg::<WideValue<72>, 0>(
        RegDesc::new("W", 0, 72).access(Access::Ro).transaction(TransactionPolicy::INDEPENDENT),
        None,
    ).unwrap();
    wide.custom_wide_behavior(
        |ctx, _, _, _| { *ctx += 1; WideRegData::from_words(&[7]) },
        |_, value, _| *value,
    ).unwrap();
    map.finish().unwrap();
    let mut calls = 0;
    assert!(map.mmio_write(&mut calls, 0, 1).success());
    assert_eq!(calls, 1);

    static HIGH_RULE: [WideAccessRule; 1] = [wide_rule(&[0, u64::MAX], Access::W1c)];
    let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
    let wide = map.create_reg::<WideValue<128>, 0>(
        RegDesc::new("W", 0, 128).reset_words(&[!0, !0]).mixed_wide(&HIGH_RULE)
            .transaction(TransactionPolicy::INDEPENDENT),
        None,
    ).unwrap();
    map.finish().unwrap();
    assert!(map.write_sized(8, u64::MAX, 8).success());
    assert_eq!(wide.read().0[1], 0);
}

#[test]
fn root_scope_and_explicit_snapshot_ids_are_stable() {
    let default_bank: RegisterBank<RegView<u32>> = RegisterBank::build(space().name("DEV").finalize(), |map| {
        map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None)
    }).unwrap();
    let root_bank: RegisterBank<RegView<u32>> = RegisterBank::build(space().name("DEV").root_scope().finalize(), |map| {
        map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None)
    }).unwrap();
    assert_eq!(default_bank.map().snapshot_schema().unwrap().slots[0].stable_id, "DEV.A");
    assert_eq!(root_bank.map().snapshot_schema().unwrap().slots[0].stable_id, "A");

    let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
    map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32).stable_id("X"), None).unwrap();
    assert_eq!(map.finish().unwrap(), ());
    assert_eq!(map.snapshot_schema().unwrap().slots[0].stable_id, "X");
}

#[test]
fn diagnostics_cover_bare_names_invalid_widths_and_limb_order() {
    let mut map = RegisterMap::<()>::new(64, "").unwrap();
    map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
    map.finish().unwrap();
    let text = map.explain_address(0);
    assert!(text.contains("REGISTER <map>.A"), "{text}");
    assert!(text.contains("DESTINATION A"), "{text}");

    let mut map = RegisterMap::<()>::new(64, "D").unwrap();
    map.create_reg::<u16, 0>(RegDesc::new("H", 0, 16), None).unwrap();
    map.finish().unwrap();
    let text = map.explain_access(0, 4, RegTransactionKind::Read, None);
    assert!(text.contains("STOP: register width/alignment denied"), "{text}");
    assert!(!text.contains("DESTINATION"), "{text}");

    let limbs = RegDumpFieldValue::Wide(Box::new([1, 2, 3]));
    assert_eq!(limbs.to_string(), "0x300000000000000020000000000000001");
}

reg_entity! {
    pub struct AliasGroups<Ctx: 'static = ()> {
        pub value: u32 = at(0).array(&[2], &[4]);
        access_groups {
            pub SELECT: AccessGroup = {
                members: [value],
                coordinates: [dim(I, 0)],
                derive: [map_index(I, O).using_resolver(P)],
            };
        }
    }
}

#[test]
fn access_groups_alias_builds_and_runs() {
    let mut map = RegisterMap::<()>::new(64, "D").unwrap();
    let regs = AliasGroups::<()>::build(&mut map, RegScope::root()).unwrap();
    map.bind_index_resolver(P, |_, _, logical| Ok(logical ^ 1)).unwrap();
    map.finish().unwrap();
    assert!(map.write(0, 9).success());
    assert_eq!(regs.value.at(1).read(), 9);
}


#[easy_regs]
mod cfg_generated {
    use bilge::prelude::*;
    #[cfg(any())]
    #[bitsize(8)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Disabled {
        pub value: u8,
    }
    #[bitsize(8)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Enabled {
        pub value: u8,
    }
}


#[test]
fn replaced_callback_destructors_can_reenter_live_registers() {
    struct Reenter {
        register: RegView<u32>,
        writes: Rc<Cell<u32>>,
    }
    impl Drop for Reenter {
        fn drop(&mut self) {
            self.register.write(7);
            self.writes.set(self.writes.get() + 1);
        }
    }
    let mut map = RegisterMap::<()>::new(32, "D").unwrap();
    let register = map.create_reg::<u32, 0>(RegDesc::new("R", 0, 32), None).unwrap();
    let writes = Rc::new(Cell::new(0));
    let guard = Reenter { register: register.clone(), writes: writes.clone() };
    map.set_pre_access(move |_, _| {
        let _ = &guard;
    }).unwrap();
    map.set_pre_access(|_, _| {}).unwrap();
    assert_eq!(writes.get(), 1);
    assert_eq!(register.read(), 7);
}

#[test]
fn narrow_lane_reads_follow_the_width_policy_of_the_generic_engine() {
    // The three narrow sizes are legal, but only at the register base.
    let base_only = RegisterAccessWidthPolicy { allowed: 7, alignment: RegisterAlignment::RegisterBase };
    let build = |finish| {
        let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
        let register = map
            .create_reg::<u32, 0>(RegDesc::new("R", 0, 32).access_widths(base_only).reset(0x1234_5678), None)
            .unwrap();
        let layout = address_space("ROOT").map(&view("R", 64).map_register(&register, 0, 0), 0, 0);
        map.apply_layout(&layout).unwrap();
        if finish {
            map.finish().unwrap();
        }
        map
    };
    // An unfinished map with a layout always takes the generic engine.
    let (fast, generic) = (build(true), build(false));
    for size in [1, 2] {
        for offset in 0..4 {
            let expected = generic.try_mmio_read_sized(&mut (), offset, size);
            assert_eq!(fast.try_mmio_read_sized(&mut (), offset, size), expected, "read {offset} x{size}");
        }
    }
    assert_eq!(fast.try_mmio_read_sized(&mut (), 0, 1).value, 0x78);
    assert_eq!(fast.try_mmio_read_sized(&mut (), 0, 2).value, 0x5678);
    for offset in [1, 2, 3] {
        assert_eq!(fast.try_mmio_read_sized(&mut (), offset, 1).result, RegMemTxResult::Unsupported);
    }

    // With naturally aligned sizes every lane of the word is readable.
    let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
    map.create_reg::<u32, 0>(
        RegDesc::new("N", 0, 32).access_widths(RegisterAccessWidthPolicy::sizes_1_2_4()).reset(0x1234_5678),
        None,
    )
    .unwrap();
    map.finish().unwrap();
    assert_eq!((0..4).map(|lane| map.try_mmio_read_sized(&mut (), lane, 1).value).collect::<Vec<_>>(), [0x78, 0x56, 0x34, 0x12]);
    assert_eq!(map.try_mmio_read_sized(&mut (), 2, 2).value, 0x1234);
}

#[test]
fn wide_beats_that_cross_a_limb_land_in_both_limbs() {
    // The register starts 4 mod 8, so the 8-byte beat at 0x18 spans two of
    // its limbs; the 4-byte beat at 0x24 reaches the top limb.
    const LOW: u64 = 0x0123_4567_89ab_cdef;
    const SPAN: u64 = 0xfedc_ba98_7654_3210;
    const TOP: u64 = 0x5566_7788;
    const SPANNED: [u64; 3] = [0x89ab_cdef | SPAN << 32, SPAN >> 32, 0];
    const COMMITTED: [u64; 3] = [0x89ab_cdef | SPAN << 32, SPAN >> 32, TOP];
    fn device(
        policy: TransactionPolicy,
        counted: bool,
    ) -> (RegisterMap<Cell<u32>>, RegView<WideValue<160>, Cell<u32>>) {
        let mut map = RegisterMap::<Cell<u32>>::new(0x40, "CROSS").unwrap();
        let register = map.create_reg::<WideValue<160>, 0>(RegDesc::new("R", 0x14, 160).transaction(policy), None).unwrap();
        register.write(WideValue::<160>::from_words(&[LOW, 0, 0]));
        if counted {
            register
                .try_on_write(|ctx: &mut Cell<u32>, _old, _info| {
                    ctx.set(ctx.get() + 1);
                    Ok(())
                })
                .unwrap();
        }
        map.finish().unwrap();
        (map, register)
    }

    for (policy, staged) in [(TransactionPolicy::INDEPENDENT, false), (TransactionPolicy::LOW_TO_HIGH, true)] {
        for counted in [false, true] {
            let (map, register) = device(policy, counted);
            let mut ctx = Cell::new(0);
            assert!(map.try_mmio_write_sized(&mut ctx, 0x18, SPAN, 8).result == RegMemTxResult::Ok);
            // A staged beat reaches storage and its callback with the commit.
            let (spanned, writes) = if staged {
                (WideValue::<160>::from_words(&[LOW, 0, 0]), 0)
            } else {
                (WideValue::<160>::from_words(&SPANNED), u32::from(counted))
            };
            assert_eq!((register.read(), ctx.get()), (spanned, writes));
            assert!(map.try_mmio_write_sized(&mut ctx, 0x24, TOP, 4).result == RegMemTxResult::Ok);
            // Only a commit notifies; the staged beat never does.
            let commits = u32::from(counted) * if staged { 1 } else { 2 };
            let committed = (WideValue::<160>::from_words(&COMMITTED), commits);
            assert_eq!((register.read(), ctx.get()), committed);
            // A snapshot read that does not start at the base is invalid.
            if policy.read == ReadMode::Independent {
                assert_eq!(map.try_mmio_read_sized(&mut ctx, 0x18, 8).value, SPAN);
                assert_eq!(map.try_mmio_read_sized(&mut ctx, 0x24, 4).value, TOP);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// M3c: handles under the core's exclusive borrow, and fast-path parity
// ---------------------------------------------------------------------------

#[test]
fn entities_resolve_without_upgrading_handles_under_the_core_borrow() {
    // `finish` installs the default layout while it holds the core's only
    // exclusive borrow; the layout resolves what it maps from weak handles.
    let mut map = RegisterMap::<()>::new(64, "D").unwrap();
    let register = map.create_reg::<u32, 0>(RegDesc::new("A", 4, 32).reset(9), None).unwrap();
    map.finish().unwrap();
    assert_eq!((map.read(4), register.read()), (9, 9));

    // A view that names a register of another map is refused and changes nothing.
    let mut other = RegisterMap::<()>::new(64, "OTHER").unwrap();
    let foreign = other.create_reg::<u32, 0>(RegDesc::new("F", 0, 32), None).unwrap();
    let mut map = RegisterMap::<()>::new(64, "D").unwrap();
    map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
    let layout = address_space("ROOT").map(&view("V", 4).map_register(&foreign, 0, 0), 0, 0);
    assert!(map.apply_layout(&layout).unwrap_err().message.contains("cross-map entity"));
    map.finish().unwrap();
    assert!(map.write(0, 1).success());
}

#[test]
fn entity_pointers_stay_valid_across_the_exclusive_updates_of_finish() {
    // The layout holds entity pointers taken before `finish`; `finish` then
    // updates every entity exclusively, and every route uses the pointers after.
    for hooked in [false, true] {
        let mut map = RegisterMap::<u32>::new(64, "D").unwrap();
        let register = map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
        if hooked {
            let layout = address_space("ROOT").map(&view("V", 4).map_register(&register, 0, 0), 0, 0);
            map.apply_layout(&layout).unwrap();
            map.set_pre_access(|calls, _| *calls += 1).unwrap();
        }
        map.finish().unwrap();
        let mut calls = 0;
        assert!(map.mmio_write(&mut calls, 0, 7).success());
        assert_eq!((map.mmio_read(&mut calls, 0), calls), (7, u32::from(hooked) * 2));
        assert!(map.explain_address(0).contains("DESTINATION D.A element=0"), "{}", map.explain_address(0));
    }
}

#[test]
fn wide_access_whose_callback_unwinds_leaves_the_map_usable() {
    let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
    let register = map.create_reg::<WideValue<128>, 0>(
        RegDesc::new("X", 0, 128).reset_words(&[3, 5]).transaction(TransactionPolicy::LOW_TO_HIGH),
        None,
    ).unwrap();
    let fail = Rc::new(Cell::new(false));
    let flag = fail.clone();
    register.on_read(move |_, value: WideValue<128>, _| {
        assert!(!flag.get(), "on_read");
        Some(value)
    });
    map.finish().unwrap();
    assert_eq!((map.read(0), map.read(8), map.read(12)), (3, 5, 0));
    let before = map.dump_state_compact().unwrap();
    // The callback runs on the beat that starts the snapshot.
    fail.set(true);
    assert!(catch_unwind(AssertUnwindSafe(|| map.read(0))).is_err());
    assert_eq!(map.dump_state_compact().unwrap(), before);
    fail.set(false);
    assert_eq!((map.read(0), map.read(8)), (3, 5));
}

#[test]
fn access_group_builder_lets_registers_run_between_steps() {
    // The group borrows the map between its steps and the core only while it
    // installs: a register used in between looks the map up through its handle.
    let mut map = RegisterMap::<()>::new(64, "D").unwrap();
    let register = map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
    let group = map.access_group("pending").unwrap();
    register.write(1);
    let group = group.member(&register);
    register.write(2);
    group.install().unwrap();
    map.finish().unwrap();
    assert_eq!((register.read(), map.read(0)), (2, 2));

    // A group that is never installed leaves the map as it was.
    let mut map = RegisterMap::<()>::new(64, "D").unwrap();
    let register = map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
    drop(map.access_group("pending").unwrap().member(&register));
    register.write(3);
    map.finish().unwrap();
    assert_eq!(map.read(0), 3);
}

#[test]
fn sizes_no_register_holds_are_unsupported_before_and_after_finish() {
    // Every size there is, at aligned and odd addresses, inside and outside the
    // map. A map that is not finished takes the generic path only: it is the
    // reference for what the finished routes answer.
    const ADDRESSES: [u64; 13] = [0, 1, 2, 3, 4, 255, 256, 257, 1020, 1023, 1024, 4096, 1 << 32];
    let mut map = RegisterMap::<()>::new(1024, "D").unwrap();
    let register = map.create_reg::<u32, 1>(RegDesc::new("A", 0, 32).array(&[256], &[4]), None).unwrap();
    map.apply_layout(&address_space("D").map(&view("A", 1024).map_register(&register, 0, 0), 0, 0)).unwrap();
    let outcomes = |map: &RegisterMap<()>| {
        let access = |address: u64, size: u8| {
            let write = map.write_sized(address, u64::MAX, size).result;
            let read = map.try_read_sized(address, size);
            let resolved = map.resolve_address(address, size).map_err(|error| error.kind);
            (write, read.result, read.value == 0, resolved)
        };
        ADDRESSES.iter().flat_map(|&address| (0..=255u8).map(move |size| (address, size, access(address, size)))).collect::<Vec<_>>()
    };
    let reference = outcomes(&map);
    map.finish().unwrap();
    let finished = outcomes(&map);
    let unsupported = RegMemTxResult::Unsupported;
    for ((address, size, before), (_, _, after)) in reference.iter().zip(&finished) {
        assert_eq!(before, after, "{address} x{size}");
        if !matches!(size, 1 | 2 | 4 | 8) {
            assert_eq!(*after, (unsupported, unsupported, true, Err(ErrorKind::Unsupported)), "{address} x{size}");
        }
    }
    // Whole bytes of `u64::MAX` are all a size of its own wrote; no other
    // size left a mark.
    for element in 0..256 {
        let value = register.at(element).read();
        assert!((0..4).all(|byte| matches!(value >> (byte * 8) & 0xff, 0 | 0xff)), "element {element}: {value:#x}");
    }
}

#[test]
fn eight_byte_access_needs_both_words_of_one_unshadowed_element() {
    const VALUE: u64 = 0x1234_5678_9abc_def0;
    // A 64-bit register that starts 4 mod 8: the 8-aligned address inside it
    // is its high word, and an 8-byte access there would leave the register.
    for base in [0, 4] {
        let build = |finish| {
            let mut map = RegisterMap::<()>::new(64, "D").unwrap();
            let register = map.create_reg::<u64, 0>(RegDesc::new("A", base, 64), None).unwrap();
            let layout = address_space("D").map(&view("A", 8).map_register(&register, 0, 0), base, 0);
            map.apply_layout(&layout).unwrap();
            if finish {
                map.finish().unwrap();
            }
            (map, register)
        };
        let (fast, register) = build(true);
        let (generic, _) = build(false);
        let offset = if base == 0 { 0 } else { 8 };
        assert_eq!(fast.write_sized(offset, VALUE, 8), generic.write_sized(offset, VALUE, 8));
        assert_eq!(fast.try_read_sized(offset, 8), generic.try_read_sized(offset, 8));
        assert_eq!(fast.write_sized(offset, VALUE, 8).result, if base == 0 { RegMemTxResult::Ok } else { RegMemTxResult::Unsupported });
        assert_eq!(register.raw(), if base == 0 { VALUE } else { 0 });
    }

    // A reserve of a higher priority hides the high word of the register.
    for hook in [false, true] {
        let build = |finish| {
            let mut map = RegisterMap::<u32>::new(64, "D").unwrap();
            let register = map.create_reg::<u64, 0>(RegDesc::new("A", 0, 64), None).unwrap();
            if hook {
                map.set_pre_access(|calls, _| *calls += 1).unwrap();
            }
            let root = address_space("R")
                .map(&view("V", 8).map_register(&register, 0, 0), 0, 0)
                .map(&view("BLOCK", 4).reserve(0, 4, 0), 4, 10);
            map.apply_layout(&root).unwrap();
            if finish {
                map.finish().unwrap();
            }
            map
        };
        let (fast, generic) = (build(true), build(false));
        assert_eq!(fast.try_mmio_read_sized(&mut 0, 4, 4).result, RegMemTxResult::DecodeError);
        let pair = RegMmioReadResult { value: INVALID_READ_VALUE, result: RegMemTxResult::Unsupported };
        let mut calls = 0;
        assert_eq!(fast.try_mmio_read_sized(&mut calls, 0, 8), pair);
        assert_eq!(generic.try_mmio_read_sized(&mut 0, 0, 8), pair);
        assert_eq!(fast.mmio_write_sized(&mut calls, 0, 99, 8).result, RegMemTxResult::Unsupported);
        assert_eq!(calls, 0, "a refused access runs no hook");
    }

    // A register of a higher priority over the high word cuts the access short as well.
    let mut map = RegisterMap::<()>::new(64, "D").unwrap();
    let wide = map.create_reg::<u64, 0>(RegDesc::new("W", 0, 64), None).unwrap();
    let over = map.create_reg::<u32, 0>(RegDesc::new("O", 0, 32), None).unwrap();
    let root = address_space("R")
        .map(&view("V", 8).map_register(&wide, 0, 0), 0, 0)
        .map(&view("H", 4).map_register(&over, 0, 0), 4, 10);
    map.apply_layout(&root).unwrap();
    map.finish().unwrap();
    assert_eq!(map.write_sized(0, u64::MAX, 8).result, RegMemTxResult::Unsupported);
    assert_eq!((wide.raw(), over.read()), (0, 0));
    assert!(map.write_sized(0, 5, 4).success());
    assert!(map.write_sized(4, 6, 4).success());
    assert_eq!((wide.raw(), over.read()), (5, 6));
}

#[test]
fn redirected_access_keeps_the_width_policy_of_its_target() {
    // A 4-byte access whose other bank holds an 8-bit register that admits
    // one byte only is refused, before and after finish alike (C++ prints 4).
    let build = |finish| {
        let mut map = RegisterMap::<Vec<u32>>::new(128, "D").unwrap();
        let a = map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
        let b = map.create_reg::<u8, 0>(RegDesc::new("B", 0, 8).access_widths(RegisterAccessWidthPolicy::U8_ONLY), None).unwrap();
        let root = address_space("ROOT").map_repeat("r", 0, repeat(2).stride(64), |i| {
            let v = view("V", 16).identity(9, IdentityRemapMode::RedirectBank);
            if i == 0 { v.map_register(&a, 0, 0) } else { v.map_register(&b, 0, 0) }
        }, 0);
        map.apply_layout(&root).unwrap();
        map.set_identity_resolver(|ids, request| {
            ids.push(request.request_id);
            Ok(request.request_id ^ 1)
        }).unwrap();
        if finish {
            map.finish().unwrap();
        }
        (map, a, b)
    };
    let refused = RegMmioReadResult { value: INVALID_READ_VALUE & 0xffff_ffff, result: RegMemTxResult::Unsupported };
    for finished in [false, true] {
        let (map, a, b) = build(finished);
        let mut ids = vec![];
        assert_eq!(map.mmio_write(&mut ids, 0, 0xabcd).result, RegMemTxResult::Unsupported, "finished={finished}");
        assert_eq!(map.try_mmio_read_sized(&mut ids, 0, 4), refused, "finished={finished}");
        assert_eq!((a.raw(), b.raw(), &ids), (0, 0, &vec![0, 0]));
        // The one size the target admits still reaches it through the redirect.
        assert!(map.mmio_write_sized(&mut ids, 0, 0x5a, 1).success());
        assert_eq!((b.raw(), ids), (0x5a, vec![0, 0, 0]));
    }

    // Sibling identity views of one repeated family are a window each: both
    // redirect (C++ reads 21 22 11 12 and resolves 0 0 1 1).
    let mut map = RegisterMap::<Vec<u32>>::new(128, "D").unwrap();
    let mut regs = Vec::new();
    for (name, reset) in [("A", 11), ("B", 12), ("C", 21), ("D", 22)] {
        regs.push(map.create_reg::<u32, 0>(RegDesc::new(name, 0, 32).reset(reset), None).unwrap());
    }
    let root = address_space("ROOT").map_repeat("r", 0, repeat(2).stride(64), |i| {
        view("P", 64)
            .map(&view("X", 16).identity(9, IdentityRemapMode::RedirectBank).map_register(&regs[i * 2], 0, 0), 0, 0)
            .map(&view("Y", 16).identity(9, IdentityRemapMode::RedirectBank).map_register(&regs[i * 2 + 1], 0, 0), 16, 0)
    }, 0);
    map.apply_layout(&root).unwrap();
    map.set_identity_resolver(|ids, request| {
        ids.push(request.request_id);
        Ok(request.request_id ^ 1)
    }).unwrap();
    map.finish().unwrap();
    let mut ids = vec![];
    assert_eq!([0, 16, 64, 80].map(|at| map.mmio_read(&mut ids, at)), [21, 22, 11, 12]);
    assert_eq!(ids, [0, 0, 1, 1]);
}

#[test]
fn equal_width_redirected_writes_keep_the_mapped_fast_path() {
    // A 4-byte write whose redirect target holds 4 bytes is served on the
    // mapped fast path of a finished map: it agrees with the generic engine of
    // an unfinished one, while the mismatched width above stays refused.
    let build = |finish| {
        let mut map = RegisterMap::<Vec<u32>>::new(128, "D").unwrap();
        let a = map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
        let b = map.create_reg::<u32, 0>(RegDesc::new("B", 0, 32), None).unwrap();
        let root = address_space("ROOT").map_repeat("r", 0, repeat(2).stride(64), |i| {
            let v = view("V", 16).identity(9, IdentityRemapMode::RedirectBank);
            if i == 0 { v.map_register(&a, 0, 0) } else { v.map_register(&b, 0, 0) }
        }, 0);
        map.apply_layout(&root).unwrap();
        map.set_identity_resolver(|ids, request| {
            ids.push(request.request_id);
            Ok(request.request_id ^ 1)
        }).unwrap();
        if finish {
            map.finish().unwrap();
        }
        (map, a, b)
    };
    let (fast, fast_a, fast_b) = build(true);
    let (generic, generic_a, generic_b) = build(false);
    let (mut fast_ids, mut generic_ids) = (vec![], vec![]);
    assert_eq!(
        fast.mmio_write(&mut fast_ids, 0, 0xabcd).result,
        generic.mmio_write(&mut generic_ids, 0, 0xabcd).result,
    );
    assert_eq!(fast_ids, generic_ids);
    // The write lands on the register of the redirected bank, not on its source.
    assert_eq!((fast_a.raw(), fast_b.raw()), (generic_a.raw(), generic_b.raw()));
    assert_eq!((fast_a.raw(), fast_b.raw()), (0, 0xabcd));
    assert_eq!(fast.mmio_read(&mut fast_ids, 0), 0xabcd);
    assert_eq!(fast_ids, [0, 0]);
}

#[test]
#[cfg_attr(miri, ignore)] // Miri cannot call the native logging runtime.
fn read_only_writes_are_logged_whether_or_not_a_hook_is_active() {
    use register_framework::hlog::{self, LogLevel};
    fn ro_writes(hooked: bool) -> Vec<(String, String)> {
        let logger = hlog::create_module_logger(&format!("m3-ro-write-{hooked}"), LogLevel::Debug).unwrap();
        let mut map = RegisterMap::<u32>::new(64, if hooked { "HOOK" } else { "PLAIN" }).unwrap();
        for (index, policy) in [(0, LogPolicy::Normal), (1, LogPolicy::Trace), (2, LogPolicy::Hidden)] {
            let _ = map.create_reg::<u32, 0>(RegDesc::new(["RN", "RT", "RH"][index], 4 * index as u64, 32).log(policy), None).unwrap();
        }
        let ro = map.create_reg::<u32, 0>(RegDesc::new("REGRO", 12, 32).access(Access::Ro), None).unwrap();
        if hooked {
            map.set_pre_access(|hooks, _| *hooks += 1).unwrap();
        }
        map.finish().unwrap();
        map.set_logger(&logger);
        let mut hooks = 0;
        for level in [LogLevel::Debug, LogLevel::Trace] {
            logger.set_level(level);
            for index in 0..4 {
                let _ = map.mmio_write(&mut hooks, 4 * index, 2);
                let _ = map.mmio_read(&mut hooks, 4 * index);
            }
            let _ = map.try_mmio_read_sized(&mut hooks, 0, 3);
        }
        // Every access but a read-only write runs the hook.
        assert_eq!(hooks, if hooked { 14 } else { 0 });
        assert_eq!(ro.raw(), 0);
        hlog::flush_all();
        let text = std::fs::read_to_string(hlog::current_log_file().unwrap().unwrap()).unwrap();
        text.lines()
            .filter(|line| line.contains(&format!("m3-ro-write-{hooked}")) && line.contains("WRITE REGRO"))
            .map(|line| {
                let level = if line.contains("[debug]") { "debug" } else { "trace" };
                let start = line.find("WRITE REGRO").unwrap_or(0);
                (level.to_owned(), line[start..].to_owned())
            })
            .collect()
    }
    let plain = ro_writes(false);
    let expected = [
        ("debug", "WRITE REGRO: 0x0 -> 0x0 | txn=ignored-read-only | addr=0x0000000c | size=4B | write=0x2"),
        ("trace", "WRITE REGRO: 0x0 -> 0x0 | txn=ignored-read-only | addr: 0x0000000c | size=4B | write=0x2 | mask=0xffffffff | route=DIRECT"),
    ]
    .map(|(level, record)| (level.to_owned(), record.to_owned()));
    assert_eq!(plain, expected);
    assert_eq!(ro_writes(true), expected);
}

#[test]
fn narrow_coordinates_are_truncated_on_every_index_path() {
    // The coordinate is narrowed to the type of its field before the resolver
    // sees it, on the plan of a single derivation as on any other (C++ answers
    // logical=0 and stores element 0 in both cases).
    struct I;
    struct O;
    struct P;
    fn build<V: RegisterRaw>(extra: bool) -> (RegisterMap<u64>, RegView<u32, u64, 1>) {
        let mut map = RegisterMap::<u64>::new(2048, "D").unwrap();
        let a = map.create_reg::<u32, 1>(RegDesc::new("A", 0, 32).array(&[257], &[4]), None).unwrap();
        map.bind_index_resolver(FieldKey::<P>::new("P"), |seen, _, logical| {
            *seen = u64::from(logical);
            Ok(logical)
        }).unwrap();
        map.access_group("G").unwrap().member(&a).coordinate(FieldKey::<I, V>::new("I"), 0)
            .derive(map_index(FieldKey::<O>::new("O")).using_resolver(FieldKey::<P>::new("P"))).install().unwrap();
        if extra {
            map.access_group("H").unwrap().member(&a).install().unwrap();
        }
        map.finish().unwrap();
        (map, a)
    }
    for extra in [false, true] {
        let (map, a) = build::<u8>(extra);
        let mut seen = 99;
        assert!(map.mmio_write(&mut seen, 1024, 9).success());
        assert_eq!((seen, a.at(0).read(), a.at(256).read()), (0, 9, 0), "extra={extra}");
    }
    // A coordinate of a `u32` field reaches the resolver whole.
    let (map, a) = build::<u32>(false);
    let mut seen = 99;
    assert!(map.mmio_write(&mut seen, 1024, 9).success());
    assert_eq!((seen, a.at(0).read(), a.at(256).read()), (256, 0, 9));
}

#[test]
fn access_groups_reject_a_repeated_name_and_a_repeated_member() {
    let mut map = RegisterMap::<()>::new(64, "").unwrap();
    let a = map.create_reg::<u32, 1>(RegDesc::new("A", 0, 32).array(&[2], &[4]), None).unwrap();
    let b = map.create_reg::<u32, 1>(RegDesc::new("B", 8, 32).array(&[2], &[4]), None).unwrap();
    let group = |map: &mut RegisterMap<()>, name: &str, register: &RegView<u32, (), 1>| {
        map.access_group(name).unwrap().member(register).coordinate(I, 0)
            .derive(map_index(O).using_resolver(P)).install()
    };
    group(&mut map, "g", &a).unwrap();
    // A name a member already runs is refused before anything changes.
    let error = group(&mut map, "g", &a).unwrap_err();
    assert!(error.message.contains("access group g: is already installed on a member"), "{}", error.message);
    assert!(!map.has_access_resolver(P), "the refused group leaves no required resolver behind");
    // A member listed twice would run every derivation twice.
    let error = map.access_group("twice").unwrap().member(&b).member(&b).install().unwrap_err();
    assert!(error.message.contains("access group twice: lists a member twice"), "{}", error.message);
    // Another register may run a group of that name.
    group(&mut map, "g", &b).unwrap();
    map.bind_index_resolver(P, |_, _, logical| Ok(logical)).unwrap();
    map.finish().unwrap();
    let read = RegMmioReadResult { value: 0, result: RegMemTxResult::Ok };
    assert_eq!((map.try_read_sized(0, 4), map.try_read_sized(8, 4)), (read, read));
}

#[test]
fn custom_commit_that_unwinds_takes_its_staging_back() {
    for policy in [TransactionPolicy::LOW_TO_HIGH, TransactionPolicy::HIGH_TO_LOW] {
        let mut map = RegisterMap::<()>::new(64, "DEV").unwrap();
        let register = map.create_reg::<u64, 0>(
            RegDesc::new("X", 0, 64).stable_id("X").transaction(policy),
            None,
        ).unwrap();
        register.custom_behavior(|_, _, _, _| panic!("commit"), |_, value, _| *value).unwrap();
        map.finish().unwrap();
        // The first beat is staged; the one that completes the write unwinds.
        let (stage, commit) = if policy == TransactionPolicy::LOW_TO_HIGH { (0, 4) } else { (4, 0) };
        assert!(map.write(stage, 321).success());
        let before = map.dump_state_compact().unwrap();
        assert!(catch_unwind(AssertUnwindSafe(|| map.write(commit, 10))).is_err());
        // Storage, the staged beat and the snapshot bytes are what they were before it.
        assert_eq!(map.dump_state_compact().unwrap(), before);
        assert_eq!(register.raw(), 0);
        assert!(catch_unwind(AssertUnwindSafe(|| map.write(commit, 10))).is_err());
        assert_eq!(map.dump_state_compact().unwrap(), before);
    }
}

#[test]
fn explanation_stops_where_a_native_only_register_refuses_the_access() {
    let mut map = RegisterMap::<()>::new(64, "D").unwrap();
    map.create_reg::<u64, 0>(RegDesc::new("A", 0, 64).transaction(TransactionPolicy::NATIVE_ONLY), None).unwrap();
    map.finish().unwrap();
    let refused = "-> STOP: register accepts native aligned beats only";
    let text = map.explain_access(0, 4, RegTransactionKind::Read, None);
    assert!(text.contains("-> TRANSACTION native aligned beats only\n  -> STOP: register accepts native aligned beats only"), "{text}");
    for kind in [RegTransactionKind::Read, RegTransactionKind::Write] {
        let text = map.explain_access(0, 8, kind, None);
        assert!(text.contains("-> DESTINATION D.A element=0") && !text.contains(refused), "{text}");
        let text = map.explain_access(4, 4, kind, None);
        assert!(text.contains(refused) && !text.contains("DESTINATION"), "{text}");
    }
    assert_eq!(map.try_read_sized(0, 4), RegMmioReadResult {
        value: INVALID_READ_VALUE & 0xffff_ffff,
        result: RegMemTxResult::Unsupported,
    });
}

#[test]
fn an_empty_entity_bundle_cannot_be_mapped() {
    struct Empty;
    impl EntityBundle for Empty {
        fn bundle(&self) -> EntityBundleInfo {
            EntityBundleInfo { base: 0, name: "Empty".to_owned(), registers: vec![] }
        }
    }
    let mut map = RegisterMap::<()>::new(64, "").unwrap();
    let a = map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
    let layout = address_space("ROOT")
        .map(&view("V", 32).map_entity(&Empty, 0, 0), 0, 0)
        .map(&view("X", 4).map_register(&a, 0, 0), 32, 0);
    let error = map.apply_layout(&layout).unwrap_err();
    assert!(error.message.contains("cannot map an empty entity group: ROOT.V.Empty"), "{}", error.message);
    // The refused layout changes nothing.
    map.finish().unwrap();
    assert!(map.write(0, 1).success());

    // A map without registers keeps a root that maps nothing.
    let mut empty = RegisterMap::<()>::new(64, "").unwrap();
    empty.finish().unwrap();
    assert_eq!(empty.try_read_sized(0, 4).result, RegMemTxResult::DecodeError);
}

#[test]
fn over_aligned_zero_sized_callbacks_run_once_and_drop_once() {
    #[repr(align(64))]
    struct Aligned;
    impl Drop for Aligned {
        fn drop(&mut self) {
            DROPS.with(|drops| drops.set(drops.get() + 1));
        }
    }
    thread_local! {
        static CALLS: Cell<u32> = const { Cell::new(0) };
        static DROPS: Cell<u32> = const { Cell::new(0) };
    }
    let mut map = RegisterMap::<()>::new(16, "").unwrap();
    let a = map.create_reg::<u32, 0>(RegDesc::new("A", 0, 32), None).unwrap();
    let b = map.create_reg::<u32, 0>(RegDesc::new("B", 4, 32), None).unwrap();
    let (aa, bb) = (a.clone(), b.clone());
    a.custom_behavior(
        |_, _, value, _| value,
        move |_, value, _| {
            bb.write(9);
            // A custom behavior is not replaced from inside an access; another
            // register of the map is still writable.
            assert!(aa.custom_behavior(|_, _, v: RegData, _| v, |_, v: &mut RegData, _| *v).is_err());
            assert!(bb.try_on_read_value(|_, _| Ok(None)).is_err());
            *value
        },
    ).unwrap();
    let aligned = Aligned;
    let on_read = move |_: &mut (), _: u32| {
        std::hint::black_box(&aligned);
        CALLS.with(|calls| calls.set(calls.get() + 1));
        None
    };
    assert_eq!((std::mem::size_of_val(&on_read), std::mem::align_of_val(&on_read)), (0, 64));
    let layout = address_space("ROOT").map(&view("V", 8).map_register(&a, 0, 0).map_register(&b, 4, 0), 0, 0);
    map.apply_layout(&layout).unwrap();
    map.read(0);
    assert_eq!(b.raw(), 9);
    b.on_read_value(on_read);
    map.finish().unwrap();
    map.read(4);
    drop(map);
    assert_eq!((CALLS.with(Cell::get), DROPS.with(Cell::get)), (1, 1));
}

#[test]
fn nested_repeats_report_every_level_with_their_strides() {
    let mut map = RegisterMap::<()>::new(512, "").unwrap();
    let a = map.create_reg::<u32, 1>(RegDesc::new("A", 256, 32).array(&[6], &[4]), None).unwrap();
    let root = address_space("ROOT").map_repeat("r", 0, repeat(2).stride(64), |i| {
        view("P", 64).map_repeat("s", 0, repeat(3).stride(16), |j| view("C", 16).map_register(&a.at(i * 3 + j), 0, 0), 0)
    }, 0);
    map.apply_layout(&root).unwrap();
    map.finish().unwrap();
    let text = map.describe_layout(LayoutDetail::Full);
    for row in [
        "│ ROOT.r.P[i]                 │ 0x00000000..0x0000003f + i*0x00000040                │",
        "│ ROOT.r.P[i].s.C[j]          │ 0x00000000..0x0000000f + i*0x00000040 + j*0x00000010 │",
        "│ ROOT.r.P[i].s.C[j].REGISTER │ 0x00000000..0x00000003 + i*0x00000040 + j*0x00000010 │ VIEW → entity: A; priority=0; reset=GLOBAL; i=0..1, j=0..2 │",
    ] {
        assert!(text.contains(row), "{text}");
    }
}

#[test]
fn replaced_maps_and_failed_builds_expire_their_handles() {
    let bank = || RegisterBank::<RegView<u32>>::build(space(), |map| map.create_reg(RegDesc::new("a", 0, 32), None));
    let mut b = bank().unwrap();
    let a = b.regs().clone();
    b.clear();
    assert!(!a.is_alive());
    let mut b = bank().unwrap();
    let a = b.regs().clone();
    *b.map_mut() = RegisterMap::new(64, "new").unwrap();
    assert!(!a.is_alive());

    let mut escaped = None;
    let failed = RegisterBank::<()>::build(space(), |map| {
        escaped = Some(map.create_reg::<u32, 0>(RegDesc::new("e", 0, 32), None)?);
        Err(Error::device("abort"))
    });
    assert!(failed.is_err() && !escaped.unwrap().is_alive());

    for (name, id) in [("", ""), ("dup", "dup")] {
        let mut map = RegisterMap::<()>::new(64, "").unwrap();
        map.create_reg::<u32, 0>(RegDesc::new(name, 0, 32), None).unwrap();
        if !name.is_empty() {
            map.create_reg::<u32, 0>(RegDesc::new("b", 4, 32).stable_id(id), None).unwrap();
        }
        let error = map.finish().unwrap_err();
        assert!(error.message.contains("duplicate/empty snapshot id or order"), "{}", error.message);
    }
}
