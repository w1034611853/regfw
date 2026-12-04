use super::*;

const MAGIC: &[u8; 8] = b"RFCS0001";
const WIDE_MAGIC: &[u8; 8] = b"RFCS0002";

#[derive(Debug)]
pub enum CompactSnapshotError {
    Complete(CompleteSnapshotError),
    Format,
    Layout,
    RegisterValueOutsideWidth { stable_id: String, value: RegData, width: u8 },
}

impl fmt::Display for CompactSnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Complete(error) => fmt::Display::fmt(error, f),
            Self::Format => write!(f, "Invalid compact register snapshot payload"),
            Self::Layout => write!(f, "Compact snapshot layout does not match this map"),
            Self::RegisterValueOutsideWidth { stable_id, value, width } => {
                write!(f, "Register {stable_id} value {value:#x} does not fit in {width} bytes")
            }
        }
    }
}

impl std::error::Error for CompactSnapshotError {}

impl From<CompleteSnapshotError> for CompactSnapshotError {
    fn from(error: CompleteSnapshotError) -> Self {
        Self::Complete(error)
    }
}

impl From<SnapshotError> for CompactSnapshotError {
    fn from(error: SnapshotError) -> Self {
        CompleteSnapshotError::from(error).into()
    }
}

struct SnapshotReader<'a> {
    remaining: &'a [u8],
}

impl SnapshotReader<'_> {
    fn take(&mut self, count: usize) -> Result<&[u8], CompactSnapshotError> {
        if self.remaining.len() < count {
            return Err(CompactSnapshotError::Format);
        }
        let (head, tail) = self.remaining.split_at(count);
        self.remaining = tail;
        Ok(head)
    }

    fn word(&mut self, width: usize) -> Result<u64, CompactSnapshotError> {
        let mut word = [0; 8];
        word[..width].copy_from_slice(self.take(width)?);
        Ok(u64::from_le_bytes(word))
    }
}

fn compact_hash<Ctx>(schema: &SnapshotSchema, layout: &[SnapshotSlot<Ctx>]) -> Result<u64, CompactSnapshotError> {
    let mut hash = schema.layout_hash;
    for slot in layout {
        let node = borrow_node(&slot.node);
        if node.wide.is_none() && !(1..=8).contains(&node.value_size) {
            return Err(CompactSnapshotError::Layout);
        }
        hash = fnv1a_update(hash, &[
            node.value_size,
            u8::from(node.is_64bit),
            node.split64_policy.read as u8,
            node.split64_policy.write as u8,
            node.dims.len() as u8,
        ]);
        if let Some(wide) = &node.wide {
            hash = fnv1a_update(hash, &(wide.bytes as u16).to_le_bytes());
            hash = fnv1a_update(hash, &[wide.transaction.read as u8, wide.transaction.write as u8]);
        }
        for &dimension in &node.dims {
            hash = fnv1a_update(hash, &(dimension as u64).to_le_bytes());
        }
    }
    Ok(hash)
}

fn put_active(dst: &mut Vec<u8>, entry: &ActiveSplit64) -> Result<(), CompactSnapshotError> {
    let index = u32::try_from(entry.linear_index).map_err(|_| CompactSnapshotError::Format)?;
    dst.extend(index.to_le_bytes());
    let flags = u8::from(entry.read_latch.is_some())
        | (u8::from(entry.read_snapshot.is_some()) << 1)
        | (u8::from(entry.write_latch.is_some()) << 2)
        | (u8::from(entry.read_snapshot.is_some_and(|stage| stage.source_ok)) << 3);
    dst.push(flags);
    if let Some(value) = entry.read_latch { dst.extend(value.to_le_bytes()); }
    if let Some(stage) = entry.read_snapshot { dst.extend(stage.value.to_le_bytes()); }
    if let Some(value) = entry.write_latch { dst.extend(value.to_le_bytes()); }
    Ok(())
}

fn read_active(reader: &mut SnapshotReader<'_>) -> Result<ActiveSplit64, CompactSnapshotError> {
    let linear_index = reader.word(4)? as usize;
    let flags = reader.take(1)?[0];
    if flags & !0xf != 0 || (flags & 8 != 0 && flags & 2 == 0) {
        return Err(CompactSnapshotError::Format);
    }
    let read_latch = (flags & 1 != 0).then(|| reader.word(4).map(|word| word as u32)).transpose()?;
    let read_snapshot = (flags & 2 != 0).then(|| reader.word(8).map(|value| StagedReadSnapshot {
        value, source_ok: flags & 8 != 0,
    })).transpose()?;
    let write_latch = (flags & 4 != 0).then(|| reader.word(4).map(|word| word as u32)).transpose()?;
    Ok(ActiveSplit64 { linear_index, read_latch, read_snapshot, write_latch })
}

