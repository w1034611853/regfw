//! Register snapshots: the versioned checkpoint, the raw value image and the
//! compact byte stream (C++ `src/snapshot/`).
//!
//! A snapshot covers the `SnapshotKind::Migratable` registers, ordered by
//! `order` and `stable_id`. Loading runs no callback: values and in-flight
//! multi-beat transactions return exactly as they were, so the beats after a
//! load resume where the beats before the save stopped. Everything is
//! validated before the first value is written, and a rejected snapshot leaves
//! the map untouched.

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::entity::{EntityState, TransactionState};
use crate::map_core::{MapCore, RegisterBank, RegisterMap};
use crate::types::{
    low_mask, Error, ReadMode, RegData, SnapshotEntityRuntime, SnapshotKind, SnapshotLayoutDesc, SnapshotSchema,
    SnapshotTransactionState, VersionedSnapshot, WideRegData, WriteMode, SNAPSHOT_FORMAT_VERSION,
};

/// `REGFWCMP`
const COMPACT_MAGIC: u64 = 0x5245_4746_5743_4d50;
const COMPACT_VERSION: u64 = 1;
/// Magic, version, layout hash, byte count, value bytes, transaction records.
const COMPACT_HEADER_BYTES: usize = 6 * 8;
/// Slot, element and flags of one transaction record.
const RECORD_HEADER_BYTES: usize = 24;
/// `(offset, size)` of the window a latched read armed.
const LATCH_BYTES: usize = 8;
const FLAG_READ_SNAPSHOT: u64 = 1;
const FLAG_READ_FAILED: u64 = 2;
const FLAG_WRITE: u64 = 4;
/// Not in the C++ stream: `read_snapshot` holds the latched window and the
/// record ends with the 8 bytes `(offset, size)` of that window.
const FLAG_LATCH: u64 = 8;
const FLAG_KNOWN: u64 = FLAG_READ_SNAPSHOT | FLAG_READ_FAILED | FLAG_WRITE | FLAG_LATCH;

fn invalid<T>(message: &str) -> Result<T, Error> {
    Err(Error::snapshot(message))
}

fn add_bytes(total: usize, count: usize, width: usize) -> Result<usize, Error> {
    count
        .checked_mul(width)
        .and_then(|added| total.checked_add(added))
        .ok_or_else(|| Error::snapshot("compact snapshot size overflow"))
}

fn word_count(bytes: usize) -> usize {
    bytes / 8 + usize::from(bytes % 8 != 0)
}

/// Value words of one register of `bits`.
fn pack(value: &WideRegData, bits: u32) -> Vec<RegData> {
    (0..WideRegData::limbs(bits)).map(|i| value.word(i)).collect()
}

fn check_words(words: &[RegData], bits: u32) -> Result<(), Error> {
    if words.len() != WideRegData::limbs(bits) {
        return invalid("snapshot payload width mismatch");
    }
    let tail = bits % 64;
    if tail != 0 && words[words.len() - 1] & !low_mask(tail) != 0 {
        return invalid("snapshot payload has bits beyond register width");
    }
    Ok(())
}

fn unpack(words: &[RegData], bits: u32) -> Result<WideRegData, Error> {
    check_words(words, bits)?;
    let mut out = WideRegData::ZERO;
    for (i, &word) in words.iter().enumerate() {
        out.set_word(i, word);
    }
    Ok(out)
}

/// Dimensions a slot lists: those of the register's rank, `[1]` for a scalar.
fn dimensions(node: &EntityState) -> &[u32] {
    &node.dims[..node.rank.max(1) as usize]
}

/// Strides a slot lists; a scalar has one, of 0.
fn strides(node: &EntityState) -> &[u64] {
    if node.rank == 0 {
        &[0]
    } else {
        &node.layout.strides[..]
    }
}

/// Read policy of a slot. The C++ format numbers its modes first; the modes
/// only this framework has follow them.
fn read_code(mode: ReadMode) -> u32 {
    match mode {
        ReadMode::Independent => 0,
        ReadMode::LowToHigh => 1,
        ReadMode::HighToLow => 2,
        ReadMode::NativeOnly => 3,
        ReadMode::LatchHighOnLowRead => 4,
        ReadMode::LatchLowOnHighRead => 5,
    }
}

fn write_code(mode: WriteMode) -> u32 {
    match mode {
        WriteMode::Independent => 0,
        WriteMode::LowToHigh => 1,
        WriteMode::HighToLow => 2,
        WriteMode::NativeOnly => 3,
    }
}

