use bilge::prelude::*;
use register_framework::{
    easy_regs, reg_access, register_bundle, register_device_layout, RegMmioReadResult, RegisterSpec,
};

#[easy_regs]
mod registers {
    use super::*;

    #[bitsize(32)]
    #[derive(FromBits, DebugBits, Clone, Copy)]
    pub struct Control {
        pub enable: bool,
        pub count: u7,
        reserved: u24,
    }
}

use registers::{Control, ControlEasyRegExt};

register_bundle! {
    pub struct CoreRegs<Ctx> {
        registers {
            pub control: Control = RegisterSpec::new(0).reset(0).access(reg_access!(rw));
        }
    }
}

register_device_layout! {
    pub layout Device<Ctx> {
        map_size: 0x40;
        output DeviceRegs {
            singles {
                pub core: CoreRegs<Ctx> = { base: 0, size: 0x20, name: "core", };
            }
            repeats {}
        }
    }
}

#[test]
fn original_layout_and_bitfield_macros_work_from_a_consumer_crate() {
    let (mut map, registers) = Device::<()>::create("dsl", None).unwrap();
    registers.core.control.set_enable(true).set_count(u7::new(4));
    assert!(registers.core.control.enable());
    assert_eq!(registers.core.control.count(), u7::new(4));
    assert_eq!(map.try_mmio_read_sized(&mut (), 0, 4), RegMmioReadResult::ok(9));
}
