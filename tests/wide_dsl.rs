use register_framework::{
    register_bundle, register_device_layout, RegMmioReadResult, RegMmioWriteResult,
    WideRegisterSpec, WideValue,
};

register_bundle! {
    pub struct WideRegs<Ctx> {
        registers {
            pub status: u32 { offset: 0x10; }
        }
        wide_registers {
            pub command: 128 = WideRegisterSpec::new(0)
                .multistride(&[2], &[0x20])
                .reset(WideValue::from_words(&[7, 9]))
                .no_log();
        }
    }
}

register_device_layout! {
    pub layout Device<Ctx> {
        map_size: 0x80;
        output Ports {
            singles {
                pub bank: WideRegs<Ctx> = { base: 0, size: 0x40, name: "bank", };
            }
            repeats {}
        }
    }
}

#[test]
fn mixed_narrow_and_wide_bundle_preserves_stride_holes_and_metadata() {
    let (mut map, ports) = Device::<()>::create("wide DSL", None).unwrap();
    assert_eq!(WideRegs::<()>::metadata().unwrap()[1].width_bytes, 16);
    assert_eq!(ports.bank.command.at(1).read().words(), &[7, 9]);
    ports.bank.status.write(33);
    assert_eq!(map.try_mmio_read_sized(&mut (), 0x10, 4), RegMmioReadResult::ok(33));
    assert_eq!(map.try_mmio_write_sized(&mut (), 0x20, 11, 8), RegMmioWriteResult::ok());
    assert_eq!(map.try_mmio_write_sized(&mut (), 0x28, 22, 8), RegMmioWriteResult::ok());
    assert_eq!(ports.bank.command.at(1).read().words(), &[11, 22]);
    assert_eq!(ports.bank.command.at(0).read().words(), &[7, 9]);
}