/// Registers with an order come first, ordered; the rest follow by `stable_id`.
fn snapshot_order(a: &EntityState, b: &EntityState) -> Ordering {
    let (x, y) = (&a.snapshot, &b.snapshot);
    match (x.order, y.order) {
        (Some(x), Some(y)) => x.cmp(&y).then_with(|| a.snapshot.stable_id.cmp(&b.snapshot.stable_id)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.snapshot.stable_id.cmp(&b.snapshot.stable_id),
    }
}

/// FNV-1a over the layout. The versioned schema and the compact stream carry
/// the same digest.
struct LayoutHash(u64);

impl LayoutHash {
    fn new(slots: usize) -> Self {
        let mut hash = Self(0xcbf2_9ce4_8422_2325);
        hash.integer(u64::from(SNAPSHOT_FORMAT_VERSION), 4);
        hash.integer(slots as u64, 8);
        hash
    }

    fn byte(&mut self, value: u8) {
        self.0 = (self.0 ^ u64::from(value)).wrapping_mul(0x100_0000_01b3);
    }

    fn integer(&mut self, value: u64, bytes: usize) {
        for i in 0..bytes {
            self.byte((value >> (i * 8)) as u8);
        }
    }

    /// Hashes one register as the slot that starts at word `start`.
    fn slot(&mut self, node: &EntityState, start: usize) {
        let meta = &node.snapshot;
        self.integer(meta.stable_id.len() as u64, 8);
        for &byte in meta.stable_id.as_bytes() {
            self.byte(byte);
        }
        self.integer(u64::from(meta.order.is_some()), 1);
        self.integer(u64::from(meta.order.unwrap_or(0)), 4);
        self.integer(start as u64, 8);
        self.integer(node.snapshot_words() as u64, 8);
        self.integer(if node.is_wide() { u64::from(node.value_bits) } else { 0 }, 4);
        self.integer(u64::from(node.value_bits), 4);
        let dimensions = dimensions(node);
        self.integer(dimensions.len() as u64, 8);
        for &dimension in dimensions {
            self.integer(u64::from(dimension), 8);
        }
        self.integer(strides(node).len() as u64, 8);
        for &stride in strides(node) {
            self.integer(stride, 8);
        }
        self.integer(u64::from(read_code(node.transaction_policy.read)), 4);
        self.integer(u64::from(write_code(node.transaction_policy.write)), 4);
    }
}

/// What one in-flight state carries; zero for an idle element.
fn transaction_flags(state: &TransactionState, words: usize) -> u64 {
    u64::from(state.has_read_snapshot)
        | (u64::from(!state.read_source_ok) << 1)
        | (u64::from(!state.write_mask.is_zero(words)) << 2)
        | (u64::from(state.latch.is_some()) << 3)
}

/// Versioned record of the in-flight state of one element.
fn transaction_record(node: &EntityState, element: u32, state: &TransactionState) -> SnapshotTransactionState {
    let bits = node.value_bits;
    let write = !state.write_mask.is_zero(node.limbs());
    SnapshotTransactionState {
        element: u64::from(element),
        has_read_snapshot: state.has_read_snapshot,
        read_source_ok: state.read_source_ok,
        read_snapshot: if state.has_read_snapshot || state.latch.is_some() {
            pack(&state.snapshot, bits)
        } else {
            Vec::new()
        },
        write_pending: if write {
            pack(&state.write_pending, bits)
        } else {
            Vec::new()
        },
        write_mask: if write {
            pack(&state.write_mask, bits)
        } else {
            Vec::new()
        },
        latch: state.latch,
    }
}

/// Appends the low `bytes` of `value`, least significant byte first.
fn put(out: &mut Vec<u8>, value: u64, bytes: usize) {
    out.extend_from_slice(&value.to_le_bytes()[..bytes]);
}

fn put_wide(out: &mut Vec<u8>, value: &WideRegData, bytes: usize) {
    let (mut word, mut left) = (0, bytes);
    while left > 0 {
        let take = left.min(8);
        put(out, value.word(word), take);
        left -= take;
        word += 1;
    }
}

/// `(offset, size)` of a latched window as one integer.
fn latch_window(latch: (u32, u8)) -> u64 {
    u64::from(latch.0) | (u64::from(latch.1) << 32)
}

/// Validates the saved transactions of one register and builds its new list.
fn restore_transactions(
    node: &EntityState,
    saved: &[SnapshotTransactionState],
) -> Result<Vec<(u32, TransactionState)>, Error> {
    let (bits, limbs, policy) = (node.value_bits, node.limbs(), node.transaction_policy);
    let latching = matches!(policy.read, ReadMode::LatchHighOnLowRead | ReadMode::LatchLowOnHighRead);
    if saved.len() > node.element_count() as usize {
        return invalid("too many snapshot element states");
    }
    let mut out: Vec<(u32, TransactionState)> = Vec::with_capacity(saved.len());
    for record in saved {
        let element = u32::try_from(record.element).ok().filter(|&element| {
            element < node.element_count() && out.last().is_none_or(|(previous, _)| element > *previous)
        });
        let Some(element) = element else {
            return invalid("snapshot element states must be unique, ascending and in range");
        };
        let mut state = TransactionState::default();
        if (record.has_read_snapshot || !record.read_source_ok) && policy.read == ReadMode::Independent {
            return invalid("read snapshot conflicts with independent policy");
        }
        state.has_read_snapshot = record.has_read_snapshot;
        state.read_source_ok = record.read_source_ok;
        if record.latch.is_some() && (record.has_read_snapshot || !latching) {
            return invalid("latched payload conflicts with read policy");
        }
        if record.has_read_snapshot || record.latch.is_some() {
            state.snapshot = unpack(&record.read_snapshot, bits)?;
            state.latch = record.latch;
        } else if !record.read_snapshot.is_empty() {
            return invalid("read payload without an active snapshot");
        }
        if record.write_pending.len() != record.write_mask.len() {
            return invalid("incomplete pending write payload");
        }
        if !record.write_mask.is_empty() {
            if policy.write == WriteMode::Independent {
                return invalid("write payload conflicts with independent policy");
            }
            state.write_mask = unpack(&record.write_mask, bits)?;
            state.write_pending = unpack(&record.write_pending, bits)?;
            let mut stray = state.write_pending;
            stray.and_not(&state.write_mask, limbs);
            if state.write_mask.is_zero(limbs) || !stray.is_zero(limbs) {
                return invalid("invalid pending write mask/data");
            }
            let whole_bytes = state.write_mask.words()[..limbs]
                .iter()
                .all(|&word| word.to_le_bytes().iter().all(|&byte| byte == 0 || byte == 0xff));
            if !whole_bytes {
                return invalid("pending write mask must cover whole bytes");
            }
        }
        out.push((element, state));
    }
    Ok(out)
}

/// Appends every element of one register to a word image.
fn push_values(node: &EntityState, out: &mut Vec<RegData>) {
    let (mut value, limbs) = (WideRegData::ZERO, node.limbs());
    for index in 0..node.element_count() {
        if node.is_wide() {
            node.read_wide(index, &mut value);
            out.extend_from_slice(&value.words()[..limbs]);
        } else {
            out.push(node.read_scalar(index));
        }
    }
}

/// Appends every element of one register at its real byte width.
fn push_bytes(node: &EntityState, out: &mut Vec<u8>, value: &mut WideRegData) {
    for index in 0..node.element_count() {
        if node.is_wide() {
            node.read_wide(index, value);
            put_wide(out, value, node.value_bytes as usize);
        } else {
            put(out, node.read_scalar(index), node.value_bytes as usize);
        }
    }
}

/// Stores every element of one register from a validated word image.
fn commit_values(node: &EntityState, values: &[RegData]) {
    let mut value = WideRegData::ZERO;
    for (index, element) in values.chunks_exact(node.limbs()).enumerate() {
        if node.is_wide() {
            for (i, &word) in element.iter().enumerate() {
                value.set_word(i, word);
            }
            node.write_wide(index as u32, &value);
        } else {
            node.write_scalar(index as u32, element[0]);
        }
    }
}

/// Schema and digest of these registers.
fn schema(nodes: &[&EntityState]) -> SnapshotSchema {
    let (mut out, mut hash, mut start) = (SnapshotSchema::default(), LayoutHash::new(nodes.len()), 0);
    out.format_version = SNAPSHOT_FORMAT_VERSION;
    for node in nodes {
        hash.slot(node, start);
        out.slots.push(SnapshotLayoutDesc {
            stable_id: node.snapshot.stable_id.clone(),
            order: node.snapshot.order,
            start_word: start,
            len_words: node.snapshot_words(),
            wide_width_bits: if node.is_wide() { node.value_bits } else { 0 },
            value_width_bits: node.value_bits,
            dimensions: dimensions(node).to_vec(),
            strides: strides(node).to_vec(),
            transaction_read: read_code(node.transaction_policy.read),
            transaction_write: write_code(node.transaction_policy.write),
        });
        start += node.snapshot_words();
    }
    out.total_words = start;
    out.layout_hash = hash.0;
    out
}

impl EntityState {
    /// Installs the transaction list of a restored register. Nothing here
    /// runs on the MMIO path.
    fn set_transactions(&self, transactions: Vec<(u32, TransactionState)>) {
        // SAFETY: the list is only reached by this serialized call.
        unsafe { *self.transactions.get() = transactions }
    }
}

/// Little-endian cursor over the bytes below `limit`.
struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
    limit: usize,
}

