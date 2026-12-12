//! Complete example (C++ `examples/pf_vf.cpp`): one PF, eight VFs, PF storage
//! shared into every VF window, identity and index routing, callbacks,
//! commands, reset and snapshots.
//!
//! ```text
//! cargo run --example pf_vf                            exercise the device
//! cargo run --example pf_vf -- --layout                address layout
//! cargo run --example pf_vf -- --layout-full           with the visible registers
//! cargo run --example pf_vf -- --explain 6 0x1420128   explain an access
//! ```
//!
//! `--explain <id> <addr>` explains the access at `<addr>` twice: by the
//! layout rules alone, then assuming the identity resolver answers `<id>`.
//! Neither report runs a device function.

use register_framework::{
    address_space, at, entity, reg_access_fields, reg_device, reg_entity, repeat, view, Access, Error,
    IdentityRemapMode, IdentityResolveRequest, LayoutDetail, RegAccessInfo, RegMemTxResult, RegTransactionKind,
    RegisterBank, RegisterSpaceSpec, ResetRequest, ResetScope, ResetScopeKind, TransactionPolicy,
};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const VF_COUNT: usize = 8;
const VF_DOMAIN: u32 = 1;
const SPACE_SIZE: u64 = 32 * MIB;
const HEAD_SIZE: u64 = 128 * KIB;
const BUSINESS_SIZE: u64 = 896 * KIB;

fn pf_slot(index: u64) -> u64 {
    2 * MIB + index * MIB
}

fn vf_window(index: u64) -> u64 {
    16 * MIB + index * 2 * MIB
}

reg_access_fields! {
    /// Identity resolver key of the VF entrances.
    pub VF_ROUTE: FieldKey<VfRouteTag, u32> = "vf_route";
    /// Pool the access selects.
    pub LOGICAL_POOL: FieldKey<LogicalPoolTag, u32> = "logical_pool";
    /// Pool the resolver selected.
    pub PHYSICAL_POOL: FieldKey<PhysicalPoolTag, u32> = "physical_pool";
}

reg_entity! {
    /// Registers of the module, the same in every entrance.
    pub struct ModuleRegs<Ctx: 'static = ()> {
        pub DEVICE_ID: u32 = at(0x00).reset(0x6188).access(Access::Ro);
        pub STATUS: u32 = at(0x08);
        /// Counts up on every first beat of a read.
        pub TIMESTAMP: u64 = at(0x20).access(Access::Ro).transaction(TransactionPolicy::LOW_TO_HIGH);
        pub STATS: u32 = at(0x80).array(&[4], &[4]);
    }
}

reg_entity! {
    /// Registers of the PF. `CPU_SHARED` and `GROUP_SHARED` sit in every VF window too.
    pub struct PfRegs<Ctx: 'static = ()> {
        pub CONTROL: u32 = at(0x00);
        pub CPU_SHARED: u32 = at(0x40);
        pub GROUP_SHARED: u32 = at(0x80);
        pub DESC_BASE: u64 = at(0xc0);
    }
}

reg_entity! {
    /// Registers of one VF.
    pub struct VfRegs<Ctx: 'static = ()> {
        pub CONTROL: u32 = at(0x00);
        pub STATUS: u32 = at(0x08).access(Access::Ro);
        pub QUEUE: u32 = at(0x100).array(&[2, 4], &[0x20, 4]);

        groups {
            /// The logical pool selects the physical queue of the VF.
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
    /// Command registers behind a doorbell.
    pub struct CommandRegs<Ctx: 'static = ()> {
        pub DOORBELL: u32 = at(0x10).access(Access::WriteOnly);
    }
}

