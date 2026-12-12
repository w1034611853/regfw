//! Wide registers and multi-beat transactions (C++ `runtime/wide_access.cpp`).
//!
//! Every access owns its wide values, and a beat is staged and committed limb
//! by limb. Whole values are built only for what reads them: hooks, callbacks,
//! rules, custom behaviors and the log. Transaction slots are borrowed only for
//! short, non-callback updates, so nested dispatch and reset cannot invalidate them.

use std::mem::MaybeUninit;

use crate::access::Resolution;
use crate::behavior::{
    Access, apply_wide_mixed_read, apply_wide_mixed_write, apply_wide_read, apply_wide_rules_read,
    apply_wide_rules_write,
};
use crate::callback::CtxPtr;
use crate::entity::{EntityState, TransactionState};
use crate::map_core::{MapCore, LOG_ERROR, LOG_WARN};
use crate::types::*;

/// Points the access at `values`, storage owned by the calling access.
///
/// Nothing detaches them again: the pointer is read only while the access
/// runs, and the resolution dies with the access that owns the storage. A
/// drop guard that reached the resolution through a saved pointer would use
/// it after the map had borrowed the resolution exclusively.
fn attach_values(r: &mut Resolution<'_>, values: &mut MaybeUninit<WideAccessValues>) {
    r.info.attach_wide(values);
}

/// Ends a commit beat that unwound while its custom behavior ran: the beat
/// was staged before the behavior was asked, so its staging is taken back and
/// the element is what it was before the beat.
struct UndoCommit<'a> {
    node: &'a EntityState,
    linear: u32,
    storage: WideRegData,
    staged: TransactionState,
}

impl Drop for UndoCommit<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            write_storage(self.node, self.linear, &self.storage);
            self.node.update_transaction(self.linear, |state| *state = self.staged.clone());
        }
    }
}

#[inline(always)]
fn covers_top(offset: u32, size: u32, bytes: u32) -> bool {
    offset < bytes && size >= bytes - offset
}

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

#[inline(always)]
fn writable(node: &EntityState) -> WideRegData {
    node.wide().map_or_else(|| WideRegData::from_u64(node.writable_mask), |wide| wide.writable_mask)
}

fn merge(out: &mut WideRegData, base: &WideRegData, part: &WideRegData, mask: &WideRegData, words: usize) {
    *out = *base;
    out.and_not(mask, words);
    let mut selected = *part;
    selected.and(mask, words);
    out.or(&selected, words);
}

fn wide_write_value(
    node: &EntityState,
    ctx: CtxPtr,
    old: &WideRegData,
    input: &WideRegData,
    mask: &WideRegData,
    words: usize,
) -> WideRegData {
    let wide = node.wide();
    match (
        node.custom(),
        wide.and_then(|wide| wide.custom.as_deref()),
        wide.and_then(|wide| wide.rules.as_deref()),
        node.rules.as_deref(),
    ) {
        (Some(custom), _, _, _) => {
            // SAFETY: the adapter was registered with this thunk and ctx type.
            let value = unsafe { (custom.write.call)(custom.write.get(), ctx, old.low_u64(), input.low_u64(), mask.low_u64()) };
            WideRegData::from_u64(value)
        }
        (None, Some(custom), _, _) => {
            // SAFETY: as above.
            unsafe { (custom.write.call)(custom.write.get(), ctx, old, input, mask) }
        }
        (None, None, Some(rules), _) => {
            let mut out = WideRegData::ZERO;
            apply_wide_rules_write(rules, &mut out, old, input, mask, words);
            out
        }
        (None, None, None, Some(rules)) => {
            let mut out = WideRegData::ZERO;
            apply_wide_mixed_write(rules, &mut out, old, input, mask, words);
            out
        }
        (None, None, None, None) => unreachable!("a built-in register commits limb by limb"),
    }
}

