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