impl<'a> Reader<'a> {
    fn get(&mut self, bytes: usize) -> Result<u64, Error> {
        if bytes > self.limit - self.position {
            return invalid("truncated compact snapshot");
        }
        let mut value = 0;
        for (i, &byte) in self.bytes[self.position..self.position + bytes].iter().enumerate() {
            value |= u64::from(byte) << (i * 8);
        }
        self.position += bytes;
        Ok(value)
    }

    /// Appends the next `bytes` of a value to `out` as words.
    fn read_wide(&mut self, out: &mut Vec<RegData>, bytes: usize) -> Result<(), Error> {
        let mut left = bytes;
        while left > 0 {
            let take = left.min(8);
            out.push(self.get(take)?);
            left -= take;
        }
        Ok(())
    }
}

impl MapCore {
    pub(crate) fn validate_snapshot_schema(&self) -> Result<(), Error> {
        let mut ids = HashSet::new();
        let mut orders = HashSet::new();
        for node in self.entities().filter(|node| node.snapshot.kind == SnapshotKind::Migratable) {
            if node.snapshot.stable_id.is_empty()
                || !ids.insert(node.snapshot.stable_id.as_str())
                || node.snapshot.order.is_some_and(|order| !orders.insert(order))
            {
                return invalid("duplicate/empty snapshot id or order");
            }
        }
        Ok(())
    }

