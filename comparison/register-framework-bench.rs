use register_framework::{
    IdentityRemapMode, IdentityResolveError, RegCallbackError, RegMemTxResult, RegisterMap,
};
use std::hint::black_box;
use std::mem::MaybeUninit;

const TRACE_LEN: usize = 65536;
const OPERATIONS: usize = TRACE_LEN * 32;
const CALLBACK_XOR: u32 = 0x5a5a0000;
const VF_WORDS: u32 = 128;
const VF_ROUTES: [u32; 8] = [3, 7, 0, 6, 1, 5, 2, 4];

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

unsafe extern "C" {
    fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
}

fn thread_ns() -> u64 {
    const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
    let mut time = MaybeUninit::uninit();
    assert_eq!(unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) }, 0);
    let time = unsafe { time.assume_init() };
    time.sec as u64 * 1_000_000_000 + time.nsec as u64
}

fn initial(index: u32) -> u32 {
    0x12340000 + index * 37
}

fn trace(words: u32, hot: bool, base: u32, access_size: u8) -> Vec<u32> {
    let mut state = 0x12345678_u32;
    (0..TRACE_LEN)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let slot = if hot { 3 } else { state & (words - 1) };
            let lane = if access_size == 1 { (state >> 16) & 3 } else { 0 };
            base + slot * 4 + lane
        })
        .collect()
}

fn run(operation: &mut impl FnMut(u32, u32) -> u64, trace: &[u32], count: usize) -> u64 {
    let mut result = 0;
    for i in 0..count {
        result += operation(trace[i & (TRACE_LEN - 1)], i as u32);
    }
    black_box(result)
}

fn main() {
    let mode = std::env::args().nth(1).expect("benchmark case");
    let words = if mode == "large-read" { 65536 } else { 1024 };
    let bytes = words * 4;
    let alias = mode == "alias-read";
    let identity = mode == "vf-remap-read";
    let compact_info = mode == "callback-scalar-read";
    let inspect_info = matches!(mode.as_str(), "callback-info-read" | "callback-frozen-info-read") || compact_info;
    let value_only = mode == "callback-value-read";
    let callback = matches!(mode.as_str(), "callback-read" | "callback-frozen-read")
        || inspect_info || value_only;
    let write = mode == "random-write";
    let access_size = if mode == "byte-read" { 1 } else { 4 };
    let info_logger = mode == "info-logger-read";
    let base = if alias { bytes } else { 0 };
    let start = thread_ns();
    let logger = info_logger.then(|| hlog::create_module_logger("bench", hlog::LogLevel::Info).unwrap());
    let mut map = RegisterMap::<(u64, u64)>::new((2 * bytes) as usize, "bench", logger);
    let array_words = if identity { VF_WORDS } else { words };
    let registers: Vec<_> = (0..words / array_words)
        .map(|array| {
            let registers = map.create_reg_multistride::<u32>(
                array * array_words * 4, vec![array_words as usize], vec![4], &format!("DATA{array}"),
            );
            if info_logger { registers } else { registers.no_log() }
        })
        .collect();
    if alias {
        map.map_alias_window(base, 0, bytes).unwrap();
    }
    if callback {
        if value_only {
            #[cfg(feature = "callback-options")]
            registers[0].on_read_value(|ctx, value| {
                ctx.0 += 1;
                Ok::<u32, RegCallbackError>(value ^ CALLBACK_XOR)
            });
        } else if compact_info {
            #[cfg(feature = "callback-options")]
            registers[0].on_read_scalar(|ctx, value, info| {
                ctx.0 += 1;
                Ok::<u32, RegCallbackError>(
                    value ^ CALLBACK_XOR ^ (info.address as u32 >> 2) ^ (info.stored_before as u32 >> 16),
                )
            });
        } else if inspect_info {
            registers[0].on_read(|ctx, value, info| {
                ctx.0 += 1;
                Ok::<u32, RegCallbackError>(
                    value ^ CALLBACK_XOR ^ (info.address as u32 >> 2) ^ (info.stored_before as u32 >> 16),
                )
            });
        } else {
            registers[0].on_read(|ctx, value, _| {
                ctx.0 += 1;
                Ok::<u32, RegCallbackError>(value ^ CALLBACK_XOR)
            });
        }
    }
    if identity {
        let stride = VF_WORDS * 4;
        map.register_identity_repeat_window(
            0, VF_ROUTES.len(), stride, stride, 0, stride, 1, IdentityRemapMode::RedirectBank, "VF",
        )
        .unwrap();
        map.set_identity_resolver(|ctx, request| {
            ctx.1 += 1;
            Ok::<u32, IdentityResolveError>(VF_ROUTES[request.request_id as usize])
        });
    }
    map.finalize().unwrap();
    #[cfg(feature = "callback-options")]
    if mode.starts_with("callback-frozen-") || value_only || compact_info {
        map.freeze_read_bindings().unwrap();
    }
    let setup_ns = thread_ns() - start;
    let addrs = trace(words, mode == "hot-read", base, access_size);
    for i in 0..words {
        registers[(i / array_words) as usize].at((i % array_words) as usize).write(initial(i));
    }
    let mut ctx = (0, 0);
    let mut errors = 0;
    let mut operation = |address, value| {
        if write {
            let r = map.try_mmio_write_sized(&mut ctx, address, value as u64, 4);
            errors += u64::from(r.result != RegMemTxResult::Ok);
            0
        } else {
            let r = map.try_mmio_read_sized(&mut ctx, address, access_size);
            errors += u64::from(r.result != RegMemTxResult::Ok);
            r.value
        }
    };
    run(&mut operation, &addrs, TRACE_LEN);
    let start = thread_ns();
    let checksum = run(&mut operation, &addrs, OPERATIONS);
    let elapsed = thread_ns() - start;
    assert_eq!(errors, 0);
    if write {
        let mut expected: Vec<u32> = (0..words).map(initial).collect();
        for (n, &address) in addrs.iter().enumerate() {
            expected[((address - base) / 4) as usize] = (OPERATIONS - TRACE_LEN + n) as u32;
        }
        for (slot, expected) in expected.into_iter().enumerate() {
            assert_eq!(registers[0].at(slot).read(), expected);
        }
    } else {
        let expected: u64 = addrs
            .iter()
            .map(|&address| {
                let mut slot = (address - base) / 4;
                if identity {
                    slot = VF_ROUTES[(slot / VF_WORDS) as usize] * VF_WORDS + slot % VF_WORDS;
                }
                let value = initial(slot);
                let result = if access_size == 1 {
                    (value >> ((address & 3) * 8)) & 0xff
                } else if inspect_info {
                    value ^ CALLBACK_XOR ^ (address >> 2) ^ (value >> 16)
                } else {
                    value ^ if callback { CALLBACK_XOR } else { 0 }
                };
                u64::from(result)
            })
            .sum();
        assert_eq!(checksum, expected * (OPERATIONS / TRACE_LEN) as u64);
    }
    let calls = (OPERATIONS + TRACE_LEN) as u64;
    assert_eq!(ctx, (if callback { calls } else { 0 }, if identity { calls } else { 0 }));
    println!("{mode} {:.4} {setup_ns} {checksum}", elapsed as f64 / OPERATIONS as f64);
}
