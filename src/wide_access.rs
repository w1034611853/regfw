//! Wide registers and multi-beat transactions (C++ `runtime/wide_access.cpp`).
//!
//! Every register wider than 64 bits and every register with a transaction
//! policy runs through one value path: an access is a `WideRegData` with a
//! limb count, whatever the bus size of the beat. Scalar and wide registers
//! differ only in where their callbacks live.

use crate::access::Resolution;
use crate::behavior::{apply_wide_mixed_read, apply_wide_mixed_write, apply_wide_read, apply_wide_write};
use crate::callback::CtxPtr;
use crate::entity::{EntityState, TransactionState};
use crate::map_core::{MapCore, LOG_ERROR, LOG_WARN};
use crate::types::*;

/// True when a beat covers the last logical byte of a register of `bytes`.
#[inline(always)]
fn covers_top(offset: u32, size: u32, bytes: u32) -> bool {
    (offset + size).min(bytes) == bytes
}

/// Whole storage of an element, whatever the register width.
#[inline(always)]
fn read_storage(node: &EntityState, index: u32) -> WideRegData {
    if node.is_wide() {
        let mut out = WideRegData::ZERO;
        node.read_wide(index, &mut out);
        out
    } else {
        WideRegData::from_u64(node.read_scalar(index))
    }
}

#[inline(always)]
fn write_storage(node: &EntityState, index: u32, value: &WideRegData) {
    if node.is_wide() {
        node.write_wide(index, value);
    } else {
        node.write_scalar(index, value.low_u64());
    }
}

/// Bits of the register a bus write may change.
#[inline(always)]
fn writable(node: &EntityState) -> WideRegData {
    node.wide().map_or_else(|| WideRegData::from_u64(node.writable_mask), |wide| wide.writable_mask)
}

/// `out` = `base` without the bits of `mask`, then `part` where `mask` is set.
#[inline(always)]
fn merge(out: &mut WideRegData, base: &WideRegData, part: &WideRegData, mask: &WideRegData, words: usize) {
    *out = *base;
    out.and_not(mask, words);
    let mut selected = *part;
    selected.and(mask, words);
    out.or(&selected, words);
}

/// New storage after writing `input` through `mask`.
#[inline(always)]
fn wide_write_value(
    node: &EntityState,
    ctx: CtxPtr,
    old: &WideRegData,
    input: &WideRegData,
    mask: &WideRegData,
    words: usize,
) -> WideRegData {
    let wide = node.wide();
    match (node.custom.as_ref(), node.rules.as_deref(), wide.and_then(|wide| wide.custom.as_deref())) {
        (Some(custom), _, _) => {
            // SAFETY: the adapter was registered with this thunk and ctx type.
            let value = unsafe { (custom.write.call)(custom.write.get(), ctx, old.low_u64(), input.low_u64(), mask.low_u64()) };
            WideRegData::from_u64(value)
        }
        (None, Some(rules), _) => {
            let mut out = WideRegData::ZERO;
            apply_wide_mixed_write(rules, &mut out, old, input, mask, words);
            out
        }
        (None, None, Some(custom)) => {
            // SAFETY: as above.
            unsafe { (custom.write.call)(custom.write.get(), ctx, old, input, mask) }
        }
        (None, None, None) => {
            let mut out = WideRegData::ZERO;
            apply_wide_write(node.builtin, &mut out, old, input, mask, words);
            out
        }
    }
}

/// Value read from `stored` through `mask`. A custom or clear-on-read
/// behavior may change `stored`.
#[inline(always)]
fn wide_read_value(node: &EntityState, ctx: CtxPtr, stored: &mut WideRegData, mask: &WideRegData, words: usize) -> WideRegData {
    let wide = node.wide();
    match (node.custom.as_ref(), node.rules.as_deref(), wide.and_then(|wide| wide.custom.as_deref())) {
        (Some(custom), _, _) => {
            let mut word = stored.word(0);
            // SAFETY: the adapter was registered with this thunk and ctx type.
            let value = unsafe { (custom.read.call)(custom.read.get(), ctx, &mut word, mask.low_u64()) };
            stored.set_word(0, word);
            WideRegData::from_u64(value)
        }
        (None, Some(rules), _) => {
            let mut out = WideRegData::ZERO;
            apply_wide_mixed_read(rules, stored, mask, words, &mut out);
            out
        }
        (None, None, Some(custom)) => {
            // SAFETY: as above.
            unsafe { (custom.read.call)(custom.read.get(), ctx, stored, mask) }
        }
        (None, None, None) => {
            let mut out = WideRegData::ZERO;
            apply_wide_read(node.builtin, stored, mask, words, &mut out);
            out
        }
    }
}