    /// Snapshot registers in schema order.
    fn snapshot_nodes(&self) -> Result<Vec<&EntityState>, Error> {
        if !self.finalized {
            return Err(Error::configuration("snapshot of an unfinished register map"));
        }
        self.validate_snapshot_schema()?;
        let mut nodes: Vec<&EntityState> = self.entities()
            .filter(|node| node.snapshot.kind == SnapshotKind::Migratable)
            .collect();
        nodes.sort_by(|a, b| snapshot_order(a, b));
        Ok(nodes)
    }

    pub(crate) fn dump_versioned(&self) -> Result<VersionedSnapshot, Error> {
        let nodes = self.snapshot_nodes()?;
        let schema = schema(&nodes);
        let mut data = Vec::with_capacity(schema.total_words);
        let mut runtime = Vec::with_capacity(nodes.len());
        for node in &nodes {
            push_values(node, &mut data);
            runtime.push(SnapshotEntityRuntime {
                transactions: node
                    .transactions()
                    .filter(|(_, state)| transaction_flags(state, node.limbs()) != 0)
                    .map(|(element, state)| transaction_record(node, element, state))
                    .collect(),
            });
        }
        Ok(VersionedSnapshot { schema, data, runtime })
    }

    pub(crate) fn restore_versioned(&self, snapshot: &VersionedSnapshot) -> Result<(), Error> {
        let nodes = self.snapshot_nodes()?;
        if snapshot.schema != schema(&nodes) {
            return invalid("snapshot version/hash/layout mismatch");
        }
        if snapshot.data.len() != snapshot.schema.total_words || snapshot.runtime.len() != nodes.len() {
            return invalid("snapshot data/runtime length mismatch");
        }
        self.restore_payload(&nodes, &snapshot.data, &snapshot.runtime)
    }