reg_device! {
    /// The device: the PF at 0, its slots for the VFs from 2 MiB, and the
    /// business entrances of the VFs from 16 MiB.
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
            // The slot of VF `index` in the PF address space.
            let slot = |index: usize| {
                view("SLOT", MIB)
                    .identity(VF_DOMAIN, IdentityRemapMode::RedirectBank)
                    .using_resolver(VF_ROUTE)
                    .reserve(0, HEAD_SIZE, 0)
                    .map(&business(&dev.pf, &dev.vf[index]).vf_to_pf(), HEAD_SIZE, 0)
            };
            // The own entrance of VF `index`: the module is read-only in it.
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

/// State of the device model. Every resolver, callback and bus access takes it.
#[derive(Default)]
struct Device {
    /// Identity the resolver answers per requested VF.
    route: [u32; VF_COUNT],
    route_calls: u32,
    index_calls: u32,
    command_calls: u32,
    last_request: u32,
    last_resolved: u32,
    last_command_offset: u64,
    ticks: u64,
}

type Bank = RegisterBank<DeviceRegs<Device>, Device>;

fn device() -> Result<(Bank, Device), Error> {
    let mut bank: Bank = RegisterBank::build(
        RegisterSpaceSpec::new(SPACE_SIZE).name("POE"),
        DeviceRegs::<Device>::create,
    )?;
    bank.map_mut()
        .bind_window_resolver(VF_ROUTE, |device: &mut Device, request: &IdentityResolveRequest| {
            device.route_calls += 1;
            Ok(device.route[request.request_id as usize])
        })?;
    bank.map_mut()
        .bind_access_resolver(PHYSICAL_POOL, |device: &mut Device, info: &RegAccessInfo| {
            device.index_calls += 1;
            Ok((info.index_as(LOGICAL_POOL)? + 1) % 4)
        })?;
    bank.regs().vf[3].STATUS.on_read(|_: &mut Device, _: u32, _| Some(777));
    bank.regs().module.TIMESTAMP.on_read(|device: &mut Device, _: u64, _| {
        let ticks = device.ticks;
        device.ticks = ticks.wrapping_add(1);
        Some(ticks)
    });
    bank.regs()
        .pf_commands
        .DOORBELL
        .on_write(|device: &mut Device, _: u32, _| device.command_calls += 1);
    for index in 0..VF_COUNT {
        bank.regs().vf_commands[index]
            .DOORBELL
            .on_write(move |device: &mut Device, _: u32, info| {
                device.command_calls += 1;
                device.last_request = info.request_identity().expect("a VF command carries its identity");
                device.last_resolved = info.resolved_identity().expect("a VF command carries its identity");
                device.last_command_offset = info.resolved_address - (vf_window(index as u64) + MIB);
            });
    }
    // The layout is checked and frozen once the device logic is bound.
    bank.finish()?;
    Ok((
        bank,
        Device {
            route: std::array::from_fn(|index| index as u32),
            ticks: 0x1122_3344_5566_7788,
            ..Device::default()
        },
    ))
}

fn require(condition: bool, message: &'static str) -> Result<(), Error> {
    if condition {
        Ok(())
    } else {
        Err(Error::device(message))
    }
}

fn demonstrate(bank: &mut Bank, device: &mut Device) -> Result<(), Error> {
    {
        let (map, regs) = (bank.map(), bank.regs());
        require(map.layout_warnings().is_empty(), "unexpected layout warning")?;
        require(
            device.route_calls == 0 && device.index_calls == 0,
            "finish must not call resolvers",
        )?;

        // The business entrance of VF3 and the VF3 slot of the PF reach one vf[3].
        require(
            map.mmio_write(device, vf_window(3) + HEAD_SIZE, 0xa3).success(),
            "VF write",
        )?;
        require(regs.vf[3].CONTROL.read() == 0xa3, "VF entity")?;
        require(
            map.mmio_read(device, pf_slot(3) + HEAD_SIZE) == 0xa3,
            "PF slot shares VF storage",
        )?;

        // +0x40 of every VF window is the one CPU_SHARED of the PF.
        require(
            map.mmio_write(device, vf_window(5) + HEAD_SIZE + 0x40, 0x77).success(),
            "shared write",
        )?;
        require(regs.pf.CPU_SHARED.read() == 0x77, "shared entity")?;
        require(
            map.mmio_read(device, pf_slot(0) + HEAD_SIZE + 0x40) == 0x77,
            "shared PF slot",
        )?;
        require(
            map.mmio_read(device, vf_window(7) + HEAD_SIZE + 0x40) == 0x77,
            "shared VF window",
        )?;

        // Dynamic identity: a request for VF2 reaches vf[6]; both entrances
        // share one resolver key.
        device.route[2] = 6;
        let before = device.route_calls;
        require(
            map.mmio_write(device, vf_window(2) + HEAD_SIZE, 0x66).success(),
            "redirect write",
        )?;
        require(
            regs.vf[6].CONTROL.read() == 0x66 && regs.vf[2].CONTROL.read() == 0,
            "redirect target",
        )?;
        require(device.route_calls == before + 1, "resolve identity once")?;
        require(
            map.mmio_read(device, pf_slot(2) + HEAD_SIZE) == 0x66,
            "same redirect from PF slot",
        )?;

        // QUEUE[1][2] reaches vf[6].QUEUE[1][3]: the identity resolves before
        // the index maps.
        require(
            map.mmio_write(device, vf_window(2) + HEAD_SIZE + 0x128, 0x55).success(),
            "queue write",
        )?;
        require(
            regs.vf[6].QUEUE.at2(1, 3).read() == 0x55 && device.index_calls == 1,
            "mapped queue",
        )?;

        // A read-only window, a value from the model, a 64-bit transaction and
        // an explicit 8-byte write.
        require(
            map.mmio_write(device, vf_window(0) + 8, 99).result == RegMemTxResult::Ignored,
            "RO window",
        )?;
        require(regs.module.STATUS.read() == 0, "RO window preserved storage")?;
        require(
            map.mmio_write(device, 0, 99).result == RegMemTxResult::Ignored,
            "RO register",
        )?;
        require(map.mmio_read(device, vf_window(3) + HEAD_SIZE + 8) == 777, "model read")?;
        require(regs.vf[3].STATUS.read() == 0, "model read preserved storage")?;
        require(
            map.mmio_read(device, 0x20) == 0x5566_7788 && map.mmio_read(device, 0x24) == 0x1122_3344,
            "64-bit transaction snapshot",
        )?;
        require(
            map.mmio_write_sized(device, HEAD_SIZE + 0xc0, 0x1234_5678_9abc_def0, 8)
                .success(),
            "64-bit write",
        )?;
        require(regs.pf.DESC_BASE.read() == 0x1234_5678_9abc_def0, "64-bit value")?;

        require(map.mmio_write(device, MIB + 0x10, 1).success(), "PF command")?;
        require(
            map.mmio_write(device, vf_window(2) + MIB + 0x10, 1).success(),
            "VF command",
        )?;
        require(
            device.command_calls == 2
                && device.last_request == 2
                && device.last_resolved == 6
                && device.last_command_offset == 0x10,
            "command identity and offset",
        )?;
        require(
            map.try_mmio_read_sized(device, vf_window(0) + MIB, 4).result == RegMemTxResult::DecodeError,
            "undeclared command address",
        )?;
        for address in [pf_slot(0), 10 * MIB, vf_window(0) + HEAD_SIZE + 0x10] {
            require(
                map.try_mmio_read_sized(device, address, 4).result == RegMemTxResult::DecodeError,
                "unmapped hole",
            )?;
        }
    }

    // A VF reset touches its own registers only; a snapshot brings them back.
    let saved = bank.map().dump_state_versioned()?;
    bank.map().reset_matching(ResetRequest::vf_flr(6));
    let regs = bank.regs();
    require(
        regs.vf[6].CONTROL.read() == 0 && regs.vf[3].CONTROL.read() == 0xa3,
        "VF FLR isolation",
    )?;
    require(regs.pf.CPU_SHARED.read() == 0x77, "shared PF entity survives VF FLR")?;
    bank.map_mut().restore_state_versioned(&saved)?;
    require(bank.regs().vf[6].CONTROL.read() == 0x66, "snapshot restore")?;
    println!("PASS: PF/VF shared storage, identity/index routing, RO, callbacks, commands, reset and snapshots");
    Ok(())
}

/// `<address>` as `0x`-hexadecimal or decimal.
fn address(text: &str) -> Result<u64, Error> {
    let digits = text.strip_prefix("0x").unwrap_or(text);
    let number = if text.starts_with("0x") {
        u64::from_str_radix(digits, 16)
    } else {
        digits.parse()
    };
    number.map_err(|_| Error::device(format!("{text} is not an address")))
}

fn run() -> Result<(), Error> {
    const USAGE: &str = "usage: pf_vf [--layout | --layout-full | --explain <id> <addr>]";
    let mut args = std::env::args().skip(1);
    let option = args.next();
    let (mut bank, mut device) = device()?;
    match option.as_deref() {
        None => demonstrate(&mut bank, &mut device)?,
        Some("--layout") => print!("{}", bank.map().describe_layout(LayoutDetail::Summary)),
        Some("--layout-full") => print!("{}", bank.map().describe_layout(LayoutDetail::Full)),
        Some("--explain") => {
            let (id, at) = (
                args.next().ok_or_else(|| Error::device(USAGE))?,
                args.next().ok_or_else(|| Error::device(USAGE))?,
            );
            let (id, at): (u32, u64) = (id.parse().map_err(|_| Error::device(USAGE))?, address(&at)?);
            let map = bank.map();
            // The rules that select the register, without the routing function.
            print!("{}", map.explain_address(at));
            // The same access with the identity the resolver is assumed to answer.
            print!("\n{}", map.explain_access(at, 4, RegTransactionKind::Read, Some(id)));
        }
        Some(_) => return Err(Error::device(USAGE)),
    }
    if args.next().is_some() {
        return Err(Error::device(USAGE));
    }
    if option.is_some() {
        require(
            device.route_calls == 0 && device.index_calls == 0,
            "inspection called a resolver",
        )?;
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