/// Bus lane of a beat: `size` bytes of `value` at `offset`.
#[inline(always)]
fn lane(value: &WideRegData, offset: u32, size: u32, words: usize) -> RegData {
    let mut shifted = *value;
    shifted.shift_right(offset * 8, words);
    shifted.low_u64() & low_mask(size * 8)
}

/// Fills the values of the access from its info and the register storage.
/// Access info of a wide register then borrows the map's value cell, so the
/// callers update the cell's fields in place, never through `&mut`.
fn transaction_values<'m>(core: &'m MapCore, r: &mut Resolution<'m>) -> Result<(), Failure> {
    let node = r.node;
    let cell = core.wide.get();
    let (shift, words) = (u32::from(r.info.internal_byte_offset) * 8, node.limbs());
    // SAFETY: one access at a time.
    unsafe {
        (*cell).raw_data = WideRegData::from_u64(r.info.raw_data);
        (*cell).bus_mask = WideRegData::from_u64(low_mask(u32::from(r.info.size) * 8));
        (*cell).bus_mask.shift_left(shift, words);
        (*cell).bus_data = (*cell).raw_data;
        (*cell).bus_data.shift_left(shift, words);
        (*cell).stored_before = read_storage(node, r.linear);
        (*cell).stored_after = (*cell).stored_before;
        r.info.stored_before = (*cell).stored_before.low_u64();
        r.info.stored_after = r.info.stored_before;
        if node.is_wide() {
            r.info.wide_values = Some(&*cell);
        }
    }
    Ok(())
}

/// Hooks, index mapping and the value refresh every transaction access needs.
fn prepare_access<'m>(core: &'m MapCore, ctx: CtxPtr, r: &mut Resolution<'m>) -> Result<(), RegMemTxResult> {
    if !r.node.derivations.is_empty() || core.log_enabled(LOG_ERROR) {
        if let Err(failure) = transaction_values(core, r) {
            return Err(failure.result);
        }
    }
    core.prepare(ctx, r)?;
    if let Err(failure) = transaction_values(core, r) {
        return Err(failure.result);
    }
    if core.pre_resolution(ctx, r) {
        Ok(())
    } else {
        Err(RegMemTxResult::Ignored)
    }
}

/// Result of a failed write request of a transaction path.
fn write_failure(core: &MapCore, r: &Resolution<'_>, request: RegData, failure: Failure) -> RegMemTxResult {
    core.request_error(RegTransactionKind::Write, r.info.address, request, r.info.size, &failure)
}

fn prepare_write<'m>(core: &'m MapCore, ctx: CtxPtr, r: &mut Resolution<'m>, request: RegData) -> Result<(), RegMemTxResult> {
    if !r.node.derivations.is_empty() || core.log_enabled(LOG_ERROR) {
        if let Err(failure) = transaction_values(core, r) {
            return Err(write_failure(core, r, request, failure));
        }
    }
    core.prepare(ctx, r)?;
    if let Err(failure) = transaction_values(core, r) {
        return Err(write_failure(core, r, request, failure));
    }
    if core.pre_resolution(ctx, r) {
        Ok(())
    } else {
        Err(RegMemTxResult::Ignored)
    }
}

/// `on_read_complete` of the register; skipped when `on_read` failed.
fn complete_read_event(core: &MapCore, ctx: CtxPtr, r: &Resolution<'_>, returned: &WideRegData, source_ok: bool) {
    if !source_ok {
        return;
    }
    let node = r.node;
    let completed = match node.wide() {
        Some(wide) => wide.on_read_complete.as_ref().map(|callback| callback.call(ctx, returned, &r.info)),
        None => node.on_read_complete.as_ref().map(|callback| callback.call_full(ctx, returned.low_u64(), &r.info)),
    };
    if let Some(Err(error)) = completed {
        let failure = Failure::from_error(error);
        core.log_error("on_read_complete", &node.name, Some(&r.info), Some(&failure));
    }
}