    /// Validates a whole image first, then commits values and transactions.
    fn restore_payload(
        &self,
        nodes: &[&EntityState],
        data: &[RegData],
        runtime: &[SnapshotEntityRuntime],
    ) -> Result<(), Error> {
        if runtime.len() != nodes.len() {
            return invalid("snapshot runtime length mismatch");
        }
        let mut staged = Vec::with_capacity(nodes.len());
        let mut at = 0;
        for (node, saved) in nodes.iter().zip(runtime) {
            let words = node.snapshot_words();
            let Some(values) = data.get(at..at + words) else {
                return invalid("snapshot data length mismatch");
            };
            at += words;
            for element in values.chunks_exact(node.limbs()) {
                check_words(element, node.value_bits)?;
            }
            staged.push(restore_transactions(node, &saved.transactions)?);
        }
        if at != data.len() {
            return invalid("snapshot data length mismatch");
        }
        // Nothing below can fail.
        let mut at = 0;
        for (node, transactions) in nodes.iter().zip(staged) {
            let end = at + node.snapshot_words();
            commit_values(node, &data[at..end]);
            at = end;
            node.set_transactions(transactions);
        }
        Ok(())
    }

    /// Values only; a restore drops the in-flight transactions.
    pub(crate) fn dump_raw(&self) -> Result<Vec<RegData>, Error> {
        let nodes = self.snapshot_nodes()?;
        let mut data = Vec::new();
        for node in &nodes {
            push_values(node, &mut data);
        }
        Ok(data)
    }

    pub(crate) fn restore_raw(&self, data: &[RegData]) -> Result<(), Error> {
        let nodes = self.snapshot_nodes()?;
        let words: usize = nodes.iter().map(|node| node.snapshot_words()).sum();
        if data.len() != words {
            return invalid("snapshot size mismatch");
        }
        let mut at = 0;
        for node in &nodes {
            let end = at + node.snapshot_words();
            commit_values(node, &data[at..end]);
            at = end;
            node.set_transactions(Vec::new());
        }
        Ok(())
    }

    /// Padded length of the largest compact stream this layout can produce.
    pub(crate) fn max_compact_bytes(&self) -> Result<usize, Error> {
        let mut bytes = COMPACT_HEADER_BYTES;
        for node in self.entities() {
            if node.snapshot.kind == SnapshotKind::Migratable {
                let elements = node.element_count() as usize;
                bytes = add_bytes(bytes, elements, node.value_bytes as usize)?;
                bytes = add_bytes(
                    bytes,
                    elements,
                    RECORD_HEADER_BYTES + LATCH_BYTES + 3 * node.value_bytes as usize,
                )?;
            }
        }
        Ok(word_count(bytes) * 8)
    }

    /// One pass over the registers writes every value and every active
    /// transaction record of the compact stream.
    pub(crate) fn dump_compact(&self) -> Result<Vec<u8>, Error> {
        let nodes = self.snapshot_nodes()?;
        let (mut hash, mut start) = (LayoutHash::new(nodes.len()), 0);
        let (mut value_bytes, mut bytes, mut records) = (0, COMPACT_HEADER_BYTES, 0u64);
        // Values follow the header; records go behind every value.
        let mut out = vec![0u8; COMPACT_HEADER_BYTES];
        out.reserve(self.max_compact_bytes()? - COMPACT_HEADER_BYTES);
        let mut tail = Vec::new();
        let mut value = WideRegData::ZERO;
        for (slot, node) in nodes.iter().enumerate() {
            hash.slot(node, start);
            start += node.snapshot_words();
            push_bytes(node, &mut out, &mut value);
            let width = node.value_bytes as usize;
            value_bytes = add_bytes(value_bytes, node.element_count() as usize, width)?;
            for (element, state) in node.transactions() {
                let flags = transaction_flags(state, node.limbs());
                if flags == 0 {
                    continue;
                }
                records += 1;
                let (read, write, latch) = (
                    flags & (FLAG_READ_SNAPSHOT | FLAG_LATCH) != 0,
                    flags & FLAG_WRITE != 0,
                    flags & FLAG_LATCH != 0,
                );
                put(&mut tail, slot as u64, 8);
                put(&mut tail, u64::from(element), 8);
                put(&mut tail, flags, 8);
                if read {
                    put_wide(&mut tail, &state.snapshot, width);
                }
                if write {
                    put_wide(&mut tail, &state.write_pending, width);
                    put_wide(&mut tail, &state.write_mask, width);
                }
                if latch {
                    put(&mut tail, latch_window(state.latch.unwrap_or_default()), 8);
                }
                bytes = add_bytes(
                    bytes,
                    1,
                    RECORD_HEADER_BYTES
                        + width * (usize::from(read) + 2 * usize::from(write))
                        + LATCH_BYTES * usize::from(latch),
                )?;
            }
        }
        out.extend_from_slice(&tail);
        bytes = add_bytes(bytes, value_bytes, 1)?;
        out.resize(word_count(bytes) * 8, 0);
        let header = [
            COMPACT_MAGIC,
            COMPACT_VERSION,
            hash.0,
            bytes as u64,
            value_bytes as u64,
            records,
        ];
        for (i, field) in header.into_iter().enumerate() {
            out[i * 8..i * 8 + 8].copy_from_slice(&field.to_le_bytes());
        }
        Ok(out)
    }