fn wide_word_widths(bytes: usize) -> impl Iterator<Item = usize> {
    (0..bytes).step_by(8).map(move |start| (bytes - start).min(8))
}

fn put_wide_value(dst: &mut Vec<u8>, value: &[u64], bytes: usize) {
    for (&word, width) in value.iter().zip(wide_word_widths(bytes)) {
        dst.extend_from_slice(&word.to_le_bytes()[..width]);
    }
}

fn read_wide_value(reader: &mut SnapshotReader<'_>, bytes: usize) -> Result<Vec<u64>, CompactSnapshotError> {
    wide_word_widths(bytes).map(|width| reader.word(width)).collect()
}

fn put_active_wide(dst: &mut Vec<u8>, entry: &ActiveWideTransaction, bytes: usize) -> Result<(), CompactSnapshotError> {
    let index = u32::try_from(entry.linear_index).map_err(|_| CompactSnapshotError::Format)?;
    dst.extend(index.to_le_bytes());
    let flags = u8::from(entry.read.is_some())
        | (u8::from(entry.write.is_some()) << 1)
        | (u8::from(entry.read.as_ref().is_some_and(|read| read.source_ok)) << 2);
    dst.push(flags);
    if let Some(read) = &entry.read {
        put_wide_value(dst, &read.value, bytes);
    }
    if let Some(write) = &entry.write {
        put_wide_value(dst, &write.value, bytes);
        put_wide_value(dst, &write.mask, bytes);
    }
    Ok(())
}

fn read_active_wide(reader: &mut SnapshotReader<'_>, bytes: usize) -> Result<ActiveWideTransaction, CompactSnapshotError> {
    let linear_index = reader.word(4)? as usize;
    let flags = reader.take(1)?[0];
    if flags & !7 != 0 || (flags & 4 != 0 && flags & 1 == 0) {
        return Err(CompactSnapshotError::Format);
    }
    let read = if flags & 1 != 0 {
        Some(WideReadSnapshot { value: read_wide_value(reader, bytes)?, source_ok: flags & 4 != 0 })
    } else {
        None
    };
    let write = if flags & 2 != 0 {
        Some(WideWriteSnapshot { value: read_wide_value(reader, bytes)?, mask: read_wide_value(reader, bytes)? })
    } else {
        None
    };
    Ok(ActiveWideTransaction { linear_index, read, write })
}

impl<Ctx> RegisterMap<Ctx> {
    /// Rust 紧凑二进制快照。数值按寄存器字节宽度写入，分拍只写活跃元素。
    pub fn dump_state_compact(&self) -> Result<Vec<u8>, CompactSnapshotError> {
        let snapshot = self.dump_state_complete_wide()?;
        let layout = self.build_snapshot_layout()?;
        let hash = compact_hash(&snapshot.base.values.schema, &layout)?;
        let mut bytes = if snapshot.wide.is_empty() { MAGIC } else { WIDE_MAGIC }.to_vec();
        bytes.extend(hash.to_le_bytes());
        let mut transactions = snapshot.base.transactions.iter();
        let mut wide_transactions = snapshot.wide.iter();
        for slot in &layout {
            let node = borrow_node(&slot.node);
            let range = slot.start_word..slot.start_word + slot.len_words;
            let values = &snapshot.base.values.data[range];
            if let Some(wide) = &node.wide {
                for value in values.chunks_exact(wide.word_count()) {
                    put_wide_value(&mut bytes, value, wide.bytes);
                }
                let transaction = wide_transactions.next().ok_or(CompactSnapshotError::Layout)?;
                let count = u32::try_from(transaction.active.len()).map_err(|_| CompactSnapshotError::Format)?;
                bytes.extend(count.to_le_bytes());
                for entry in &transaction.active {
                    put_active_wide(&mut bytes, entry, wide.bytes)?;
                }
                continue;
            }
            let width = usize::from(node.value_size);
            for &value in values {
                if value & !mask_for_bytes(width) != 0 {
                    return Err(CompactSnapshotError::RegisterValueOutsideWidth {
                        stable_id: slot.stable_id.clone(),
                        value,
                        width: node.value_size,
                    });
                }
                bytes.extend_from_slice(&value.to_le_bytes()[..width]);
            }
            if node.is_64bit {
                let transaction = transactions.next().ok_or(CompactSnapshotError::Layout)?;
                let count = u32::try_from(transaction.active.len()).map_err(|_| CompactSnapshotError::Format)?;
                bytes.extend(count.to_le_bytes());
                for entry in &transaction.active {
                    put_active(&mut bytes, entry)?;
                }
            }
        }
        Ok(bytes)
    }