/// Runs the read behavior of the access and `on_read`. Returns the value the
/// register produces and whether `on_read` succeeded.
fn read_value_path<'m>(core: &'m MapCore, ctx: CtxPtr, r: &mut Resolution<'m>, mask: &WideRegData) -> (WideRegData, bool) {
    let node = r.node;
    let (cell, words) = (core.wide.get(), node.limbs());
    let before = read_storage(node, r.linear);
    let mut after = before;
    let mut returned = wide_read_value(node, ctx, &mut after, mask, words);
    returned.and(&WideRegData::mask(node.value_bits), words);
    write_storage(node, r.linear, &after);
    let after = read_storage(node, r.linear);
    // SAFETY: one access at a time.
    unsafe {
        (*cell).stored_before = before;
        (*cell).stored_after = after;
    }
    r.info.stored_before = before.low_u64();
    r.info.stored_after = after.low_u64();
    let mut source_ok = true;
    let read = match node.wide() {
        Some(wide) => wide.read.as_ref().map(|callback| callback.call(ctx, &returned, &r.info)),
        None => node.read.as_ref().map(|callback| callback.call_full(ctx, returned.low_u64(), &r.info).map(WideRegData::from_u64)),
    };
    match read {
        Some(Ok(value)) => {
            returned = value;
            returned.and(&WideRegData::mask(node.value_bits), words);
        }
        Some(Err(error)) => {
            let failure = Failure::from_error(error);
            core.log_error("on_read", &node.name, Some(&r.info), Some(&failure));
            source_ok = false;
            returned = WideRegData::from_u64(REG_READ_CALLBACK_ERROR_MAGIC);
        }
        None => {}
    }
    (returned, source_ok)
}

/// Read of a register whose beats are independent.
pub(crate) fn read_wide<'m>(core: &'m MapCore, ctx: CtxPtr, r: &mut Resolution<'m>) -> RegMmioReadResult {
    let (node, invalid) = (r.node, crate::access::invalid_read(r.info.size));
    if let Err(result) = prepare_access(core, ctx, r) {
        return RegMmioReadResult { value: invalid, result };
    }
    let bus_mask = unsafe { (*core.wide.get()).bus_mask };
    let (returned, source_ok) = read_value_path(core, ctx, r, &bus_mask);
    let lane = lane(&returned, u32::from(r.info.internal_byte_offset), u32::from(r.info.size), node.limbs());
    core.access_log(r, lane, "");
    complete_read_event(core, ctx, r, &returned, source_ok);
    RegMmioReadResult {
        value: lane,
        result: RegMemTxResult::Ok,
    }
}

/// Write of a register whose beats are independent.
pub(crate) fn write_wide<'m>(core: &'m MapCore, ctx: CtxPtr, r: &mut Resolution<'m>, request: RegData) -> RegMmioWriteResult {
    if let Err(result) = prepare_write(core, ctx, r, request) {
        return RegMmioWriteResult { result };
    }
    commit_write(core, ctx, r, "")
}

/// Stores the access through the register behavior and runs `on_write` with
/// the value the register held before. `action` names the step in the log.
fn commit_write<'m>(core: &'m MapCore, ctx: CtxPtr, r: &mut Resolution<'m>, action: &str) -> RegMmioWriteResult {
    let node = r.node;
    let (cell, words) = (core.wide.get(), node.limbs());
    let old;
    // SAFETY: one access at a time; the cell is written in place.
    unsafe {
        old = read_storage(node, r.linear);
        let mut mask = (*cell).bus_mask;
        mask.and(&writable(node), words);
        let mut input = old;
        input.and_not(&(*cell).bus_mask, words);
        let mut data = (*cell).bus_data;
        data.and(&(*cell).bus_mask, words);
        input.or(&data, words);
        let result = wide_write_value(node, ctx, &old, &input, &mask, words);
        let mut after = WideRegData::ZERO;
        merge(&mut after, &old, &result, &mask, words);
        write_storage(node, r.linear, &after);
        let after = read_storage(node, r.linear);
        (*cell).stored_before = old;
        (*cell).stored_after = after;
        r.info.stored_before = old.low_u64();
        r.info.stored_after = after.low_u64();
    }
    core.access_log(r, r.info.stored_after, action);
    let written = match node.wide() {
        Some(wide) => wide.on_write.as_ref().map(|callback| callback.call(ctx, &old, &r.info)),
        None => node.on_write.as_ref().map(|callback| callback.call_full(ctx, old.low_u64(), &r.info)),
    };
    if let Some(Err(error)) = written {
        let failure = Failure::from_error(error);
        core.log_error("on_write", &node.name, Some(&r.info), Some(&failure));
    }
    RegMmioWriteResult {
        result: RegMemTxResult::Ok,
    }
}
// ---------------------------------------------------------------------------
// Multi-beat transactions
// ---------------------------------------------------------------------------

