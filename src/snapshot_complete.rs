use super::*;

pub const COMPLETE_SNAPSHOT_FORMAT_VERSION: u32 = 1;

/// 值快照和可迁移寄存器中尚未完成的 split64 状态。
#[derive(Clone, Debug)]
pub struct CompleteRegisterSnapshot {
    pub format_version: u32,
    pub values: VersionedSnapshot,
    pub transactions: Vec<RegisterTransactionSnapshot>,
}

#[derive(Clone, Debug)]
pub struct CompleteWideSnapshot {
    pub base: CompleteRegisterSnapshot,
    pub wide: Vec<WideTransactionSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WideTransactionSnapshot {
    pub stable_id: String,
    pub dimensions: Vec<usize>,
    pub bytes: usize,
    pub policy: WideTransactionPolicy,
    pub active: Vec<ActiveWideTransaction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveWideTransaction {
    pub linear_index: usize,
    pub read: Option<WideReadSnapshot>,
    pub write: Option<WideWriteSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WideReadSnapshot {
    pub value: Vec<u64>,
    pub source_ok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WideWriteSnapshot {
    pub value: Vec<u64>,
    pub mask: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisterTransactionSnapshot {
    pub stable_id: String,
    pub dimensions: Vec<usize>,
    pub policy: Split64Policy,
    /// 活跃元素按线性下标升序排列。
    pub active: Vec<ActiveSplit64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveSplit64 {
    pub linear_index: usize,
    pub read_latch: Option<u32>,
    pub read_snapshot: Option<StagedReadSnapshot>,
    pub write_latch: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StagedReadSnapshot {
    pub value: RegData,
    pub source_ok: bool,
}

impl ActiveSplit64 {
    fn capture(linear_index: usize, state: &Split64State) -> Option<Self> {
        let active = Self {
            linear_index,
            read_latch: state.read_latch,
            read_snapshot: state.read_stage.map(|stage| StagedReadSnapshot {
                value: stage.returned_value,
                source_ok: stage.source_ok,
            }),
            write_latch: state.write_latch,
        };
        active.has_pending().then_some(active)
    }

    fn has_pending(self) -> bool {
        self.read_latch.is_some() || self.read_snapshot.is_some() || self.write_latch.is_some()
    }

    fn validate(self, policy: Split64Policy) -> bool {
        let valid_read = match policy.read {
            Split64ReadPolicy::Independent | Split64ReadPolicy::Native64Only => {
                self.read_latch.is_none() && self.read_snapshot.is_none()
            }
            Split64ReadPolicy::LatchHighOnLowRead | Split64ReadPolicy::LatchLowOnHighRead => {
                self.read_snapshot.is_none()
            }
            Split64ReadPolicy::CompleteOnHighRead | Split64ReadPolicy::CompleteOnLowRead => {
                self.read_latch.is_none()
            }
        };
        let valid_write = self.write_latch.is_none()
            || matches!(policy.write, Split64WritePolicy::CommitOnHighWrite | Split64WritePolicy::CommitOnLowWrite);
        self.has_pending() && valid_read && valid_write
    }

    fn state(self) -> Split64State {
        Split64State {
            read_latch: self.read_latch,
            read_stage: self.read_snapshot.map(|stage| Split64ReadStage {
                returned_value: stage.value,
                source_ok: stage.source_ok,
            }),
            write_latch: self.write_latch,
        }
    }
}

#[derive(Debug)]
pub enum CompleteSnapshotError {
    Values(SnapshotError),
    UnsupportedVersion(u32),
    TransactionLayout,
    WideTransactionsPresent,
    InvalidTransaction { stable_id: String, linear_index: usize },
    BorrowedRegister(String),
}

impl From<SnapshotError> for CompleteSnapshotError {
    fn from(error: SnapshotError) -> Self {
        Self::Values(error)
    }
}

impl fmt::Display for CompleteSnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Values(error) => fmt::Display::fmt(error, f),
            Self::UnsupportedVersion(version) => write!(f, "Unsupported complete snapshot version {version}"),
            Self::TransactionLayout => write!(f, "Split64 snapshot layout does not match this map"),
            Self::WideTransactionsPresent => write!(f, "Use dump_state_complete_wide to preserve active wide transactions"),
            Self::InvalidTransaction { stable_id, linear_index } => {
                write!(f, "Invalid split64 transaction for {stable_id}[{linear_index}]")
            }
            Self::BorrowedRegister(stable_id) => write!(f, "Snapshot register {stable_id} is borrowed"),
        }
    }
}

impl std::error::Error for CompleteSnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Values(error) => Some(error),
            _ => None,
        }
    }
}

impl<Ctx> RegisterMap<Ctx> {
    /// 保存当前值与尚未完成的拆分读写。旧的值快照入口仍可用于只迁移数值的设备。
    pub fn dump_state_complete(&self) -> Result<CompleteRegisterSnapshot, CompleteSnapshotError> {
        self.capture_complete_snapshot(false)
    }