fn wide_read_value(node: &EntityState, ctx: CtxPtr, stored: &mut WideRegData, mask: &WideRegData, words: usize) -> WideRegData {
    let wide = node.wide();
    match (
        node.custom(),
        wide.and_then(|wide| wide.custom.as_deref()),
        wide.and_then(|wide| wide.rules.as_deref()),
        node.rules.as_deref(),
    ) {
        (Some(custom), _, _, _) => {
            let mut word = stored.word(0);
            // SAFETY: the adapter was registered with this thunk and ctx type.
            let value = unsafe { (custom.read.call)(custom.read.get(), ctx, &mut word, mask.low_u64()) };
            stored.set_word(0, word);
            WideRegData::from_u64(value)
        }
        (None, Some(custom), _, _) => {
            // SAFETY: as above.
            unsafe { (custom.read.call)(custom.read.get(), ctx, stored, mask) }
        }
        (None, None, Some(rules), _) => {
            let mut out = WideRegData::ZERO;
            apply_wide_rules_read(rules, stored, mask, words, &mut out);
            out
        }
        (None, None, None, Some(rules)) => {
            let mut out = WideRegData::ZERO;
            apply_wide_mixed_read(rules, stored, mask, words, &mut out);
            out
        }
        (None, None, None, None) => {
            let mut out = WideRegData::ZERO;
            apply_wide_read(node.builtin, stored, mask, words, &mut out);
            out
        }
    }
}

#[inline(always)]
fn lane(value: &WideRegData, offset: u32, size: u32, _words: usize) -> RegData {
    if size == 8 && offset % 8 == 0 {
        return value.word((offset / 8) as usize);
    }
    let mut out = 0;
    for byte in 0..size as usize {
        let at = offset as usize + byte;
        out |= ((value.word(at / 8) >> ((at % 8) * 8)) & 0xff) << (byte * 8);
    }
    out & low_mask(size * 8)
}

#[inline(always)]
fn values<'a>(r: &'a Resolution<'_>) -> &'a WideAccessValues {
    r.info.wide_values()
}

/// One bus beat as limbs: `mask` selects the bits of limb `limb`, and of the
/// limb after it when the beat crosses a limb, that carry `data`.
#[derive(Clone, Copy)]
struct Beat {
    limb: usize,
    mask: [RegData; 2],
    data: [RegData; 2],
}

impl Beat {
    #[inline(always)]
    fn new(offset: u32, size: u32, raw: RegData) -> Self {
        let (shift, bits) = (offset % 8 * 8, size * 8);
        // Bits past the end of the limb land in the low bits of the next one.
        let (rest_mask, rest_data) =
            if shift + bits > 64 { (low_mask(bits) >> (64 - shift), raw >> (64 - shift)) } else { (0, 0) };
        Self {
            limb: (offset / 8) as usize,
            mask: [low_mask(bits) << shift, rest_mask],
            data: [raw << shift, rest_data],
        }
    }

    /// Limbs the beat touches: one, or two when it crosses a limb.
    #[inline(always)]
    fn limbs(&self) -> usize {
        1 + usize::from(self.mask[1] != 0)
    }
}

/// Whether an access of `r` needs whole wide values: a hook, a callback or
/// the log reads them, or rules or a custom behavior take the whole register.
#[inline(always)]
fn whole_values(core: &MapCore, r: &Resolution<'_>) -> bool {
    let node = r.node;
    core.pre_access.is_some()
        || r.pre_access.is_some()
        || !node.derivations.is_empty()
        || node.observed::<true>()
        || !node.is_builtin()
        || core.logging()
}

fn transaction_values(r: &mut Resolution<'_>) {
    let node = r.node;
    let (shift, words) = (u32::from(r.info.internal_byte_offset) * 8, node.limbs());
    let stored = read_storage(node, r.linear);
    let (raw, size) = (r.info.raw_data, r.info.size);
    let mut bus_mask = WideRegData::from_u64(low_mask(u32::from(size) * 8));
    bus_mask.shift_left(shift, words);
    let mut bus_data = WideRegData::from_u64(raw);
    bus_data.shift_left(shift, words);
    r.info.write_wide_values(WideAccessValues {
        raw_data: WideRegData::from_u64(raw),
        bus_data,
        bus_mask,
        stored_before: stored,
        stored_after: stored,
    });
    r.info.stored_before = stored.low_u64();
    r.info.stored_after = r.info.stored_before;
}