/// True when a beat is a whole native word inside the register.
#[inline(always)]
fn native_beat(offset: u32, size: u32, bytes: u32) -> bool {
    size == 8 && offset % 8 == 0 && offset + size <= word_end(bytes)
}

/// Write of a register whose beats are staged and committed together by the
/// beat that covers the end of the value.
pub(crate) fn write_transaction<'m>(
    core: &'m MapCore,
    ctx: CtxPtr,
    r: &mut Resolution<'m>,
    request: RegData,
) -> RegMmioWriteResult {
    let node = r.node;
    let (offset, size, bytes) = (
        u32::from(r.info.internal_byte_offset),
        u32::from(r.info.size),
        u32::from(node.value_bytes),
    );
    if node.transaction_policy.write == WriteMode::NativeOnly {
        if !native_beat(offset, size, bytes) {
            return RegMmioWriteResult {
                result: RegMemTxResult::Unsupported,
            };
        }
        return write_wide(core, ctx, r, request);
    }
    if let Err(result) = prepare_write(core, ctx, r, request) {
        return RegMmioWriteResult { result };
    }
    // Fetched after the hooks: they may start transactions on this register.
    let state = node.transaction_slot(r.linear);
    let (cell, words) = (core.wide.get(), node.limbs());
    let commit = match node.transaction_policy.write {
        WriteMode::LowToHigh => covers_top(offset, size, bytes),
        _ => offset == 0,
    };
    let mut staged = false;
    // SAFETY: one access at a time; the cell is written in place.
    unsafe {
        let mut pending = (*state).write_pending;
        pending.and_not(&(*cell).bus_mask, words);
        let mut data = (*cell).bus_data;
        data.and(&(*cell).bus_mask, words);
        pending.or(&data, words);
        let mut mask = (*state).write_mask;
        mask.or(&(*cell).bus_mask, words);
        if commit {
            // The committing beat carries everything staged before it.
            (*cell).bus_data = pending;
            (*cell).bus_mask = mask;
            (*state).write_pending = WideRegData::ZERO;
            (*state).write_mask = WideRegData::ZERO;
        } else {
            (*state).write_pending = pending;
            (*state).write_mask = mask;
            staged = true;
        }
    }
    if staged {
        core.access_log(r, r.info.raw_data, "stage-write");
        return RegMmioWriteResult {
            result: RegMemTxResult::Ok,
        };
    }
    r.info.bus_data = unsafe { (*cell).bus_data.low_u64() };
    r.info.bus_mask = unsafe { (*cell).bus_mask.low_u64() };
    let result = commit_write(core, ctx, r, "commit-write");
    node.prune_transaction(r.linear, words);
    result
}

/// Read of a register whose beats share one snapshot, or latch a window for
/// the next beat.
pub(crate) fn read_transaction<'m>(core: &'m MapCore, ctx: CtxPtr, r: &mut Resolution<'m>) -> RegMmioReadResult {
    let node = r.node;
    let (invalid, mode) = (crate::access::invalid_read(r.info.size), node.transaction_policy.read);
    let (offset, size, bytes) = (
        u32::from(r.info.internal_byte_offset),
        u32::from(r.info.size),
        u32::from(node.value_bytes),
    );
    if mode == ReadMode::NativeOnly {
        if !native_beat(offset, size, bytes) {
            return RegMmioReadResult {
                value: invalid,
                result: RegMemTxResult::Unsupported,
            };
        }
        return read_wide(core, ctx, r);
    }
    if let Err(result) = prepare_access(core, ctx, r) {
        return RegMmioReadResult {
            value: invalid,
            result,
        };
    }
    let state = node.transaction_slot(r.linear);
    let words = node.limbs();
    match mode {
        ReadMode::LowToHigh => {
            snapshot_read(core, ctx, r, state, offset == 0, covers_top(offset, size, bytes), offset, size, words)
        }
        ReadMode::HighToLow => {
            snapshot_read(core, ctx, r, state, covers_top(offset, size, bytes), offset == 0, offset, size, words)
        }
        _ => latched_read(core, ctx, r, state, offset, size, words),
    }
}

