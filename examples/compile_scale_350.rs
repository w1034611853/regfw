//! Compile scale: one device of 350 registers (10 blocks of 35), declared
//! with `#[easy_regs]`, `reg_entity!` and `reg_device!`.
//!
//! ```text
//! cargo run --example compile_scale_350              write and read every register
//! cargo run --release --example compile_scale_350 -- --bench
//! ```
//!
//! `--bench` reports the bus latency of a hot 32-bit and a 64-bit register
//! and of every register in turn, plus the time a device takes to build and
//! finish.

use std::hint::black_box;
use std::time::Instant;

use register_framework::{
    address_space, at, easy_regs, entity, reg_device, reg_entity, view, Access, Error, RegMemTxResult, RegisterBank,
    RegisterSpaceSpec, TransactionPolicy, WideValue,
};

#[easy_regs]
pub mod bitfields {
    use bilge::prelude::*;

    /// Command register.
    #[bitsize(32)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Control {
        pub enable: bool,
        pub mode: u4,
        pub level: u5,
        padding: u22,
    }

    /// Status register.
    #[bitsize(16)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Status {
        pub busy: bool,
        pub done: bool,
        pub failed: bool,
        padding: u13,
    }

    /// Limits of a queue.
    #[bitsize(32)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Limits {
        pub threshold: u12,
        pub ceiling: u12,
        pub burst: u8,
    }

    /// Event mask.
    #[bitsize(32)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Mask {
        pub events: u16,
        pub errors: u16,
    }

    /// Occupancy counters.
    #[bitsize(64)]
    #[derive(Clone, Copy, DebugBits, FromBits)]
    pub struct Occupancy {
        pub used: u32,
        pub free: u32,
    }
}

