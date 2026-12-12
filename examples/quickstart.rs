//! Minimal device (C++ `examples/quickstart.cpp`): create the storage,
//! describe the address window, bind a callback, finish, then serve MMIO.

use register_framework::{
    address_space, at, entity, reg_device, reg_entity, view, Access, RegMemTxResult, RegisterBank, RegisterSpaceSpec,
};

reg_entity! {
    /// Registers of the core.
    pub struct ControlRegs<Ctx: 'static = ()> {
        pub CONTROL: u32 = at(0x00).reset(0);
        pub STATUS: u32 = at(0x04).access(Access::Ro).reset(7);
    }
}

reg_device! {
    /// One core: the entity is the storage, the view gives it bus addresses.
    pub struct DeviceRegs<Ctx: 'static = ()> {
        entities {
            pub core: ControlRegs<Ctx> = entity();
        }
        layout |dev| {
            address_space("DEVICE").map(&view("CORE", 0x100).map_entity(&dev.core, 0, 0), 0x100, 0)
        }
    }
}

/// State of the device model. Every callback and every bus access takes it.
#[derive(Default)]
struct Device {
    writes: u32,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut bank: RegisterBank<DeviceRegs<Device>, Device> = RegisterBank::build(
        RegisterSpaceSpec::new(0x1000).name("DEVICE"),
        DeviceRegs::<Device>::create,
    )?;
    bank.regs()
        .core
        .CONTROL
        .on_write(|device: &mut Device, _old: u32, _info| device.writes += 1);
    // The layout is checked and frozen once the device logic is bound.
    bank.finish()?;

    let mut device = Device::default();
    let map = bank.map();
    // A bus access is 4 bytes unless its size is given.
    if !map.mmio_write(&mut device, 0x100, 42).success() || bank.regs().core.CONTROL.read() != 42 || device.writes != 1
    {
        return Err("CONTROL write failed".into());
    }
    if map.mmio_read(&mut device, 0x104) != 7
        || map.mmio_write(&mut device, 0x104, 99).result != RegMemTxResult::Ignored
    {
        return Err("STATUS must remain read-only".into());
    }
    println!("CONTROL=42 STATUS=7 RO-write=Ignored");
    Ok(())
}