/// `LowToHigh` and `HighToLow` reads: the start beat reads the whole register
/// once, later beats consume the snapshot.
#[allow(clippy::too_many_arguments)]
fn snapshot_read<'m>(
    core: &'m MapCore,
    ctx: CtxPtr,
    r: &mut Resolution<'m>,
    state: *mut TransactionState,
    start: bool,
    complete: bool,
    offset: u32,
    size: u32,
    words: usize,
) -> RegMmioReadResult {
    let node = r.node;
    let invalid = crate::access::invalid_read(r.info.size);
    // SAFETY: one access at a time.
    if !start && !unsafe { (*state).has_read_snapshot } {
        node.prune_transaction(r.linear, words);
        core.emit(
            LOG_WARN,
            "read-without-start",
            &node.name,
            Some(&r.info),
            0,
            "",
            &format!(
                "register={} width={} bits; received byte offset={offset} size={size}; no active read snapshot",
                node.name,
                node.value_bits
            ),
        );
        return RegMmioReadResult {
            value: invalid,
            result: RegMemTxResult::Unsupported,
        };
    }
    let (returned, source_ok) = if start {
        // SAFETY: one access at a time.
        unsafe { (*state).has_read_snapshot = false };
        // The start beat reads the whole register whatever lane it carries.
        let (returned, source_ok) = read_value_path(core, ctx, r, &WideRegData::mask(node.value_bits));
        // SAFETY: one access at a time.
        unsafe {
            (*state).snapshot = returned;
            (*state).has_read_snapshot = !complete;
            (*state).read_source_ok = source_ok;
        }
        (returned, source_ok)
    } else {
        // SAFETY: one access at a time.
        unsafe {
            let (returned, source_ok) = ((*state).snapshot, (*state).read_source_ok);
            if complete {
                (*state).has_read_snapshot = false;
            }
            (returned, source_ok)
        }
    };
    let lane = lane(&returned, offset, size, words);
    let action = if start {
        "snapshot-read"
    } else if complete {
        "complete-read"
    } else {
        "snapshot-lane"
    };
    core.access_log(r, lane, action);
    if complete {
        complete_read_event(core, ctx, r, &returned, source_ok);
    }
    node.prune_transaction(r.linear, words);
    RegMmioReadResult {
        value: lane,
        result: RegMemTxResult::Ok,
    }
}

/// `LatchHighOnLowRead` and `LatchLowOnHighRead`: every beat reads on its
/// own. A beat at one end of the register latches the window next to it, and
/// the next beat on that window returns the latched bits.
fn latched_read<'m>(
    core: &'m MapCore,
    ctx: CtxPtr,
    r: &mut Resolution<'m>,
    state: *mut TransactionState,
    offset: u32,
    size: u32,
    words: usize,
) -> RegMmioReadResult {
    let node = r.node;
    let mode = node.transaction_policy.read;
    let top = covers_top(offset, size, u32::from(node.value_bytes));
    let bus_mask = unsafe { (*core.wide.get()).bus_mask };
    let (mut returned, source_ok) = read_value_path(core, ctx, r, &bus_mask);
    let mut consumed = false;
    // SAFETY: one access at a time.
    unsafe {
        if (*state).latch == Some((offset, size as u8)) {
            // This beat returns the window its neighbor latched.
            let mut window = WideRegData::from_u64(low_mask(size * 8));
            window.shift_left(offset * 8, words);
            let mut latched = (*state).snapshot;
            latched.and(&window, words);
            returned.and_not(&window, words);
            returned.or(&latched, words);
            (*state).latch = None;
            consumed = true;
        } else {
            let neighbor = match mode {
                ReadMode::LatchHighOnLowRead if offset == 0 && !top => Some((size, size as u8)),
                ReadMode::LatchLowOnHighRead if top && offset >= size => Some((offset - size, size as u8)),
                _ => None,
            };
            if let Some(neighbor) = neighbor {
                (*state).latch = Some(neighbor);
                // The neighbor window is served from the register as this
                // beat left it, not from the beat's own lane.
                (*state).snapshot = read_storage(node, r.linear);
            }
        }
    }
    let lane = lane(&returned, offset, size, words);
    let action = match (mode, consumed) {
        (ReadMode::LatchHighOnLowRead, true) => "read-latched-high",
        (ReadMode::LatchHighOnLowRead, false) => "latch-high",
        (ReadMode::LatchLowOnHighRead, true) => "read-latched-low",
        _ => "latch-low",
    };
    core.access_log(r, lane, action);
    complete_read_event(core, ctx, r, &returned, source_ok);
    node.prune_transaction(r.linear, words);
    RegMmioReadResult {
        value: lane,
        result: RegMemTxResult::Ok,
    }
}