reg_entity! {
    /// Registers of block 0.
    pub struct Block0<Ctx: 'static = ()> {
        /// Command register.
        pub R00_CTRL: bitfields::Control = at(0x020);
        /// Status register.
        pub R01_STATUS: bitfields::Status = at(0x040);
        /// Eight data words.
        pub R02_DATA: u32 = at(0x060).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R03_WIDE: WideValue<128> = at(0x080).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R04_RO: u32 = at(0x0a0).access(Access::Ro).reset(0x04);
        /// Occupancy of the queue.
        pub R05_STAT: bitfields::Occupancy = at(0x0c0);
        /// Command register.
        pub R06_CTRL: bitfields::Control = at(0x0e0);
        /// Status register.
        pub R07_STATUS: bitfields::Status = at(0x100);
        /// Eight data words.
        pub R08_DATA: u32 = at(0x120).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R09_WIDE: WideValue<128> = at(0x140).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R10_RO: u32 = at(0x160).access(Access::Ro).reset(0x0a);
        /// Occupancy of the queue.
        pub R11_STAT: bitfields::Occupancy = at(0x180);
        /// Command register.
        pub R12_CTRL: bitfields::Control = at(0x1a0);
        /// Status register.
        pub R13_STATUS: bitfields::Status = at(0x1c0);
        /// Eight data words.
        pub R14_DATA: u32 = at(0x1e0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R15_WIDE: WideValue<128> = at(0x200).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R16_RO: u32 = at(0x220).access(Access::Ro).reset(0x10);
        /// Occupancy of the queue.
        pub R17_STAT: bitfields::Occupancy = at(0x240);
        /// Command register.
        pub R18_CTRL: bitfields::Control = at(0x260);
        /// Status register.
        pub R19_STATUS: bitfields::Status = at(0x280);
        /// Eight data words.
        pub R20_DATA: u32 = at(0x2a0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R21_WIDE: WideValue<128> = at(0x2c0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R22_RO: u32 = at(0x2e0).access(Access::Ro).reset(0x16);
        /// Occupancy of the queue.
        pub R23_STAT: bitfields::Occupancy = at(0x300);
        /// Command register.
        pub R24_CTRL: bitfields::Control = at(0x320);
        /// Status register.
        pub R25_STATUS: bitfields::Status = at(0x340);
        /// Eight data words.
        pub R26_DATA: u32 = at(0x360).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R27_WIDE: WideValue<128> = at(0x380).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R28_RO: u32 = at(0x3a0).access(Access::Ro).reset(0x1c);
        /// Occupancy of the queue.
        pub R29_STAT: bitfields::Occupancy = at(0x3c0);
        /// Command register.
        pub R30_CTRL: bitfields::Control = at(0x3e0);
        /// Status register.
        pub R31_STATUS: bitfields::Status = at(0x400);
        /// Eight data words.
        pub R32_DATA: u32 = at(0x420).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R33_WIDE: WideValue<128> = at(0x440).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R34_RO: u32 = at(0x460).access(Access::Ro).reset(0x22);
    }
}

reg_entity! {
    /// Registers of block 1.
    pub struct Block1<Ctx: 'static = ()> {
        /// Status register.
        pub R00_STATUS: bitfields::Status = at(0x020);
        /// Eight data words.
        pub R01_DATA: u32 = at(0x040).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R02_WIDE: WideValue<128> = at(0x060).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R03_RO: u32 = at(0x080).access(Access::Ro).reset(0x03);
        /// Occupancy of the queue.
        pub R04_STAT: bitfields::Occupancy = at(0x0a0);
        /// Command register.
        pub R05_CTRL: bitfields::Control = at(0x0c0);
        /// Status register.
        pub R06_STATUS: bitfields::Status = at(0x0e0);
        /// Eight data words.
        pub R07_DATA: u32 = at(0x100).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R08_WIDE: WideValue<128> = at(0x120).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R09_RO: u32 = at(0x140).access(Access::Ro).reset(0x09);
        /// Occupancy of the queue.
        pub R10_STAT: bitfields::Occupancy = at(0x160);
        /// Command register.
        pub R11_CTRL: bitfields::Control = at(0x180);
        /// Status register.
        pub R12_STATUS: bitfields::Status = at(0x1a0);
        /// Eight data words.
        pub R13_DATA: u32 = at(0x1c0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R14_WIDE: WideValue<128> = at(0x1e0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R15_RO: u32 = at(0x200).access(Access::Ro).reset(0x0f);
        /// Occupancy of the queue.
        pub R16_STAT: bitfields::Occupancy = at(0x220);
        /// Command register.
        pub R17_CTRL: bitfields::Control = at(0x240);
        /// Status register.
        pub R18_STATUS: bitfields::Status = at(0x260);
        /// Eight data words.
        pub R19_DATA: u32 = at(0x280).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R20_WIDE: WideValue<128> = at(0x2a0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R21_RO: u32 = at(0x2c0).access(Access::Ro).reset(0x15);
        /// Occupancy of the queue.
        pub R22_STAT: bitfields::Occupancy = at(0x2e0);
        /// Command register.
        pub R23_CTRL: bitfields::Control = at(0x300);
        /// Status register.
        pub R24_STATUS: bitfields::Status = at(0x320);
        /// Eight data words.
        pub R25_DATA: u32 = at(0x340).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R26_WIDE: WideValue<128> = at(0x360).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R27_RO: u32 = at(0x380).access(Access::Ro).reset(0x1b);
        /// Occupancy of the queue.
        pub R28_STAT: bitfields::Occupancy = at(0x3a0);
        /// Command register.
        pub R29_CTRL: bitfields::Control = at(0x3c0);
        /// Status register.
        pub R30_STATUS: bitfields::Status = at(0x3e0);
        /// Eight data words.
        pub R31_DATA: u32 = at(0x400).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R32_WIDE: WideValue<128> = at(0x420).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R33_RO: u32 = at(0x440).access(Access::Ro).reset(0x21);
        /// Occupancy of the queue.
        pub R34_STAT: bitfields::Occupancy = at(0x460);
    }
}

reg_entity! {
    /// Registers of block 2.
    pub struct Block2<Ctx: 'static = ()> {
        /// Eight data words.
        pub R00_DATA: u32 = at(0x020).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R01_WIDE: WideValue<128> = at(0x040).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R02_RO: u32 = at(0x060).access(Access::Ro).reset(0x02);
        /// Occupancy of the queue.
        pub R03_STAT: bitfields::Occupancy = at(0x080);
        /// Command register.
        pub R04_CTRL: bitfields::Control = at(0x0a0);
        /// Status register.
        pub R05_STATUS: bitfields::Status = at(0x0c0);
        /// Eight data words.
        pub R06_DATA: u32 = at(0x0e0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R07_WIDE: WideValue<128> = at(0x100).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R08_RO: u32 = at(0x120).access(Access::Ro).reset(0x08);
        /// Occupancy of the queue.
        pub R09_STAT: bitfields::Occupancy = at(0x140);
        /// Command register.
        pub R10_CTRL: bitfields::Control = at(0x160);
        /// Status register.
        pub R11_STATUS: bitfields::Status = at(0x180);
        /// Eight data words.
        pub R12_DATA: u32 = at(0x1a0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R13_WIDE: WideValue<128> = at(0x1c0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R14_RO: u32 = at(0x1e0).access(Access::Ro).reset(0x0e);
        /// Occupancy of the queue.
        pub R15_STAT: bitfields::Occupancy = at(0x200);
        /// Command register.
        pub R16_CTRL: bitfields::Control = at(0x220);
        /// Status register.
        pub R17_STATUS: bitfields::Status = at(0x240);
        /// Eight data words.
        pub R18_DATA: u32 = at(0x260).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R19_WIDE: WideValue<128> = at(0x280).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R20_RO: u32 = at(0x2a0).access(Access::Ro).reset(0x14);
        /// Occupancy of the queue.
        pub R21_STAT: bitfields::Occupancy = at(0x2c0);
        /// Command register.
        pub R22_CTRL: bitfields::Control = at(0x2e0);
        /// Status register.
        pub R23_STATUS: bitfields::Status = at(0x300);
        /// Eight data words.
        pub R24_DATA: u32 = at(0x320).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R25_WIDE: WideValue<128> = at(0x340).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R26_RO: u32 = at(0x360).access(Access::Ro).reset(0x1a);
        /// Occupancy of the queue.
        pub R27_STAT: bitfields::Occupancy = at(0x380);
        /// Command register.
        pub R28_CTRL: bitfields::Control = at(0x3a0);
        /// Status register.
        pub R29_STATUS: bitfields::Status = at(0x3c0);
        /// Eight data words.
        pub R30_DATA: u32 = at(0x3e0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R31_WIDE: WideValue<128> = at(0x400).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R32_RO: u32 = at(0x420).access(Access::Ro).reset(0x20);
        /// Occupancy of the queue.
        pub R33_STAT: bitfields::Occupancy = at(0x440);
        /// Command register.
        pub R34_CTRL: bitfields::Control = at(0x460);
    }
}

reg_entity! {
    /// Registers of block 3.
    pub struct Block3<Ctx: 'static = ()> {
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R00_WIDE: WideValue<128> = at(0x020).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R01_RO: u32 = at(0x040).access(Access::Ro).reset(0x01);
        /// Occupancy of the queue.
        pub R02_STAT: bitfields::Occupancy = at(0x060);
        /// Command register.
        pub R03_CTRL: bitfields::Control = at(0x080);
        /// Status register.
        pub R04_STATUS: bitfields::Status = at(0x0a0);
        /// Eight data words.
        pub R05_DATA: u32 = at(0x0c0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R06_WIDE: WideValue<128> = at(0x0e0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R07_RO: u32 = at(0x100).access(Access::Ro).reset(0x07);
        /// Occupancy of the queue.
        pub R08_STAT: bitfields::Occupancy = at(0x120);
        /// Command register.
        pub R09_CTRL: bitfields::Control = at(0x140);
        /// Status register.
        pub R10_STATUS: bitfields::Status = at(0x160);
        /// Eight data words.
        pub R11_DATA: u32 = at(0x180).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R12_WIDE: WideValue<128> = at(0x1a0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R13_RO: u32 = at(0x1c0).access(Access::Ro).reset(0x0d);
        /// Occupancy of the queue.
        pub R14_STAT: bitfields::Occupancy = at(0x1e0);
        /// Command register.
        pub R15_CTRL: bitfields::Control = at(0x200);
        /// Status register.
        pub R16_STATUS: bitfields::Status = at(0x220);
        /// Eight data words.
        pub R17_DATA: u32 = at(0x240).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R18_WIDE: WideValue<128> = at(0x260).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R19_RO: u32 = at(0x280).access(Access::Ro).reset(0x13);
        /// Occupancy of the queue.
        pub R20_STAT: bitfields::Occupancy = at(0x2a0);
        /// Command register.
        pub R21_CTRL: bitfields::Control = at(0x2c0);
        /// Status register.
        pub R22_STATUS: bitfields::Status = at(0x2e0);
        /// Eight data words.
        pub R23_DATA: u32 = at(0x300).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R24_WIDE: WideValue<128> = at(0x320).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R25_RO: u32 = at(0x340).access(Access::Ro).reset(0x19);
        /// Occupancy of the queue.
        pub R26_STAT: bitfields::Occupancy = at(0x360);
        /// Command register.
        pub R27_CTRL: bitfields::Control = at(0x380);
        /// Status register.
        pub R28_STATUS: bitfields::Status = at(0x3a0);
        /// Eight data words.
        pub R29_DATA: u32 = at(0x3c0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R30_WIDE: WideValue<128> = at(0x3e0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R31_RO: u32 = at(0x400).access(Access::Ro).reset(0x1f);
        /// Occupancy of the queue.
        pub R32_STAT: bitfields::Occupancy = at(0x420);
        /// Command register.
        pub R33_CTRL: bitfields::Control = at(0x440);
        /// Status register.
        pub R34_STATUS: bitfields::Status = at(0x460);
    }
}

reg_entity! {
    /// Registers of block 4.
    pub struct Block4<Ctx: 'static = ()> {
        /// A read-only version register.
        pub R00_RO: u32 = at(0x020).access(Access::Ro).reset(0x00);
        /// Occupancy of the queue.
        pub R01_STAT: bitfields::Occupancy = at(0x040);
        /// Command register.
        pub R02_CTRL: bitfields::Control = at(0x060);
        /// Status register.
        pub R03_STATUS: bitfields::Status = at(0x080);
        /// Eight data words.
        pub R04_DATA: u32 = at(0x0a0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R05_WIDE: WideValue<128> = at(0x0c0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R06_RO: u32 = at(0x0e0).access(Access::Ro).reset(0x06);
        /// Occupancy of the queue.
        pub R07_STAT: bitfields::Occupancy = at(0x100);
        /// Command register.
        pub R08_CTRL: bitfields::Control = at(0x120);
        /// Status register.
        pub R09_STATUS: bitfields::Status = at(0x140);
        /// Eight data words.
        pub R10_DATA: u32 = at(0x160).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R11_WIDE: WideValue<128> = at(0x180).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R12_RO: u32 = at(0x1a0).access(Access::Ro).reset(0x0c);
        /// Occupancy of the queue.
        pub R13_STAT: bitfields::Occupancy = at(0x1c0);
        /// Command register.
        pub R14_CTRL: bitfields::Control = at(0x1e0);
        /// Status register.
        pub R15_STATUS: bitfields::Status = at(0x200);
        /// Eight data words.
        pub R16_DATA: u32 = at(0x220).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R17_WIDE: WideValue<128> = at(0x240).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R18_RO: u32 = at(0x260).access(Access::Ro).reset(0x12);
        /// Occupancy of the queue.
        pub R19_STAT: bitfields::Occupancy = at(0x280);
        /// Command register.
        pub R20_CTRL: bitfields::Control = at(0x2a0);
        /// Status register.
        pub R21_STATUS: bitfields::Status = at(0x2c0);
        /// Eight data words.
        pub R22_DATA: u32 = at(0x2e0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R23_WIDE: WideValue<128> = at(0x300).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R24_RO: u32 = at(0x320).access(Access::Ro).reset(0x18);
        /// Occupancy of the queue.
        pub R25_STAT: bitfields::Occupancy = at(0x340);
        /// Command register.
        pub R26_CTRL: bitfields::Control = at(0x360);
        /// Status register.
        pub R27_STATUS: bitfields::Status = at(0x380);
        /// Eight data words.
        pub R28_DATA: u32 = at(0x3a0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R29_WIDE: WideValue<128> = at(0x3c0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R30_RO: u32 = at(0x3e0).access(Access::Ro).reset(0x1e);
        /// Occupancy of the queue.
        pub R31_STAT: bitfields::Occupancy = at(0x400);
        /// Command register.
        pub R32_CTRL: bitfields::Control = at(0x420);
        /// Status register.
        pub R33_STATUS: bitfields::Status = at(0x440);
        /// Eight data words.
        pub R34_DATA: u32 = at(0x460).array(&[8], &[4]);
    }
}

reg_entity! {
    /// Registers of block 5.
    pub struct Block5<Ctx: 'static = ()> {
        /// Occupancy of the queue.
        pub R00_STAT: bitfields::Occupancy = at(0x020);
        /// Command register.
        pub R01_CTRL: bitfields::Control = at(0x040);
        /// Status register.
        pub R02_STATUS: bitfields::Status = at(0x060);
        /// Eight data words.
        pub R03_DATA: u32 = at(0x080).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R04_WIDE: WideValue<128> = at(0x0a0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R05_RO: u32 = at(0x0c0).access(Access::Ro).reset(0x05);
        /// Occupancy of the queue.
        pub R06_STAT: bitfields::Occupancy = at(0x0e0);
        /// Command register.
        pub R07_CTRL: bitfields::Control = at(0x100);
        /// Status register.
        pub R08_STATUS: bitfields::Status = at(0x120);
        /// Eight data words.
        pub R09_DATA: u32 = at(0x140).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R10_WIDE: WideValue<128> = at(0x160).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R11_RO: u32 = at(0x180).access(Access::Ro).reset(0x0b);
        /// Occupancy of the queue.
        pub R12_STAT: bitfields::Occupancy = at(0x1a0);
        /// Command register.
        pub R13_CTRL: bitfields::Control = at(0x1c0);
        /// Status register.
        pub R14_STATUS: bitfields::Status = at(0x1e0);
        /// Eight data words.
        pub R15_DATA: u32 = at(0x200).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R16_WIDE: WideValue<128> = at(0x220).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R17_RO: u32 = at(0x240).access(Access::Ro).reset(0x11);
        /// Occupancy of the queue.
        pub R18_STAT: bitfields::Occupancy = at(0x260);
        /// Command register.
        pub R19_CTRL: bitfields::Control = at(0x280);
        /// Status register.
        pub R20_STATUS: bitfields::Status = at(0x2a0);
        /// Eight data words.
        pub R21_DATA: u32 = at(0x2c0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R22_WIDE: WideValue<128> = at(0x2e0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R23_RO: u32 = at(0x300).access(Access::Ro).reset(0x17);
        /// Occupancy of the queue.
        pub R24_STAT: bitfields::Occupancy = at(0x320);
        /// Command register.
        pub R25_CTRL: bitfields::Control = at(0x340);
        /// Status register.
        pub R26_STATUS: bitfields::Status = at(0x360);
        /// Eight data words.
        pub R27_DATA: u32 = at(0x380).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R28_WIDE: WideValue<128> = at(0x3a0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R29_RO: u32 = at(0x3c0).access(Access::Ro).reset(0x1d);
        /// Occupancy of the queue.
        pub R30_STAT: bitfields::Occupancy = at(0x3e0);
        /// Command register.
        pub R31_CTRL: bitfields::Control = at(0x400);
        /// Status register.
        pub R32_STATUS: bitfields::Status = at(0x420);
        /// Eight data words.
        pub R33_DATA: u32 = at(0x440).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R34_WIDE: WideValue<128> = at(0x460).transaction(TransactionPolicy::LOW_TO_HIGH);
    }
}

reg_entity! {
    /// Registers of block 6.
    pub struct Block6<Ctx: 'static = ()> {
        /// Command register.
        pub R00_CTRL: bitfields::Control = at(0x020);
        /// Status register.
        pub R01_STATUS: bitfields::Status = at(0x040);
        /// Eight data words.
        pub R02_DATA: u32 = at(0x060).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R03_WIDE: WideValue<128> = at(0x080).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R04_RO: u32 = at(0x0a0).access(Access::Ro).reset(0x04);
        /// Occupancy of the queue.
        pub R05_STAT: bitfields::Occupancy = at(0x0c0);
        /// Command register.
        pub R06_CTRL: bitfields::Control = at(0x0e0);
        /// Status register.
        pub R07_STATUS: bitfields::Status = at(0x100);
        /// Eight data words.
        pub R08_DATA: u32 = at(0x120).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R09_WIDE: WideValue<128> = at(0x140).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R10_RO: u32 = at(0x160).access(Access::Ro).reset(0x0a);
        /// Occupancy of the queue.
        pub R11_STAT: bitfields::Occupancy = at(0x180);
        /// Command register.
        pub R12_CTRL: bitfields::Control = at(0x1a0);
        /// Status register.
        pub R13_STATUS: bitfields::Status = at(0x1c0);
        /// Eight data words.
        pub R14_DATA: u32 = at(0x1e0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R15_WIDE: WideValue<128> = at(0x200).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R16_RO: u32 = at(0x220).access(Access::Ro).reset(0x10);
        /// Occupancy of the queue.
        pub R17_STAT: bitfields::Occupancy = at(0x240);
        /// Command register.
        pub R18_CTRL: bitfields::Control = at(0x260);
        /// Status register.
        pub R19_STATUS: bitfields::Status = at(0x280);
        /// Eight data words.
        pub R20_DATA: u32 = at(0x2a0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R21_WIDE: WideValue<128> = at(0x2c0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R22_RO: u32 = at(0x2e0).access(Access::Ro).reset(0x16);
        /// Occupancy of the queue.
        pub R23_STAT: bitfields::Occupancy = at(0x300);
        /// Command register.
        pub R24_CTRL: bitfields::Control = at(0x320);
        /// Status register.
        pub R25_STATUS: bitfields::Status = at(0x340);
        /// Eight data words.
        pub R26_DATA: u32 = at(0x360).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R27_WIDE: WideValue<128> = at(0x380).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R28_RO: u32 = at(0x3a0).access(Access::Ro).reset(0x1c);
        /// Occupancy of the queue.
        pub R29_STAT: bitfields::Occupancy = at(0x3c0);
        /// Command register.
        pub R30_CTRL: bitfields::Control = at(0x3e0);
        /// Status register.
        pub R31_STATUS: bitfields::Status = at(0x400);
        /// Eight data words.
        pub R32_DATA: u32 = at(0x420).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R33_WIDE: WideValue<128> = at(0x440).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R34_RO: u32 = at(0x460).access(Access::Ro).reset(0x22);
    }
}

reg_entity! {
    /// Registers of block 7.
    pub struct Block7<Ctx: 'static = ()> {
        /// Status register.
        pub R00_STATUS: bitfields::Status = at(0x020);
        /// Eight data words.
        pub R01_DATA: u32 = at(0x040).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R02_WIDE: WideValue<128> = at(0x060).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R03_RO: u32 = at(0x080).access(Access::Ro).reset(0x03);
        /// Occupancy of the queue.
        pub R04_STAT: bitfields::Occupancy = at(0x0a0);
        /// Command register.
        pub R05_CTRL: bitfields::Control = at(0x0c0);
        /// Status register.
        pub R06_STATUS: bitfields::Status = at(0x0e0);
        /// Eight data words.
        pub R07_DATA: u32 = at(0x100).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R08_WIDE: WideValue<128> = at(0x120).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R09_RO: u32 = at(0x140).access(Access::Ro).reset(0x09);
        /// Occupancy of the queue.
        pub R10_STAT: bitfields::Occupancy = at(0x160);
        /// Command register.
        pub R11_CTRL: bitfields::Control = at(0x180);
        /// Status register.
        pub R12_STATUS: bitfields::Status = at(0x1a0);
        /// Eight data words.
        pub R13_DATA: u32 = at(0x1c0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R14_WIDE: WideValue<128> = at(0x1e0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R15_RO: u32 = at(0x200).access(Access::Ro).reset(0x0f);
        /// Occupancy of the queue.
        pub R16_STAT: bitfields::Occupancy = at(0x220);
        /// Command register.
        pub R17_CTRL: bitfields::Control = at(0x240);
        /// Status register.
        pub R18_STATUS: bitfields::Status = at(0x260);
        /// Eight data words.
        pub R19_DATA: u32 = at(0x280).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R20_WIDE: WideValue<128> = at(0x2a0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R21_RO: u32 = at(0x2c0).access(Access::Ro).reset(0x15);
        /// Occupancy of the queue.
        pub R22_STAT: bitfields::Occupancy = at(0x2e0);
        /// Command register.
        pub R23_CTRL: bitfields::Control = at(0x300);
        /// Status register.
        pub R24_STATUS: bitfields::Status = at(0x320);
        /// Eight data words.
        pub R25_DATA: u32 = at(0x340).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R26_WIDE: WideValue<128> = at(0x360).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R27_RO: u32 = at(0x380).access(Access::Ro).reset(0x1b);
        /// Occupancy of the queue.
        pub R28_STAT: bitfields::Occupancy = at(0x3a0);
        /// Command register.
        pub R29_CTRL: bitfields::Control = at(0x3c0);
        /// Status register.
        pub R30_STATUS: bitfields::Status = at(0x3e0);
        /// Eight data words.
        pub R31_DATA: u32 = at(0x400).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R32_WIDE: WideValue<128> = at(0x420).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R33_RO: u32 = at(0x440).access(Access::Ro).reset(0x21);
        /// Occupancy of the queue.
        pub R34_STAT: bitfields::Occupancy = at(0x460);
    }
}

reg_entity! {
    /// Registers of block 8.
    pub struct Block8<Ctx: 'static = ()> {
        /// Eight data words.
        pub R00_DATA: u32 = at(0x020).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R01_WIDE: WideValue<128> = at(0x040).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R02_RO: u32 = at(0x060).access(Access::Ro).reset(0x02);
        /// Occupancy of the queue.
        pub R03_STAT: bitfields::Occupancy = at(0x080);
        /// Command register.
        pub R04_CTRL: bitfields::Control = at(0x0a0);
        /// Status register.
        pub R05_STATUS: bitfields::Status = at(0x0c0);
        /// Eight data words.
        pub R06_DATA: u32 = at(0x0e0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R07_WIDE: WideValue<128> = at(0x100).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R08_RO: u32 = at(0x120).access(Access::Ro).reset(0x08);
        /// Occupancy of the queue.
        pub R09_STAT: bitfields::Occupancy = at(0x140);
        /// Command register.
        pub R10_CTRL: bitfields::Control = at(0x160);
        /// Status register.
        pub R11_STATUS: bitfields::Status = at(0x180);
        /// Eight data words.
        pub R12_DATA: u32 = at(0x1a0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R13_WIDE: WideValue<128> = at(0x1c0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R14_RO: u32 = at(0x1e0).access(Access::Ro).reset(0x0e);
        /// Occupancy of the queue.
        pub R15_STAT: bitfields::Occupancy = at(0x200);
        /// Command register.
        pub R16_CTRL: bitfields::Control = at(0x220);
        /// Status register.
        pub R17_STATUS: bitfields::Status = at(0x240);
        /// Eight data words.
        pub R18_DATA: u32 = at(0x260).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R19_WIDE: WideValue<128> = at(0x280).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R20_RO: u32 = at(0x2a0).access(Access::Ro).reset(0x14);
        /// Occupancy of the queue.
        pub R21_STAT: bitfields::Occupancy = at(0x2c0);
        /// Command register.
        pub R22_CTRL: bitfields::Control = at(0x2e0);
        /// Status register.
        pub R23_STATUS: bitfields::Status = at(0x300);
        /// Eight data words.
        pub R24_DATA: u32 = at(0x320).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R25_WIDE: WideValue<128> = at(0x340).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R26_RO: u32 = at(0x360).access(Access::Ro).reset(0x1a);
        /// Occupancy of the queue.
        pub R27_STAT: bitfields::Occupancy = at(0x380);
        /// Command register.
        pub R28_CTRL: bitfields::Control = at(0x3a0);
        /// Status register.
        pub R29_STATUS: bitfields::Status = at(0x3c0);
        /// Eight data words.
        pub R30_DATA: u32 = at(0x3e0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R31_WIDE: WideValue<128> = at(0x400).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R32_RO: u32 = at(0x420).access(Access::Ro).reset(0x20);
        /// Occupancy of the queue.
        pub R33_STAT: bitfields::Occupancy = at(0x440);
        /// Command register.
        pub R34_CTRL: bitfields::Control = at(0x460);
    }
}

reg_entity! {
    /// Registers of block 9.
    pub struct Block9<Ctx: 'static = ()> {
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R00_WIDE: WideValue<128> = at(0x020).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R01_RO: u32 = at(0x040).access(Access::Ro).reset(0x01);
        /// Occupancy of the queue.
        pub R02_STAT: bitfields::Occupancy = at(0x060);
        /// Command register.
        pub R03_CTRL: bitfields::Control = at(0x080);
        /// Status register.
        pub R04_STATUS: bitfields::Status = at(0x0a0);
        /// Eight data words.
        pub R05_DATA: u32 = at(0x0c0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R06_WIDE: WideValue<128> = at(0x0e0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R07_RO: u32 = at(0x100).access(Access::Ro).reset(0x07);
        /// Occupancy of the queue.
        pub R08_STAT: bitfields::Occupancy = at(0x120);
        /// Command register.
        pub R09_CTRL: bitfields::Control = at(0x140);
        /// Status register.
        pub R10_STATUS: bitfields::Status = at(0x160);
        /// Eight data words.
        pub R11_DATA: u32 = at(0x180).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R12_WIDE: WideValue<128> = at(0x1a0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R13_RO: u32 = at(0x1c0).access(Access::Ro).reset(0x0d);
        /// Occupancy of the queue.
        pub R14_STAT: bitfields::Occupancy = at(0x1e0);
        /// Command register.
        pub R15_CTRL: bitfields::Control = at(0x200);
        /// Status register.
        pub R16_STATUS: bitfields::Status = at(0x220);
        /// Eight data words.
        pub R17_DATA: u32 = at(0x240).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R18_WIDE: WideValue<128> = at(0x260).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R19_RO: u32 = at(0x280).access(Access::Ro).reset(0x13);
        /// Occupancy of the queue.
        pub R20_STAT: bitfields::Occupancy = at(0x2a0);
        /// Command register.
        pub R21_CTRL: bitfields::Control = at(0x2c0);
        /// Status register.
        pub R22_STATUS: bitfields::Status = at(0x2e0);
        /// Eight data words.
        pub R23_DATA: u32 = at(0x300).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R24_WIDE: WideValue<128> = at(0x320).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R25_RO: u32 = at(0x340).access(Access::Ro).reset(0x19);
        /// Occupancy of the queue.
        pub R26_STAT: bitfields::Occupancy = at(0x360);
        /// Command register.
        pub R27_CTRL: bitfields::Control = at(0x380);
        /// Status register.
        pub R28_STATUS: bitfields::Status = at(0x3a0);
        /// Eight data words.
        pub R29_DATA: u32 = at(0x3c0).array(&[8], &[4]);
        /// A 128-bit fingerprint, read from the low beat to the high one.
        pub R30_WIDE: WideValue<128> = at(0x3e0).transaction(TransactionPolicy::LOW_TO_HIGH);
        /// A read-only version register.
        pub R31_RO: u32 = at(0x400).access(Access::Ro).reset(0x1f);
        /// Occupancy of the queue.
        pub R32_STAT: bitfields::Occupancy = at(0x420);
        /// Command register.
        pub R33_CTRL: bitfields::Control = at(0x440);
        /// Status register.
        pub R34_STATUS: bitfields::Status = at(0x460);
    }
}

reg_device! {
    /// 350 registers in 10 blocks of one 4 KiB page each.
    pub struct ScaleRegs<Ctx: 'static = ()> {
        entities {
            pub block0: Block0<Ctx> = entity();
            pub block1: Block1<Ctx> = entity();
            pub block2: Block2<Ctx> = entity();
            pub block3: Block3<Ctx> = entity();
            pub block4: Block4<Ctx> = entity();
            pub block5: Block5<Ctx> = entity();
            pub block6: Block6<Ctx> = entity();
            pub block7: Block7<Ctx> = entity();
            pub block8: Block8<Ctx> = entity();
            pub block9: Block9<Ctx> = entity();
        }
        layout |dev| {
            address_space("SCALE")
                .map(&view("BLOCK0", 0x1000).map_entity(&dev.block0, 0, 0), 0x0000, 0)
                .map(&view("BLOCK1", 0x1000).map_entity(&dev.block1, 0, 0), 0x1000, 0)
                .map(&view("BLOCK2", 0x1000).map_entity(&dev.block2, 0, 0), 0x2000, 0)
                .map(&view("BLOCK3", 0x1000).map_entity(&dev.block3, 0, 0), 0x3000, 0)
                .map(&view("BLOCK4", 0x1000).map_entity(&dev.block4, 0, 0), 0x4000, 0)
                .map(&view("BLOCK5", 0x1000).map_entity(&dev.block5, 0, 0), 0x5000, 0)
                .map(&view("BLOCK6", 0x1000).map_entity(&dev.block6, 0, 0), 0x6000, 0)
                .map(&view("BLOCK7", 0x1000).map_entity(&dev.block7, 0, 0), 0x7000, 0)
                .map(&view("BLOCK8", 0x1000).map_entity(&dev.block8, 0, 0), 0x8000, 0)
                .map(&view("BLOCK9", 0x1000).map_entity(&dev.block9, 0, 0), 0x9000, 0)
        }
    }
}

const BLOCKS: usize = 10;
const PER_BLOCK: usize = 35;
const REGISTERS: usize = BLOCKS * PER_BLOCK;

/// The kind of register at each offset of a block, shifted by the block.
const KINDS: [&str; 6] = ["control", "status", "data", "fingerprint", "version", "occupancy"];

/// Bus address of register `register` (1..=35) of `block`.
fn address(block: usize, register: usize) -> u64 {
    block as u64 * 0x1000 + register as u64 * 0x20
}

fn kind(block: usize, register: usize) -> &'static str {
    KINDS[(register - 1 + block) % KINDS.len()]
}

fn device() -> Result<RegisterBank<ScaleRegs>, Error> {
    let mut bank: RegisterBank<ScaleRegs> =
        RegisterBank::build(RegisterSpaceSpec::new(0x10000).name("SCALE"), ScaleRegs::<()>::create)?;
    bank.finish()?;
    Ok(bank)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--bench") {
        return bench();
    }
    let bank = device()?;
    let map = bank.map();
    assert_eq!(map.entity_count(), REGISTERS);

    // Every register answers on the bus at its first word or beat. A
    // read-only register ignores the write, and the first beat of a wide
    // register only stages it, so both keep their value.
    for block in 0..BLOCKS {
        for register in 1..=PER_BLOCK {
            let name = kind(block, register);
            let (address, size) = (address(block, register), if name == "status" { 2 } else { 4 });
            let before = map.read_sized(address, size);
            let written = map.write_sized(address, 0x5678, size).result;
            let expected = match (name, written) {
                ("fingerprint", _) | (_, RegMemTxResult::Ignored) => before,
                _ => 0x5678,
            };
            if map.read_sized(address, size) != expected {
                return Err(format!("register at {address:#x} did not keep the written value").into());
            }
        }
    }
    println!("SCALE: {REGISTERS} registers built and reached");
    Ok(())
}

/// Bus latency and build time. `ns/op` is one 4-byte access: `hot` hits a
/// 32-bit register in a tight loop (the fast path), `txn` does the same on a
/// 64-bit register (the generic path) and `sweep` walks all 350 in turn.
fn bench() -> Result<(), Box<dyn std::error::Error>> {
    /// Nanoseconds per call of `access`.
    fn time<T>(count: u32, mut access: impl FnMut() -> T) -> f64 {
        let start = Instant::now();
        for _ in 0..count {
            black_box(access());
        }
        start.elapsed().as_nanos() as f64 / f64::from(count)
    }

    const HOT: u32 = 5_000_000;
    const SWEEP: u32 = 2_000;
    const DEVICES: u32 = 500;
    let bank = device()?;
    let map = bank.map();
    let registers: Vec<u64> = (0..BLOCKS)
        .flat_map(|block| (1..=PER_BLOCK).map(move |register| address(block, register)))
        .collect();
    let write = |address: u64| map.write_sized(black_box(address), 0x1234_5678, 4).result;
    let read = |address: u64| map.read_sized(black_box(address), 4);
    // R00_CTRL is 32 bits wide, R05_STAT 64.
    let (hot, txn) = (registers[0], registers[5]);

    let (hot_write, hot_read) = (time(HOT, || write(hot)), time(HOT, || read(hot)));
    let (txn_write, txn_read) = (time(HOT, || write(txn)), time(HOT, || read(txn)));
    let (sweep_write, sweep_read) = (
        time(SWEEP, || {
            for &address in &registers {
                write(address);
            }
        }) / REGISTERS as f64,
        time(SWEEP, || {
            for &address in &registers {
                read(address);
            }
        }) / REGISTERS as f64,
    );

    let (mut building, mut finishing) = (0.0, 0.0);
    let mut devices = Vec::with_capacity(DEVICES as usize);
    for _ in 0..DEVICES {
        let start = Instant::now();
        let mut bank: RegisterBank<ScaleRegs> =
            RegisterBank::build(RegisterSpaceSpec::new(0x10000).name("SCALE"), ScaleRegs::<()>::create)?;
        building += start.elapsed().as_nanos() as f64;
        let start = Instant::now();
        bank.finish()?;
        finishing += start.elapsed().as_nanos() as f64;
        devices.push(bank);
    }
    drop(devices);

    println!("{REGISTERS} registers:");
    println!("  hot   (32-bit register) write {hot_write:5.1} ns/op   read {hot_read:5.1} ns/op");
    println!("  txn   (64-bit register) write {txn_write:5.1} ns/op   read {txn_read:5.1} ns/op");
    println!("  sweep (all in turn)     write {sweep_write:5.1} ns/op   read {sweep_read:5.1} ns/op");
    println!(
        "  init  build {:.1} us   finish {:.1} us",
        building / f64::from(DEVICES) / 1000.0,
        finishing / f64::from(DEVICES) / 1000.0
    );
    Ok(())
}