    /// 验证二进制格式、布局以及分拍状态后一次提交。支持切片、文件或设备层传输。
    pub fn restore_state_compact(&mut self, bytes: &[u8]) -> Result<(), CompactSnapshotError> {
        let mut reader = SnapshotReader { remaining: bytes };
        let magic = reader.take(MAGIC.len())?;
        if magic != MAGIC && magic != WIDE_MAGIC {
            return Err(CompactSnapshotError::Format);
        }
        let wide_encoding = magic == WIDE_MAGIC;
        let hash = reader.word(8)?;
        let schema = self.snapshot_schema()?;
        let layout = self.build_snapshot_layout()?;
        let wide_layout = layout.iter().any(|slot| borrow_node(&slot.node).wide.is_some());
        if wide_layout != wide_encoding || hash != compact_hash(&schema, &layout)? {
            return Err(CompactSnapshotError::Layout);
        }
        let mut data = Vec::with_capacity(schema.total_words);
        let mut transactions = Vec::new();
        let mut wide_transactions = Vec::new();
        for slot in &layout {
            let node = borrow_node(&slot.node);
            if let Some(wide) = &node.wide {
                for _ in 0..node.data.len() {
                    for width in wide_word_widths(wide.bytes) {
                        data.push(reader.word(width)?);
                    }
                }
                let count = reader.word(4)? as usize;
                if count > node.data.len() {
                    return Err(CompactSnapshotError::Format);
                }
                let active = (0..count).map(|_| read_active_wide(&mut reader, wide.bytes)).collect::<Result<_, _>>()?;
                wide_transactions.push(WideTransactionSnapshot {
                    stable_id: slot.stable_id.clone(),
                    dimensions: node.dims.clone(),
                    bytes: wide.bytes,
                    policy: wide.transaction,
                    active,
                });
                continue;
            }
            for _ in 0..slot.len_words {
                data.push(reader.word(usize::from(node.value_size))?);
            }
            if node.is_64bit {
                let count = reader.word(4)? as usize;
                if count > slot.len_words {
                    return Err(CompactSnapshotError::Format);
                }
                let active = (0..count).map(|_| read_active(&mut reader)).collect::<Result<_, _>>()?;
                transactions.push(RegisterTransactionSnapshot {
                    stable_id: slot.stable_id.clone(),
                    dimensions: node.dims.clone(),
                    policy: node.split64_policy,
                    active,
                });
            }
        }
        if !reader.remaining.is_empty() {
            return Err(CompactSnapshotError::Format);
        }
        self.restore_state_complete_wide(&CompleteWideSnapshot {
            base: CompleteRegisterSnapshot {
                format_version: COMPLETE_SNAPSHOT_FORMAT_VERSION,
                values: VersionedSnapshot { schema, data },
                transactions,
            },
            wide: wide_transactions,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_narrow_values_and_pending_writes_and_rejects_truncation() {
        let mut map = RegisterMap::new(16, "compact", None);
        let byte = map.create_reg::<u8>(0, "byte").no_log();
        let wide = map.create_reg::<u64>(8, "wide")
            .with_split64_policy(Split64Policy::COMMIT_ON_HIGH_WRITE).no_log();
        map.finalize().unwrap();
        byte.write(0xab);
        map.try_mmio_write_sized(&mut (), 8, 0x1122_3344, 4);
        let bytes = map.dump_state_compact().unwrap();
        assert_eq!(bytes.len(), 16 + 1 + 8 + 4 + 4 + 1 + 4);
        byte.write(0xcc);
        assert!(map.restore_state_compact(&bytes[..bytes.len() - 1]).is_err());
        assert_eq!(byte.read(), 0xcc);
        map.restore_state_compact(&bytes).unwrap();
        assert_eq!(byte.read(), 0xab);
        map.try_mmio_write_sized(&mut (), 12, 0x5566_7788, 4);
        assert_eq!(wide.read(), 0x5566_7788_1122_3344);
    }
}