    pub(crate) fn restore_compact(&self, payload: &[u8]) -> Result<(), Error> {
        if payload.len() < COMPACT_HEADER_BYTES || payload.len() > self.max_compact_bytes()? {
            return invalid("invalid compact register snapshot length");
        }
        let nodes = self.snapshot_nodes()?;
        let mut input = Reader {
            bytes: payload,
            position: 0,
            limit: payload.len(),
        };
        if input.get(8)? != COMPACT_MAGIC || input.get(8)? != COMPACT_VERSION {
            return invalid("invalid compact register snapshot header/version");
        }
        let (mut hash, mut start, mut expected_bytes) = (LayoutHash::new(nodes.len()), 0, 0);
        for node in &nodes {
            hash.slot(node, start);
            start += node.snapshot_words();
            expected_bytes = add_bytes(expected_bytes, node.element_count() as usize, node.value_bytes as usize)?;
        }
        if input.get(8)? != hash.0 {
            return invalid("compact snapshot layout hash mismatch");
        }
        let bytes = input.get(8)? as usize;
        let value_bytes = input.get(8)? as usize;
        let records = input.get(8)?;
        if bytes < COMPACT_HEADER_BYTES || bytes > payload.len() || word_count(bytes) * 8 != payload.len() {
            return invalid("invalid compact snapshot byte length");
        }
        if payload[bytes..].iter().any(|&padding| padding != 0) {
            return invalid("nonzero compact snapshot padding");
        }
        input.limit = bytes;
        if value_bytes != expected_bytes || value_bytes > bytes - input.position {
            return invalid("compact snapshot value length mismatch");
        }
        let mut values = Vec::with_capacity(start);
        for node in &nodes {
            for _ in 0..node.element_count() {
                input.read_wide(&mut values, node.value_bytes as usize)?;
            }
        }
        if records > ((input.limit - input.position) / RECORD_HEADER_BYTES) as u64 {
            return invalid("invalid compact register snapshot transaction count");
        }
        let mut runtime = vec![SnapshotEntityRuntime::default(); nodes.len()];
        let mut previous: Option<(usize, u64)> = None;
        for _ in 0..records {
            let slot = input.get(8)? as usize;
            let element = input.get(8)?;
            let flags = input.get(8)?;
            let bad_record = || invalid::<()>("invalid compact snapshot transaction record");
            if slot >= nodes.len()
                || element >= u64::from(nodes[slot].element_count())
                || previous.is_some_and(|previous| (slot, element) <= previous)
                || flags == 0
                || flags & !FLAG_KNOWN != 0
                || flags & FLAG_LATCH != 0 && flags & FLAG_READ_SNAPSHOT != 0
            {
                return bad_record();
            }
            previous = Some((slot, element));
            let width = nodes[slot].value_bytes as usize;
            let mut state = SnapshotTransactionState {
                element,
                has_read_snapshot: flags & FLAG_READ_SNAPSHOT != 0,
                read_source_ok: flags & FLAG_READ_FAILED == 0,
                ..SnapshotTransactionState::default()
            };
            if flags & (FLAG_READ_SNAPSHOT | FLAG_LATCH) != 0 {
                input.read_wide(&mut state.read_snapshot, width)?;
            }
            if flags & FLAG_WRITE != 0 {
                input.read_wide(&mut state.write_pending, width)?;
                input.read_wide(&mut state.write_mask, width)?;
            }
            if flags & FLAG_LATCH != 0 {
                let window = input.get(8)?;
                if window >> 40 != 0 {
                    return bad_record();
                }
                state.latch = Some((window as u32, (window >> 32) as u8));
            }
            runtime[slot].transactions.push(state);
        }
        if input.position != input.limit {
            return invalid("extra bytes in compact snapshot");
        }
        self.restore_payload(&nodes, &values, &runtime)
    }
}

