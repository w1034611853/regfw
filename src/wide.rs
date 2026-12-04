use super::*;

pub(super) const MAX_WORDS: usize = 32;
type Words = [u64; MAX_WORDS];

/// 宽寄存器值，最低有效 word 在下标 0。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WideValue<const BITS: usize>(Words);

impl<const BITS: usize> WideValue<BITS> {
    pub const BYTES: usize = {
        assert!(BITS > 64 && BITS <= 2048 && BITS % 8 == 0);
        BITS / 8
    };
    pub const WORDS: usize = Self::BYTES.div_ceil(8);

    /// 多余高位截掉，与窄寄存器的定宽值一致。
    pub fn from_words(words: &[u64]) -> Self {
        let mut value = [0; MAX_WORDS];
        let count = Self::WORDS.min(words.len());
        value[..count].copy_from_slice(&words[..count]);
        trim(&mut value, Self::BYTES);
        Self(value)
    }

    pub fn words(&self) -> &[u64] {
        &self.0[..Self::WORDS]
    }
}

impl<const BITS: usize> Default for WideValue<BITS> {
    fn default() -> Self {
        Self([0; MAX_WORDS])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WideBeatOrder {
    Independent,
    LowToHigh,
    HighToLow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WideTransactionPolicy {
    pub read: WideBeatOrder,
    pub write: WideBeatOrder,
}

impl WideTransactionPolicy {
    pub const INDEPENDENT: Self = Self { read: WideBeatOrder::Independent, write: WideBeatOrder::Independent };
    pub const LOW_TO_HIGH: Self = Self { read: WideBeatOrder::LowToHigh, write: WideBeatOrder::LowToHigh };
    pub const HIGH_TO_LOW: Self = Self { read: WideBeatOrder::HighToLow, write: WideBeatOrder::HighToLow };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WideAccess {
    ReadWrite,
    ReadOnly,
    WriteOnly,
    WriteOneToClear,
    WriteOneToSet,
    WriteZeroToClear,
    WriteZeroToSet,
    ReadClear,
}

type WideRead<Ctx> = Arc<dyn Fn(&mut Ctx, Words, &RegAccessInfo) -> RegCallbackResult<Words> + Send + Sync>;
type WideEvent<Ctx> = Arc<dyn Fn(&mut Ctx, Words, &RegAccessInfo) -> RegCallbackResult<()> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingWideRead {
    pub(super) value: Words,
    pub(super) ok: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PendingWideWrite {
    pub(super) value: Words,
    pub(super) mask: Words,
}

pub(super) struct WideNode<Ctx> {
    pub(super) bytes: usize,
    pub(super) values: Vec<u64>,
    pub(super) transaction: WideTransactionPolicy,
    pub(super) pending_reads: HashMap<usize, PendingWideRead>,
    pub(super) pending_writes: HashMap<usize, PendingWideWrite>,
    reset: Words,
    mask: Words,
    access: WideAccess,
    on_read: Option<WideRead<Ctx>>,
    on_write: Option<WideEvent<Ctx>>,
    on_read_complete: Option<WideEvent<Ctx>>,
}

fn trim(value: &mut Words, bytes: usize) {
    let words = bytes.div_ceil(8);
    value[words - 1] &= mask_for_bytes((bytes - 1) % 8 + 1);
    value[words..].fill(0);
}

impl<Ctx> WideNode<Ctx> {
    fn new(bytes: usize, elements: usize) -> Result<Self, RegisterMapError> {
        let count = bytes.div_ceil(8).checked_mul(elements).ok_or(RegisterMapError::ArithmeticOverflow)?;
        let mut mask = [u64::MAX; MAX_WORDS];
        trim(&mut mask, bytes);
        Ok(Self {
            bytes,
            values: vec![0; count],
            transaction: WideTransactionPolicy::LOW_TO_HIGH,
            pending_reads: HashMap::new(),
            pending_writes: HashMap::new(),
            reset: [0; MAX_WORDS],
            mask,
            access: WideAccess::ReadWrite,
            on_read: None,
            on_write: None,
            on_read_complete: None,
        })
    }

    pub(super) fn word_count(&self) -> usize {
        self.bytes.div_ceil(8)
    }

    fn load(&self, index: usize) -> Words {
        let width = self.word_count();
        let mut value = [0; MAX_WORDS];
        value[..width].copy_from_slice(&self.values[index * width..(index + 1) * width]);
        value
    }

    fn store(&mut self, index: usize, value: &Words) {
        let width = self.word_count();
        self.values[index * width..(index + 1) * width].copy_from_slice(&value[..width]);
    }

    pub(super) fn reset(&mut self) {
        let width = self.word_count();
        for value in self.values.chunks_exact_mut(width) {
            value.copy_from_slice(&self.reset[..width]);
        }
        self.clear_pending();
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending_reads.clear();
        self.pending_writes.clear();
    }
}

/// 由普通 RegisterMap / RegScope 管理的强类型宽寄存器句柄。
pub struct WideReg<const BITS: usize, Ctx> {
    node: Arc<RegisterCell<RegNode<Ctx>>>,
    index: usize,
}

impl<const BITS: usize, Ctx> Clone for WideReg<BITS, Ctx> {
    fn clone(&self) -> Self {
        Self { node: Arc::clone(&self.node), index: self.index }
    }
}

impl<const BITS: usize, Ctx> WideReg<BITS, Ctx> {
    pub fn at(&self, index: usize) -> Self {
        assert!(index < borrow_node(&self.node).data.len(), "wide register element out of range");
        Self { node: Arc::clone(&self.node), index }
    }

    pub fn read(&self) -> WideValue<BITS> {
        WideValue(borrow_node(&self.node).wide.as_ref().unwrap().load(self.index))
    }

    pub fn reset(&self) -> usize {
        borrow_node_mut(&self.node).reset();
        1
    }

    pub fn write(&self, value: WideValue<BITS>) {
        let mut node = borrow_node_mut(&self.node);
        node.wide.as_mut().unwrap().store(self.index, &value.0);
        node.data[self.index] = value.0[0];
    }

    pub fn with_transaction(self, policy: WideTransactionPolicy) -> Self {
        let mut node = borrow_node_mut(&self.node);
        let wide = node.wide.as_mut().unwrap();
        wide.transaction = policy;
        wide.clear_pending();
        drop(node);
        self
    }

    pub fn with_access(self, access: WideAccess) -> Self {
        borrow_node_mut(&self.node).wide.as_mut().unwrap().access = access;
        self
    }

    pub fn with_mask(self, mask: WideValue<BITS>) -> Self {
        borrow_node_mut(&self.node).wide.as_mut().unwrap().mask = mask.0;
        self
    }

    pub fn with_reset(self, value: WideValue<BITS>) -> Self {
        borrow_node_mut(&self.node).wide.as_mut().unwrap().reset = value.0;
        self
    }

    pub fn no_log(self) -> Self {
        borrow_node_mut(&self.node).log_policy = LogPolicy::Hidden;
        self
    }

    pub fn with_reset_scope(self, scope: ResetScope) -> Self {
        borrow_node_mut(&self.node).reset_scope = scope;
        self
    }

    pub fn with_reset_domains(self, domains: ResetDomains) -> Self {
        borrow_node_mut(&self.node).reset_domains = domains;
        self
    }

    pub fn with_access_width_policy(self, policy: RegisterAccessWidthPolicy) -> Self {
        borrow_node_mut(&self.node).access_width_policy = policy;
        self
    }

    pub fn on_read<F>(&self, callback: F) -> &Self
    where
        F: Fn(&mut Ctx, WideValue<BITS>, &RegAccessInfo) -> RegCallbackResult<WideValue<BITS>> + Send + Sync + 'static,
    {
        let mut node = borrow_node_mut(&self.node);
        assert!(!node.read_bindings_frozen, "read callbacks are frozen on this register");
        let slot = &mut node.wide.as_mut().unwrap().on_read;
        assert!(slot.is_none(), "wide on_read callback already registered");
        *slot = Some(Arc::new(move |ctx, value, info| callback(ctx, WideValue(value), info).map(|value| value.0)));
        self
    }

    pub fn on_write<F>(&self, callback: F) -> &Self
    where
        F: Fn(&mut Ctx, WideValue<BITS>, &RegAccessInfo) -> RegCallbackResult<()> + Send + Sync + 'static,
    {
        let mut node = borrow_node_mut(&self.node);
        let slot = &mut node.wide.as_mut().unwrap().on_write;
        assert!(slot.is_none(), "wide on_write callback already registered");
        *slot = Some(Arc::new(move |ctx, value, info| callback(ctx, WideValue(value), info)));
        self
    }

    pub fn on_read_complete<F>(&self, callback: F) -> &Self
    where
        F: Fn(&mut Ctx, WideValue<BITS>, &RegAccessInfo) -> RegCallbackResult<()> + Send + Sync + 'static,
    {
        let mut node = borrow_node_mut(&self.node);
        assert!(!node.read_bindings_frozen, "read callbacks are frozen on this register");
        let slot = &mut node.wide.as_mut().unwrap().on_read_complete;
        assert!(slot.is_none(), "wide on_read_complete callback already registered");
        *slot = Some(Arc::new(move |ctx, value, info| callback(ctx, WideValue(value), info)));
        self
    }
}

/// 用于 `register_bundle!` 的宽寄存器规格。
pub struct WideRegisterSpec<const BITS: usize> {
    offset: u32,
    dims: Vec<usize>,
    strides: Vec<u32>,
    reset: WideValue<BITS>,
    mask: WideValue<BITS>,
    access: WideAccess,
    transaction: WideTransactionPolicy,
    log_policy: LogPolicy,
}

impl<const BITS: usize> WideRegisterSpec<BITS> {
    pub fn new(offset: u32) -> Self {
        Self {
            offset,
            dims: vec![1],
            strides: vec![0],
            reset: WideValue::default(),
            mask: WideValue::from_words(&[u64::MAX; MAX_WORDS]),
            access: WideAccess::ReadWrite,
            transaction: WideTransactionPolicy::LOW_TO_HIGH,
            log_policy: LogPolicy::Normal,
        }
    }

    pub fn multistride(mut self, dimensions: &[usize], strides: &[u32]) -> Self {
        self.dims = dimensions.to_vec();
        self.strides = strides.to_vec();
        self
    }

    pub fn reset(mut self, value: WideValue<BITS>) -> Self {
        self.reset = value;
        self
    }

    pub fn mask(mut self, mask: WideValue<BITS>) -> Self {
        self.mask = mask;
        self
    }

    pub fn access(mut self, access: WideAccess) -> Self {
        self.access = access;
        self
    }

    pub fn transaction(mut self, policy: WideTransactionPolicy) -> Self {
        self.transaction = policy;
        self
    }

    pub fn no_log(mut self) -> Self {
        self.log_policy = LogPolicy::Hidden;
        self
    }

    pub fn instantiate<Ctx>(
        &self, scope: &mut RegScope<'_, Ctx>, name: &str,
    ) -> Result<WideReg<BITS, Ctx>, LayoutError> {
        let register = scope.wide_reg_multistride(self.offset, self.dims.clone(), self.strides.clone(), name)?
            .with_reset(self.reset)
            .with_mask(self.mask)
            .with_access(self.access)
            .with_transaction(self.transaction);
        borrow_node_mut(&register.node).log_policy = self.log_policy;
        register.reset();
        Ok(register)
    }

    pub fn metadata(&self, name: &str) -> RegisterMetadata {
        RegisterMetadata {
            name: name.to_string(),
            rust_type: format!("WideValue<{BITS}>"),
            offset: self.offset,
            width_bytes: WideValue::<BITS>::BYTES,
            reset_value: self.reset.0[0],
            writable_mask: self.mask.0[0],
            access: format!("{:?}, {:?}", self.access, self.transaction),
            dims: self.dims.clone(),
            strides: self.strides.clone(),
            log_policy: self.log_policy,
            snapshot_kind: SnapshotKind::Migratable,
            snapshot_stable_id: None,
            snapshot_order: None,
            reset_domains: ResetDomains::STANDARD,
            reset_scope: None,
            access_width_policy: RegisterAccessWidthPolicy::LEGACY,
            split64_policy: Split64Policy::INDEPENDENT,
        }
    }
}

impl<Ctx> RegisterMap<Ctx> {
    pub fn try_create_wide_reg<const BITS: usize>(
        &mut self, addr: u32, name: &str,
    ) -> Result<WideReg<BITS, Ctx>, RegisterMapError> {
        if self.finalized {
            return Err(RegisterMapError::Finalized);
        }
        self.try_create_wide_reg_multistride(addr, vec![1], vec![0], name)
    }

    pub fn try_create_wide_reg_multistride<const BITS: usize>(
        &mut self, addr: u32, dims: Vec<usize>, strides: Vec<u32>, name: &str,
    ) -> Result<WideReg<BITS, Ctx>, RegisterMapError> {
        if dims.len() != strides.len() || dims.is_empty() || dims.len() > MAX_REG_DIMS {
            return Err(RegisterMapError::DimensionStrideMismatch { dims: dims.len(), strides: strides.len() });
        }
        if dims.contains(&0) {
            return Err(RegisterMapError::ZeroDimension);
        }
        let count = checked_dims_product(&dims).ok_or(RegisterMapError::ArithmeticOverflow)?;
        let occupied = WideValue::<BITS>::BYTES.next_multiple_of(4);
        let total = (count as u64).checked_mul(occupied as u64)
            .and_then(|total| total.checked_add(u64::from(addr)))
            .ok_or(RegisterMapError::ArithmeticOverflow)?;
        if total > self.map_size_bytes as u64 {
            return Err(RegisterMapError::AddressOutOfRange {
                offset: total - 1,
                map_size: self.map_size_bytes,
            });
        }
        let mut node = RegNode::new(name.to_string(), dims, u64::MAX, 0, false);
        node.value_size = 0;
        node.wide = Some(Box::new(WideNode::new(WideValue::<BITS>::BYTES, count)?));
        let node = Arc::new(RegisterCell::new(node));
        self.try_add_node_multistride(Arc::clone(&node), addr, &strides)?;
        Ok(WideReg { node, index: 0 })
    }

    pub(super) fn wide_read(
        &self, ctx: &mut Ctx, resolved: &ResolvedAccess<'_, Ctx>, info: &mut RegAccessInfo,
    ) -> RegMmioReadResult {
        let index = resolved.linear_index as usize;
        let offset = usize::from(resolved.internal_byte_offset);
        let size = usize::from(resolved.access_size);
        let word = offset / 8;
        let shift = (offset % 8) * 8;
        let lane_mask = mask_for_bytes(size);
        let mut node = borrow_node_mut(resolved.node);
        let log_policy = node.log_policy;
        let wide = node.wide.as_mut().unwrap();
        let order = wide.transaction.read;
        let start = order == WideBeatOrder::Independent || first(order, offset, size, wide.bytes);
        let finish = order == WideBeatOrder::Independent || last(order, offset, size, wide.bytes);
        let completion = wide.on_read_complete.clone();
        if !start {
            let snapshot = if finish { wide.pending_reads.remove(&index) } else { wide.pending_reads.get(&index).cloned() };
            let Some(snapshot) = snapshot else {
                return RegMmioReadResult::failed(0, RegMemTxResult::Unsupported);
            };
            drop(node);
            let lane = (snapshot.value[word] >> shift) & lane_mask;
            self.log_wide_beat(resolved, info, log_policy, "Read", lane);
            if finish && snapshot.ok {
                self.notify_wide(ctx, resolved, completion, snapshot.value, info, "on_read_complete");
            }
            return RegMmioReadResult::ok(lane);
        }
        wide.pending_reads.remove(&index);
        let before = wide.load(index);
        let mut value = before;
        if wide.access == WideAccess::WriteOnly {
            value.fill(0);
        } else if order == WideBeatOrder::Independent {
            value.fill(0);
            value[word] = before[word] & (lane_mask << shift);
        }
        let mut after = before;
        if wide.access == WideAccess::ReadClear {
            if order == WideBeatOrder::Independent {
                after[word] &= !(lane_mask << shift);
            } else {
                after.fill(0);
            }
            wide.store(index, &after);
        }
        let callback = wide.on_read.clone();
        let bytes = wide.bytes;
        info.stored_before = before[0];
        info.stored_after = after[0];
        node.data[index] = after[0];
        drop(node);
        let mut ok = true;
        if let Some(callback) = callback {
            match callback(ctx, value, info) {
                Ok(result) => value = result,
                Err(error) => {
                    self.log_callback_error("on_read", resolved, &error);
                    value.fill(0);
                    ok = false;
                }
            }
        }
        trim(&mut value, bytes);
        let lane = (value[word] >> shift) & lane_mask;
        self.log_wide_beat(resolved, info, log_policy, "Read", lane);
        if finish {
            if ok { self.notify_wide(ctx, resolved, completion, value, info, "on_read_complete"); }
        } else {
            borrow_node_mut(resolved.node).wide.as_mut().unwrap().pending_reads
                .insert(index, PendingWideRead { value, ok });
        }
        RegMmioReadResult::ok(lane)
    }

    pub(super) fn wide_write(
        &self, ctx: &mut Ctx, resolved: &ResolvedAccess<'_, Ctx>, info: &mut RegAccessInfo, value: RegData,
    ) -> RegMmioWriteResult {
        let index = resolved.linear_index as usize;
        let offset = usize::from(resolved.internal_byte_offset);
        let size = usize::from(resolved.access_size);
        let word = offset / 8;
        let shift = (offset % 8) * 8;
        let bus_mask = mask_for_bytes(size) << shift;
        let bus_data = (value << shift) & bus_mask;
        let mut node = borrow_node_mut(resolved.node);
        let log_policy = node.log_policy;
        let wide = node.wide.as_mut().unwrap();
        let order = wide.transaction.write;
        if wide.access == WideAccess::ReadOnly {
            return RegMmioWriteResult::ignored();
        }
        let mut pending = if order == WideBeatOrder::Independent {
            PendingWideWrite::default()
        } else {
            wide.pending_writes.remove(&index).unwrap_or_default()
        };
        pending.value[word] = (pending.value[word] & !bus_mask) | bus_data;
        pending.mask[word] |= bus_mask;
        if order != WideBeatOrder::Independent && !last(order, offset, size, wide.bytes) {
            wide.pending_writes.insert(index, pending);
            drop(node);
            self.log_wide_beat(resolved, info, log_policy, "Stage write", value & mask_for_bytes(size));
            return RegMmioWriteResult::ok();
        }
        let before = wide.load(index);
        let mut after = before;
        for i in 0..wide.word_count() {
            let mask = pending.mask[i] & wide.mask[i];
            let old = before[i];
            let bits = pending.value[i];
            after[i] = match wide.access {
                WideAccess::WriteOneToClear => old & !(bits & mask),
                WideAccess::WriteOneToSet => old | (bits & mask),
                WideAccess::WriteZeroToClear => old & !(!bits & mask),
                WideAccess::WriteZeroToSet => old | (!bits & mask),
                _ => (old & !mask) | (bits & mask),
            };
        }
        wide.store(index, &after);
        let callback = wide.on_write.clone();
        info.bus_data = pending.value[0];
        info.bus_mask = pending.mask[0];
        info.stored_before = before[0];
        info.stored_after = after[0];
        node.data[index] = after[0];
        drop(node);
        self.log_wide_beat(resolved, info, log_policy, "Write", value & mask_for_bytes(size));
        self.notify_wide(ctx, resolved, callback, before, info, "on_write");
        RegMmioWriteResult::ok()
    }

    #[named]
    fn log_wide_beat(
        &self, resolved: &ResolvedAccess<'_, Ctx>, info: &RegAccessInfo,
        policy: LogPolicy, operation: &str, value: RegData,
    ) {
        let name = RegTraceName { resolved };
        if policy == LogPolicy::Trace || (policy == LogPolicy::Normal && self.semantic_trace_selected()) {
            let trace = RegAccessTrace { resolved, info, split: None };
            ltrace!(self.logger, "{} {} {} +{:#x} = {:#x} | {}", self.name_prefix, operation, name,
                info.internal_byte_offset, value, trace);
        } else if policy == LogPolicy::Normal {
            ldebug!(self.logger, "{} {} {} +{:#x} = {:#x}", self.name_prefix, operation, name,
                info.internal_byte_offset, value);
        }
    }

    fn notify_wide(
        &self, ctx: &mut Ctx, resolved: &ResolvedAccess<'_, Ctx>, callback: Option<WideEvent<Ctx>>,
        value: Words, info: &RegAccessInfo, stage: &str,
    ) {
        if let Some(callback) = callback {
            if let Err(error) = callback(ctx, value, info) {
                self.log_callback_error(stage, resolved, &error);
            }
        }
    }
}

fn first(order: WideBeatOrder, offset: usize, size: usize, bytes: usize) -> bool {
    match order {
        WideBeatOrder::LowToHigh => offset == 0,
        WideBeatOrder::HighToLow => offset + size == bytes,
        WideBeatOrder::Independent => true,
    }
}

fn last(order: WideBeatOrder, offset: usize, size: usize, bytes: usize) -> bool {
    match order {
        WideBeatOrder::LowToHigh => offset + size == bytes,
        WideBeatOrder::HighToLow => offset == 0,
        WideBeatOrder::Independent => true,
    }
}

impl<Ctx> RegScope<'_, Ctx> {
    /// 在同一个 DSL aperture 内声明 72–2048 位的字节对齐寄存器。
    pub fn wide_reg<const BITS: usize>(
        &mut self, relative_offset: u32, name: impl AsRef<str>,
    ) -> Result<WideReg<BITS, Ctx>, LayoutError> {
        let occupied = (WideValue::<BITS>::BYTES as u32).next_multiple_of(4);
        let full_name = join_name(&self.prefix, name.as_ref());
        self.claim(relative_offset, occupied, full_name.clone())?;
        let absolute = self.base.checked_add(relative_offset).ok_or(LayoutError::ArithmeticOverflow)?;
        let register = self.map.try_create_wide_reg(absolute, &full_name)?;
        borrow_node_mut(&register.node).reset_scope = self.default_reset_scope;
        Ok(register)
    }

    pub fn wide_reg_multistride<const BITS: usize>(
        &mut self, relative_offset: u32, dimensions: Vec<usize>, strides: Vec<u32>, name: impl AsRef<str>,
    ) -> Result<WideReg<BITS, Ctx>, LayoutError> {
        let occupied = (WideValue::<BITS>::BYTES as u32).next_multiple_of(4);
        let (absolute, full_name) =
            self.claim_multistride(relative_offset, &dimensions, &strides, occupied, name.as_ref())?;
        Ok(self.map.try_create_wide_reg_multistride(absolute, dimensions, strides, &full_name)?
            .with_reset_scope(self.default_reset_scope))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_to_low_read_and_write_use_one_callback_and_merge_masks() {
        let mut map = RegisterMap::<Vec<(u64, u64)>>::new(0x40, "wide", None);
        let mut layout = map.layout("device");
        let bank = layout.aperture_at(0, 0x20, "bank", |scope| {
            let register = scope.wide_reg::<128>(0, "command")?
                .with_transaction(WideTransactionPolicy::HIGH_TO_LOW)
                .with_mask(WideValue::from_words(&[0xff, u64::MAX]))
                .no_log();
            Ok(register)
        }).unwrap();
        layout.alias_region(0x20, bank.region(), "mirror").unwrap();
        layout.finish().unwrap();
        bank.write(WideValue::from_words(&[0x1122, 0x3344]));
        bank.on_read_complete(|events, value, _| {
            events.push((value.words()[0], value.words()[1]));
            Ok(())
        });
        bank.on_write(|events, value, _| {
            events.push((value.words()[0], value.words()[1]));
            Ok(())
        });

        let mut events = Vec::new();
        assert_eq!(map.try_mmio_read_sized(&mut events, 0, 8).result, RegMemTxResult::Unsupported);
        assert_eq!(map.try_mmio_read_sized(&mut events, 0x28, 8).value, 0x3344);
        assert_eq!(map.try_mmio_read_sized(&mut events, 0, 8).value, 0x1122);
        assert_eq!(events, [(0x1122, 0x3344)]);
        assert_eq!(map.try_mmio_write_sized(&mut events, 8, 0xaaaa, 8), RegMmioWriteResult::ok());
        assert_eq!(bank.read().words(), &[0x1122, 0x3344]);
        assert_eq!(map.try_mmio_write_sized(&mut events, 0x20, 0x55bb, 8), RegMmioWriteResult::ok());
        assert_eq!(bank.read().words(), &[0x11bb, 0xaaaa]);
        assert_eq!(events, [(0x1122, 0x3344), (0x1122, 0x3344)]);
    }

    #[test]
    fn compact_snapshot_restores_both_directions_for_2048_bit_register() {
        let mut map = RegisterMap::<u32>::new(0x200, "migration", None);
        let register = map.try_create_wide_reg::<2048>(0, "data").unwrap().no_log();
        let initial: Vec<_> = (1..=32).collect();
        register.write(WideValue::from_words(&initial));
        register.on_read(|calls, value, _| {
            *calls += 1;
            Ok(value)
        });
        map.finalize().unwrap();
        let mut calls = 0;
        assert_eq!(map.try_mmio_read_sized(&mut calls, 0, 8).value, 1);
        assert_eq!(map.try_mmio_write_sized(&mut calls, 0, 0xabcd, 8), RegMmioWriteResult::ok());
        let bytes = map.dump_state_compact().unwrap();
        assert_eq!(&bytes[..8], b"RFCS0002");
        assert!(matches!(map.dump_state_complete(), Err(CompleteSnapshotError::WideTransactionsPresent)));
        register.write(WideValue::from_words(&[0xfeed]));
        assert!(map.restore_state_compact(&bytes[..bytes.len() - 1]).is_err());
        assert_eq!(register.read().words()[0], 0xfeed);
        map.restore_state_compact(&bytes).unwrap();
        assert_eq!(map.try_mmio_read_sized(&mut calls, 248, 8).value, 32);
        assert_eq!(calls, 1);
        assert_eq!(map.try_mmio_write_sized(&mut calls, 248, 0xffee, 8), RegMmioWriteResult::ok());
        assert_eq!(register.read().words()[0], 0xabcd);
        assert_eq!(register.read().words()[31], 0xffee);
    }
}