enum PrepareRead {
    Error(RegMemTxResult),
    Rejected,
}

fn prepare_access(core: &MapCore, ctx: CtxPtr, r: &mut Resolution<'_>) -> Result<(), PrepareRead> {
    if !r.node.derivations.is_empty() || core.log_enabled(LOG_ERROR) {
        transaction_values(r);
    }
    core.prepare(ctx, r).map_err(PrepareRead::Error)?;
    transaction_values(r);
    if core.pre_resolution(ctx, r) {
        Ok(())
    } else {
        Err(PrepareRead::Rejected)
    }
}

fn rejected_read(size: u8) -> RegMmioReadResult {
    RegMmioReadResult {
        value: REG_READ_CALLBACK_ERROR_MAGIC & low_mask(u32::from(size) * 8),
        result: RegMemTxResult::Ok,
    }
}

fn prepare_write(core: &MapCore, ctx: CtxPtr, r: &mut Resolution<'_>, whole: bool) -> Result<(), RegMemTxResult> {
    if !whole {
        // Nothing reads the access: only the geometry of the beat is checked.
        return core.prepare(ctx, r);
    }
    if !r.node.derivations.is_empty() || core.log_enabled(LOG_ERROR) {
        transaction_values(r);
    }
    core.prepare(ctx, r)?;
    transaction_values(r);
    if core.pre_resolution(ctx, r) {
        Ok(())
    } else {
        Err(RegMemTxResult::Ignored)
    }
}

fn complete_read_event(core: &MapCore, ctx: CtxPtr, r: &Resolution<'_>, returned: &WideRegData, source_ok: bool) {
    if !source_ok {
        return;
    }
    let node = r.node;
    let completed = match node.wide() {
        Some(wide) => wide.on_read_complete.as_ref().map(|callback| callback.call(ctx, returned, &r.info)),
        None => node.callbacks().on_read_complete.as_ref().map(|callback| callback.call_full(ctx, returned.low_u64(), &r.info)),
    };
    if let Some(Err(error)) = completed {
        let failure = Failure::from_error(error);
        core.log_error("on_read_complete", &node.name, Some(&r.info), Some(&failure));
    }
}