    fn capture_complete_snapshot(
        &self, allow_wide: bool,
    ) -> Result<CompleteRegisterSnapshot, CompleteSnapshotError> {
        let layout = self.build_snapshot_layout()?;
        if !allow_wide && layout.iter().any(|slot| {
            borrow_node(&slot.node).wide.as_ref().is_some_and(|wide| {
                !wide.pending_reads.is_empty() || !wide.pending_writes.is_empty()
            })
        }) {
            return Err(CompleteSnapshotError::WideTransactionsPresent);
        }
        let transactions = layout.iter()
            .filter_map(|slot| {
                let node = borrow_node(&slot.node);
                node.is_64bit.then(|| RegisterTransactionSnapshot {
                    stable_id: slot.stable_id.clone(),
                    dimensions: node.dims.clone(),
                    policy: node.split64_policy,
                    active: node.split64_state.iter().enumerate()
                        .filter_map(|(index, state)| ActiveSplit64::capture(index, state))
                        .collect(),
                })
            })
            .collect();
        Ok(CompleteRegisterSnapshot {
            format_version: COMPLETE_SNAPSHOT_FORMAT_VERSION,
            values: self.dump_state_versioned()?,
            transactions,
        })
    }

    /// 先完整验证快照，再恢复数据和分拍状态。恢复过程不重放寄存器回调。
    pub fn restore_state_complete(
        &mut self,
        snapshot: &CompleteRegisterSnapshot,
    ) -> Result<(), CompleteSnapshotError> {
        if snapshot.format_version != COMPLETE_SNAPSHOT_FORMAT_VERSION {
            return Err(CompleteSnapshotError::UnsupportedVersion(snapshot.format_version));
        }
        self.validate_value_snapshot(&snapshot.values)?;
        let layout = self.build_snapshot_layout()?;
        let mut nodes: Vec<_> = layout
            .iter()
            .map(|slot| {
                slot.node.inner.try_borrow_mut()
                    .map_err(|_| CompleteSnapshotError::BorrowedRegister(slot.stable_id.clone()))
            })
            .collect::<Result<_, _>>()?;

        let mut transactions = snapshot.transactions.iter();
        let mut validated = Vec::with_capacity(nodes.len());
        for (slot, node) in layout.iter().zip(&nodes) {
            if !node.is_64bit {
                validated.push(&[][..]);
                continue;
            }
            let transaction = transactions.next().ok_or(CompleteSnapshotError::TransactionLayout)?;
            if transaction.stable_id != slot.stable_id
                || transaction.dimensions != node.dims
                || transaction.policy != node.split64_policy
                || node.split64_state.len() != slot.len_words
            {
                return Err(CompleteSnapshotError::TransactionLayout);
            }
            let mut prev = None;
            for active in &transaction.active {
                if active.linear_index >= slot.len_words
                    || prev.is_some_and(|index| index >= active.linear_index)
                    || !active.validate(node.split64_policy)
                {
                    return Err(CompleteSnapshotError::InvalidTransaction {
                        stable_id: slot.stable_id.clone(),
                        linear_index: active.linear_index,
                    });
                }
                prev = Some(active.linear_index);
            }
            validated.push(transaction.active.as_slice());
        }
        if transactions.next().is_some() {
            return Err(CompleteSnapshotError::TransactionLayout);
        }

        for ((slot, node), entries) in layout.iter().zip(&mut nodes).zip(validated) {
            let range = slot.start_word..slot.start_word + slot.len_words;
            node.restore_snapshot_values(&snapshot.values.data[range]);
            for entry in entries {
                node.split64_state[entry.linear_index] = entry.state();
            }
        }
        Ok(())
    }

    /// 保存值及所有寄存器的活动分拍状态，包括 64 位以上的寄存器。
    pub fn dump_state_complete_wide(&self) -> Result<CompleteWideSnapshot, CompleteSnapshotError> {
        let base = self.capture_complete_snapshot(true)?;
        let wide = self.build_snapshot_layout()?.iter().filter_map(|slot| {
            let node = borrow_node(&slot.node);
            let wide = node.wide.as_ref()?;
            let words = wide.word_count();
            let indices: std::collections::BTreeSet<_> =
                wide.pending_reads.keys().chain(wide.pending_writes.keys()).copied().collect();
            let active = indices.into_iter().map(|index| ActiveWideTransaction {
                linear_index: index,
                read: wide.pending_reads.get(&index).map(|read| WideReadSnapshot {
                    value: read.value[..words].to_vec(),
                    source_ok: read.ok,
                }),
                write: wide.pending_writes.get(&index).map(|write| WideWriteSnapshot {
                    value: write.value[..words].to_vec(),
                    mask: write.mask[..words].to_vec(),
                }),
            }).collect();
            Some(WideTransactionSnapshot {
                stable_id: slot.stable_id.clone(),
                dimensions: node.dims.clone(),
                bytes: wide.bytes,
                policy: wide.transaction,
                active,
            })
        }).collect();
        Ok(CompleteWideSnapshot { base, wide })
    }