impl<Ctx: 'static> RegisterMap<Ctx> {
    /// Layout of the snapshot of this map. Two maps restore each other's
    /// snapshots when their schemas are equal.
    pub fn snapshot_schema(&self) -> Result<SnapshotSchema, Error> {
        Ok(schema(&self.core.snapshot_nodes()?))
    }

    /// Complete checkpoint: the value of every `Migratable` register and the
    /// multi-beat transactions in flight.
    ///
    /// ```
    /// use register_framework::{Error, RegDesc, RegisterMap};
    ///
    /// # fn main() -> Result<(), Error> {
    /// let mut map = RegisterMap::<()>::new(0x100, "SNAP")?;
    /// let status = map.create_reg::<u32, 0>(RegDesc::new("STATUS", 0, 32), None)?;
    /// map.finish()?;
    /// status.write(0x1234);
    /// let snapshot = map.dump_state_versioned()?;
    /// status.write(0);
    /// map.restore_state_versioned(&snapshot)?;
    /// assert_eq!(status.read(), 0x1234);
    /// # Ok(())
    /// # }
    /// ```
    pub fn dump_state_versioned(&self) -> Result<VersionedSnapshot, Error> {
        self.core.dump_versioned()
    }

    /// Restores a checkpoint of [`Self::dump_state_versioned`]. Nothing is
    /// written unless the whole snapshot validates, and no callback runs.
    pub fn restore_state_versioned(&mut self, snapshot: &VersionedSnapshot) -> Result<(), Error> {
        self.core.restore_versioned(snapshot)
    }

    /// Values of the `Migratable` registers only.
    pub fn dump_state(&self) -> Result<Vec<RegData>, Error> {
        self.core.dump_raw()
    }

    /// Restores values and drops every in-flight transaction of the restored
    /// registers.
    pub fn restore_state(&mut self, data: &[RegData]) -> Result<(), Error> {
        self.core.restore_raw(data)
    }

    /// Padded length of the largest stream [`Self::dump_state_compact`] can
    /// return for this layout.
    pub fn max_compact_snapshot_bytes(&self) -> Result<usize, Error> {
        self.core.max_compact_bytes()
    }

    /// Complete checkpoint as a compact byte stream: a 48-byte header, every
    /// value at its real width, then one record per active transaction. The
    /// wire format is the C++ compact v1 bank payload.
    pub fn dump_state_compact(&self) -> Result<Vec<u8>, Error> {
        self.core.dump_compact()
    }

    /// Restores a stream of [`Self::dump_state_compact`] with the checks of
    /// [`Self::restore_state_versioned`].
    pub fn restore_state_compact(&mut self, payload: &[u8]) -> Result<(), Error> {
        self.core.restore_compact(payload)
    }
}

impl<B, Ctx: 'static> RegisterBank<B, Ctx> {
    /// Complete checkpoint of the bank: values plus in-flight transactions.
    pub fn save(&self) -> Result<VersionedSnapshot, Error> {
        self.map().dump_state_versioned()
    }

    /// Restores a checkpoint of [`Self::save`]. Register views stay valid and
    /// no callback is replayed.
    pub fn load(&mut self, snapshot: &VersionedSnapshot) -> Result<(), Error> {
        self.map_mut().restore_state_versioned(snapshot)
    }

    /// Complete checkpoint as a module stream: the 64-bit word count of the
    /// compact payload, then the payload.
    pub fn save_compact(&self) -> Result<Vec<u8>, Error> {
        let payload = self.map().dump_state_compact()?;
        let mut stream = Vec::with_capacity(8 + payload.len());
        put(&mut stream, (payload.len() / 8) as u64, 8);
        stream.extend_from_slice(&payload);
        Ok(stream)
    }

    /// Restores a stream of [`Self::save_compact`].
    pub fn load_compact(&mut self, stream: &[u8]) -> Result<(), Error> {
        let too_long = || invalid::<()>("invalid compact register snapshot length");
        let Some((count, payload)) = stream.split_at_checked(8) else {
            return too_long();
        };
        let (words, max) = (
            usize::try_from(u64::from_le_bytes(count.try_into().expect("eight bytes"))).ok(),
            self.map().max_compact_snapshot_bytes()?,
        );
        if !words
            .and_then(|words| words.checked_mul(8))
            .is_some_and(|length| length >= 48 && length == payload.len() && length <= max)
        {
            return too_long();
        }
        self.map_mut().restore_state_compact(payload)
    }
}