fn read_value_path(core: &MapCore, ctx: CtxPtr, r: &mut Resolution<'_>, mask: &WideRegData, whole: bool) -> (WideRegData, bool) {
    let node = r.node;
    let words = node.limbs();
    let before = read_storage(node, r.linear);
    let simple = whole && node.is_builtin() && !matches!(node.builtin, Access::Rc | Access::WriteOnly);
    let mut after = before;
    let mut returned = if simple {
        before
    } else {
        let mut returned = wide_read_value(node, ctx, &mut after, mask, words);
        returned.and(&WideRegData::mask(node.value_bits), words);
        write_storage(node, r.linear, &after);
        returned
    };
    let after = if simple { before } else { read_storage(node, r.linear) };
    {
        let values = r.info.wide_values_mut();
        values.stored_before = before;
        values.stored_after = after;
    }
    r.info.stored_before = before.low_u64();
    r.info.stored_after = after.low_u64();
    let mut source_ok = true;
    let read = match node.wide() {
        Some(wide) => wide.read.as_ref().map(|callback| callback.call(ctx, &returned, &r.info)),
        None => node.callbacks().read.as_ref().map(|callback| callback.call_full(ctx, returned.low_u64(), &r.info).map(WideRegData::from_u64)),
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

pub(crate) fn read_wide(core: &MapCore, ctx: CtxPtr, r: &mut Resolution<'_>) -> RegMmioReadResult {
    let mut local = MaybeUninit::uninit();
    attach_values(r, &mut local);
    let invalid = crate::access::invalid_read(r.info.size);
    match prepare_access(core, ctx, r) {
        Ok(()) => {}
        Err(PrepareRead::Rejected) => return rejected_read(r.info.size),
        Err(PrepareRead::Error(result)) => return RegMmioReadResult { value: invalid, result },
    }
    let bus_mask = values(r).bus_mask;
    let (returned, source_ok) = read_value_path(core, ctx, r, &bus_mask, false);
    let lane = lane(&returned, u32::from(r.info.internal_byte_offset), u32::from(r.info.size), r.node.limbs());
    core.access_log(r, lane, "");
    complete_read_event(core, ctx, r, &returned, source_ok);
    RegMmioReadResult { value: lane, result: RegMemTxResult::Ok }
}

pub(crate) fn write_wide(core: &MapCore, ctx: CtxPtr, r: &mut Resolution<'_>, _request: RegData) -> RegMmioWriteResult {
    let mut local = MaybeUninit::uninit();
    attach_values(r, &mut local);
    let whole = whole_values(core, r);
    if let Err(result) = prepare_write(core, ctx, r, whole) {
        return RegMmioWriteResult { result };
    }
    commit_write(core, ctx, r, "", false, whole, None)
}

/// Stores the write of a built-in register limb by limb: the staged beats
/// when `clear_pending`, else the beat of the access itself.
#[inline(always)]
fn commit_builtin(node: &EntityState, r: &Resolution<'_>, clear_pending: bool) {
    if clear_pending {
        let words = node.limbs();
        node.update_transaction(r.linear, |state| {
            node.commit_limbs(r.linear, 0, &state.write_mask.0[..words], &state.write_pending.0[..words]);
            state.drop_staged(words);
        });
    } else {
        let (offset, size) = (u32::from(r.info.internal_byte_offset), u32::from(r.info.size));
        let beat = Beat::new(offset, size, r.info.raw_data);
        node.commit_limbs(r.linear, beat.limb, &beat.mask[..beat.limbs()], &beat.data[..beat.limbs()]);
    }
}

/// Publishes the storage before and after a write, logs the access and runs
/// `on_write`.
fn after_write(core: &MapCore, ctx: CtxPtr, r: &mut Resolution<'_>, old: WideRegData, action: &str) {
    let node = r.node;
    let after = read_storage(node, r.linear);
    {
        let values = r.info.wide_values_mut();
        values.stored_before = old;
        values.stored_after = after;
    }
    r.info.stored_before = old.low_u64();
    r.info.stored_after = after.low_u64();
    core.access_log(r, r.info.stored_after, action);
    let written = match node.wide() {
        Some(wide) => wide.on_write.as_ref().map(|callback| callback.call(ctx, &old, &r.info)),
        None => node.callbacks().on_write.as_ref().map(|callback| callback.call_full(ctx, old.low_u64(), &r.info)),
    };
    if let Some(Err(error)) = written {
        let failure = Failure::from_error(error);
        core.log_error("on_write", &node.name, Some(&r.info), Some(&failure));
    }
}

fn commit_write(
    core: &MapCore,
    ctx: CtxPtr,
    r: &mut Resolution<'_>,
    action: &str,
    clear_pending: bool,
    whole: bool,
    undo: Option<(WideRegData, TransactionState)>,
) -> RegMmioWriteResult {
    let node = r.node;
    if node.is_builtin() {
        if !whole {
            commit_builtin(node, r, clear_pending);
            return RegMmioWriteResult { result: RegMemTxResult::Ok };
        }
        let old = read_storage(node, r.linear);
        commit_builtin(node, r, clear_pending);
        after_write(core, ctx, r, old, action);
        return RegMmioWriteResult { result: RegMemTxResult::Ok };
    }
    // Rules and custom behaviors take the whole register.
    let words = node.limbs();
    let (bus_mask, bus_data) = {
        let values = values(r);
        (values.bus_mask, values.bus_data)
    };
    let old = read_storage(node, r.linear);
    let mut mask = bus_mask;
    mask.and(&writable(node), words);
    let mut input = old;
    input.and_not(&bus_mask, words);
    let mut data = bus_data;
    data.and(&bus_mask, words);
    input.or(&data, words);
    let result = {
        // The custom behavior is user code: it runs between the staging of the
        // beat and its storage, so a panic takes the staging back.
        let _undo = undo.map(|(storage, staged)| UndoCommit {
            node,
            linear: r.linear,
            storage,
            staged,
        });
        wide_write_value(node, ctx, &old, &input, &mask, words)
    };
    let mut after = WideRegData::ZERO;
    merge(&mut after, &old, &result, &mask, words);
    after.and(&WideRegData::mask(node.value_bits), words);
    write_storage(node, r.linear, &after);
    if clear_pending {
        node.update_transaction(r.linear, |state| state.drop_staged(words));
    }
    after_write(core, ctx, r, old, action);
    RegMmioWriteResult { result: RegMemTxResult::Ok }
}

#[inline(always)]
pub(crate) fn native_beat(offset: u32, size: u32, bytes: u32) -> bool {
    if offset % 8 != 0 || offset >= bytes {
        return false;
    }
    let tail = bytes - offset;
    (size == 8 && tail >= 8) || (matches!(tail, 1 | 2 | 4) && size == tail)
}

pub(crate) fn write_transaction(core: &MapCore, ctx: CtxPtr, r: &mut Resolution<'_>, _request: RegData) -> RegMmioWriteResult {
    let mut local = MaybeUninit::uninit();
    attach_values(r, &mut local);
    let node = r.node;
    let (offset, size, bytes) = (
        u32::from(r.info.internal_byte_offset),
        u32::from(r.info.size),
        u32::from(node.value_bytes),
    );
    if node.transaction_policy.write == WriteMode::NativeOnly {
        if !native_beat(offset, size, bytes) {
            return RegMmioWriteResult { result: RegMemTxResult::Unsupported };
        }
        return write_wide(core, ctx, r, _request);
    }
    let whole = whole_values(core, r);
    if let Err(result) = prepare_write(core, ctx, r, whole) {
        return RegMmioWriteResult { result };
    }
    let commit = match node.transaction_policy.write {
        WriteMode::LowToHigh => covers_top(offset, size, bytes),
        _ => offset == 0,
    };
    let beat = Beat::new(offset, size, r.info.raw_data);
    let lanes = beat.limbs();
    // What a custom behavior that unwinds gives back (see `commit_write`).
    let undo = commit
        && (node.custom().is_some() || node.wide().is_some_and(|wide| wide.custom.is_some()));
    let undo = undo.then(|| {
        let storage = read_storage(node, r.linear);
        node.update_transaction(r.linear, |state| (storage, state.clone()))
    });
    node.update_transaction(r.linear, |state| state.stage(beat.limb, &beat.mask[..lanes], &beat.data[..lanes]));
    if !commit {
        core.access_log(r, r.info.raw_data, "stage-write");
        return RegMmioWriteResult { result: RegMemTxResult::Ok };
    }
    if whole {
        // Hooks and callbacks see the staged value as what the bus wrote.
        node.update_transaction(r.linear, |state| {
            let values = r.info.wide_values_mut();
            values.bus_data = state.write_pending;
            values.bus_mask = state.write_mask;
            r.info.bus_data = state.write_pending.low_u64();
            r.info.bus_mask = state.write_mask.low_u64();
        });
    }
    commit_write(core, ctx, r, "commit-write", true, whole, undo)
}

pub(crate) fn read_transaction(core: &MapCore, ctx: CtxPtr, r: &mut Resolution<'_>) -> RegMmioReadResult {
    let mut local = MaybeUninit::uninit();
    attach_values(r, &mut local);
    let node = r.node;
    let (invalid, mode) = (crate::access::invalid_read(r.info.size), node.transaction_policy.read);
    let (offset, size, bytes) = (
        u32::from(r.info.internal_byte_offset),
        u32::from(r.info.size),
        u32::from(node.value_bytes),
    );
    if mode == ReadMode::NativeOnly {
        if !native_beat(offset, size, bytes) {
            return RegMmioReadResult { value: invalid, result: RegMemTxResult::Unsupported };
        }
        return read_wide(core, ctx, r);
    }
    match prepare_access(core, ctx, r) {
        Ok(()) => {}
        Err(PrepareRead::Rejected) => return rejected_read(r.info.size),
        Err(PrepareRead::Error(result)) => return RegMmioReadResult { value: invalid, result },
    }
    let words = node.limbs();
    match mode {
        ReadMode::LowToHigh => snapshot_read(core, ctx, r, offset == 0, covers_top(offset, size, bytes), offset, size, words),
        ReadMode::HighToLow => snapshot_read(core, ctx, r, covers_top(offset, size, bytes), offset == 0, offset, size, words),
        _ => latched_read(core, ctx, r, offset, size, words),
    }
}

fn snapshot_read(
    core: &MapCore,
    ctx: CtxPtr,
    r: &mut Resolution<'_>,
    start: bool,
    complete: bool,
    offset: u32,
    size: u32,
    words: usize,
) -> RegMmioReadResult {
    let node = r.node;
    let invalid = crate::access::invalid_read(r.info.size);
    if !start && !node.has_read_snapshot(r.linear) {
        core.emit(
            LOG_WARN,
            "read-without-start",
            &node.name,
            Some(&r.info),
            0,
            "",
            &format!(
                "register={} width={} bits; received byte offset={offset} size={size}; no active read snapshot",
                node.name, node.value_bits
            ),
        );
        return RegMmioReadResult { value: invalid, result: RegMemTxResult::Unsupported };
    }
    let (returned, source_ok) = if start {
        node.update_transaction(r.linear, |state| state.has_read_snapshot = false);
        let generation = node.generation.get();
        let (returned, source_ok) = read_value_path(core, ctx, r, &WideRegData::mask(node.value_bits), true);
        if node.generation.get() == generation {
            node.update_transaction(r.linear, |state| {
                state.snapshot = returned;
                state.has_read_snapshot = !complete;
                state.read_source_ok = source_ok;
            });
        }
        (returned, source_ok)
    } else {
        node.update_transaction(r.linear, |state| {
            if complete {
                state.has_read_snapshot = false;
            }
            (state.snapshot, state.read_source_ok)
        })
    };
    let lane = lane(&returned, offset, size, words);
    let action = if start { "snapshot-read" } else if complete { "complete-read" } else { "snapshot-lane" };
    core.access_log(r, lane, action);
    if complete {
        complete_read_event(core, ctx, r, &returned, source_ok);
    }
    RegMmioReadResult { value: lane, result: RegMemTxResult::Ok }
}

fn latched_read(
    core: &MapCore,
    ctx: CtxPtr,
    r: &mut Resolution<'_>,
    offset: u32,
    size: u32,
    words: usize,
) -> RegMmioReadResult {
    let node = r.node;
    let mode = node.transaction_policy.read;
    let top = covers_top(offset, size, u32::from(node.value_bytes));
    let bus_mask = values(r).bus_mask;
    let generation = node.generation.get();
    let (mut returned, source_ok) = read_value_path(core, ctx, r, &bus_mask, false);
    let mut consumed = false;
    if node.generation.get() == generation {
        node.update_transaction(r.linear, |state| {
            if state.latch == Some((offset, size as u8)) {
                let mut window = WideRegData::from_u64(low_mask(size * 8));
                window.shift_left(offset * 8, words);
                let mut latched = state.snapshot;
                latched.and(&window, words);
                returned.and_not(&window, words);
                returned.or(&latched, words);
                state.latch = None;
                consumed = true;
            } else {
                let neighbor = match mode {
                    ReadMode::LatchHighOnLowRead if offset == 0 && !top => Some((size, size as u8)),
                    ReadMode::LatchLowOnHighRead if top && offset >= size => Some((offset - size, size as u8)),
                    _ => None,
                };
                if let Some(neighbor) = neighbor {
                    state.latch = Some(neighbor);
                    state.snapshot = read_storage(node, r.linear);
                }
            }
        });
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
    RegMmioReadResult { value: lane, result: RegMemTxResult::Ok }
}