    pub fn restore_state_complete_wide(
        &mut self, snapshot: &CompleteWideSnapshot,
    ) -> Result<(), CompleteSnapshotError> {
        self.validate_value_snapshot(&snapshot.base.values)?;
        let layout = self.build_snapshot_layout()?;
        let mut transactions = snapshot.wide.iter();
        let mut validated = Vec::new();
        for slot in &layout {
            let node = borrow_node(&slot.node);
            let Some(wide) = &node.wide else { continue };
            let expected = transactions.next().ok_or(CompleteSnapshotError::TransactionLayout)?;
            if expected.stable_id != slot.stable_id
                || expected.dimensions != node.dims
                || expected.bytes != wide.bytes
                || expected.policy != wide.transaction
            {
                return Err(CompleteSnapshotError::TransactionLayout);
            }
            let words = wide.word_count();
            let mask = mask_for_bytes((wide.bytes - 1) % 8 + 1);
            let valid_value = |value: &[u64]| value.len() == words && value[words - 1] & !mask == 0;
            let mut previous = None;
            for entry in &expected.active {
                let index = entry.linear_index;
                let read_valid = entry.read.as_ref().map_or(true, |read| {
                    wide.transaction.read != WideBeatOrder::Independent && valid_value(&read.value)
                });
                let write_valid = entry.write.as_ref().map_or(true, |write| {
                    wide.transaction.write != WideBeatOrder::Independent
                        && valid_value(&write.value) && valid_value(&write.mask)
                        && write.mask.iter().any(|&mask| mask != 0)
                        && write.value.iter().zip(&write.mask).all(|(value, mask)| value & !mask == 0)
                });
                if index >= node.data.len()
                    || previous.is_some_and(|previous| index <= previous)
                    || (entry.read.is_none() && entry.write.is_none())
                    || !read_valid || !write_valid
                {
                    return Err(CompleteSnapshotError::InvalidTransaction {
                        stable_id: slot.stable_id.clone(), linear_index: index,
                    });
                }
                previous = Some(index);
            }
            validated.push((slot, &expected.active));
        }
        if transactions.next().is_some() {
            return Err(CompleteSnapshotError::TransactionLayout);
        }
        self.restore_state_complete(&snapshot.base)?;
        for (slot, active) in validated {
            let mut node = borrow_node_mut(&slot.node);
            let wide = node.wide.as_mut().unwrap();
            for entry in active {
                if let Some(read) = &entry.read {
                    let mut value = [0; wide::MAX_WORDS];
                    value[..read.value.len()].copy_from_slice(&read.value);
                    wide.pending_reads.insert(entry.linear_index, wide::PendingWideRead { value, ok: read.source_ok });
                }
                if let Some(write) = &entry.write {
                    let mut pending = wide::PendingWideWrite::default();
                    pending.value[..write.value.len()].copy_from_slice(&write.value);
                    pending.mask[..write.mask.len()].copy_from_slice(&write.mask);
                    wide.pending_writes.insert(entry.linear_index, pending);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_pending_read_and_write_without_replaying_callbacks() {
        fn bank() -> (RegisterMap<u64>, TypedReg<u64, u64>) {
            let mut map = RegisterMap::new(16, "snapshot", None);
            let reg = map.create_reg::<u64>(0, "wide").with_split64_policy(Split64Policy::COMPLETE_ON_HIGH).no_log();
            reg.on_read(|calls, value, _| {
                *calls += 1;
                Ok(value)
            });
            reg.on_write(|calls, _, _| {
                *calls += 1;
                Ok(())
            });
            map.finalize().unwrap();
            (map, reg)
        }

        let (mut source, source_reg) = bank();
        source_reg.write(0x1122_3344_5566_7788);
        assert_eq!(source.try_mmio_read_sized(&mut 0, 0, 4).value, 0x5566_7788);
        assert_eq!(
            source.try_mmio_write_sized(&mut 0, 0, 0xaabb_ccdd, 4),
            RegMmioWriteResult::ok()
        );
        let snapshot = source.dump_state_complete().unwrap();

        let (mut target, target_reg) = bank();
        let mut calls = 0;
        target.restore_state_complete(&snapshot).unwrap();
        assert_eq!(target.try_mmio_read_sized(&mut calls, 4, 4).value, 0x1122_3344);
        assert_eq!(calls, 0);
        assert_eq!(
            target.try_mmio_write_sized(&mut calls, 4, 0xeeff_0011, 4),
            RegMmioWriteResult::ok()
        );
        assert_eq!(target_reg.read(), 0xeeff_0011_aabb_ccdd);
        assert_eq!(calls, 1);

        let mut invalid = snapshot;
        invalid.transactions[0].active[0].linear_index = 1;
        assert!(matches!(
            target.restore_state_complete(&invalid),
            Err(CompleteSnapshotError::InvalidTransaction { .. })
        ));
        assert_eq!(target_reg.read(), 0xeeff_0011_aabb_ccdd);
    }
}
