//! Register entities: stable storage, metadata, behaviors and typed handles
//! (C++ `src/internal/entity_state.hpp`, `src/runtime/handles.cpp`).
//!
//! Entities live in a chunked arena inside `MapCore` and never move. Values
//! use cells, transaction borrows never cross user code, and configuration
//! cells are frozen while dispatch is active or after finalization.

use std::any::TypeId;
use std::cell::{Cell, UnsafeCell};
use std::fmt::Write as _;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::rc::{Rc, Weak};

use crate::access_info::{
    MappedIndexSite, RegAccessInfo, ScalarAccessFrame, ScalarReadContext, TypedRegAccessInfo,
};
use crate::behavior::{self, Access, AccessRule, RegInit, WideAccessRule};
use crate::dsl::FieldDesc;
use crate::callback::{
    ConditionCallback, CtxPtr, EventCallback, IndexResolverCallback, ScalarReadBehavior,
    ScalarReadSource, ScalarWriteBehavior, WideEventCallback, WideReadBehavior, WideReadSource,
    WideWriteBehavior,
};
use crate::map_core::MapCore;
use crate::types::*;

pub(crate) type NodePtr = *mut EntityState;

// ---------------------------------------------------------------------------
// Arena
// ---------------------------------------------------------------------------

type Slot = UnsafeCell<MaybeUninit<EntityState>>;
const CHUNK: usize = 64;

/// Chunked arena: growing it never moves an existing entity.
pub(crate) struct EntityArena {
    chunks: Vec<Box<[Slot]>>,
    len: usize,
}

impl EntityArena {
    pub(crate) const fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }

    pub(crate) fn push(&mut self, entity: EntityState) -> NodePtr {
        let index = self.len;
        if index % CHUNK == 0 {
            self.chunks.push(
                (0..CHUNK).map(|_| Slot::new(MaybeUninit::uninit())).collect::<Vec<_>>().into_boxed_slice(),
            );
        }
        self.len += 1;
        let slot = self.chunks[index / CHUNK][index % CHUNK].get();
        // SAFETY: the slot is unoccupied and does not move for the arena's lifetime.
        unsafe {
            slot.cast::<EntityState>().write(entity);
            slot.cast()
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn get(&self, index: u32) -> Option<&EntityState> {
        let index = index as usize;
        (index < self.len).then(|| {
            // SAFETY: every slot below `len` holds a live entity.
            unsafe { &*self.chunks[index / CHUNK][index % CHUNK].get().cast::<EntityState>() }
        })
    }

    pub(crate) fn get_mut(&mut self, index: u32) -> Option<&mut EntityState> {
        let index = index as usize;
        if index >= self.len {
            return None;
        }
        // SAFETY: `&mut self` exclusively borrows the arena and the slot is live.
        Some(unsafe { &mut *self.chunks[index / CHUNK][index % CHUNK].get().cast::<EntityState>() })
    }

    pub(crate) fn node(&self, index: u32) -> Option<NodePtr> {
        self.get(index).map(|node| node as *const EntityState as NodePtr)
    }

    /// Drops the entities pushed after the first `len`.
    pub(crate) fn truncate(&mut self, len: usize) {
        while self.len > len {
            self.len -= 1;
            let slot = &self.chunks[self.len / CHUNK][self.len % CHUNK];
            // SAFETY: every slot below `len` holds a live entity.
            unsafe { slot.get().cast::<EntityState>().drop_in_place() };
        }
    }

    pub(crate) fn entities_mut(&mut self) -> impl Iterator<Item = &mut EntityState> {
        let len = self.len;
        self.chunks.iter_mut().zip(0..).flat_map(move |(chunk, index)| {
            chunk.iter_mut().enumerate().filter(move |(k, _)| index * CHUNK + *k < len).map(|(_, slot)| {
                // SAFETY: slots below `len` hold live entities and no other reference exists.
                unsafe { (*slot.get()).assume_init_mut() }
            })
        })
    }

    pub(crate) fn entities(&self) -> impl Iterator<Item = &EntityState> {
        self.chunks
            .iter()
            .flatten()
            .take(self.len)
            .map(|slot| {
                // SAFETY: the first `len` slots hold live entities.
                unsafe { &*slot.get().cast::<EntityState>() }
            })
    }
}

impl Drop for EntityArena {
    fn drop(&mut self) {
        for slot in self.chunks.iter_mut().flatten().take(self.len) {
            // SAFETY: each live entity is dropped exactly once.
            unsafe { slot.get().cast::<EntityState>().drop_in_place() };
        }
    }
}

// ---------------------------------------------------------------------------
// Multi-beat transaction state
// ---------------------------------------------------------------------------

/// In-flight read/write state of one register element.
#[derive(Clone)]
pub(crate) struct TransactionState {
    /// Snapshot of a multi-beat read, or the value latched for the next beat.
    pub snapshot: WideRegData,
    pub write_pending: WideRegData,
    pub write_mask: WideRegData,
    pub has_read_snapshot: bool,
    /// False once an `on_read` starting a snapshot failed; the completion event is then skipped.
    pub read_source_ok: bool,
    /// Byte window `(offset, size)` latched for the next beat.
    pub latch: Option<(u32, u8)>,
}

impl Default for TransactionState {
    fn default() -> Self {
        Self {
            snapshot: WideRegData::ZERO,
            write_pending: WideRegData::ZERO,
            write_mask: WideRegData::ZERO,
            has_read_snapshot: false,
            read_source_ok: true,
            latch: None,
        }
    }
}

impl TransactionState {
    /// True while any multi-beat state must be kept.
    #[inline(always)]
    pub(crate) fn is_active(&self, words: usize) -> bool {
        self.has_read_snapshot
            || self.latch.is_some()
            || !self.read_source_ok
            || !self.write_mask.is_zero(words)
    }
}

// ---------------------------------------------------------------------------
// Descriptors
// ---------------------------------------------------------------------------

/// Compile-time description of one register.
#[derive(Clone, Copy)]
pub struct RegDesc {
    pub name: &'static str,
    /// Offset inside the entity; 4-byte aligned.
    pub offset: u64,
    /// 8, 16, 32, 64, or a byte-aligned width above 64 up to 2048.
    pub value_bits: u32,
    /// Array dimensions in declaration order; empty for a scalar register.
    pub dims: [u32; MAX_REG_DIMS],
    /// Element stride of each dimension in bytes; 4-byte aligned.
    pub strides: [u64; MAX_REG_DIMS],
    pub rank: u8,
    pub access: Access,
    /// Mixed behavior rules; they replace `access` when non-empty.
    pub rules: &'static [AccessRule],
    pub wide_rules: &'static [WideAccessRule],
    pub reset: RegInit,
    pub writable_mask: RegInit,
    pub reset_domains: ResetDomains,
    /// `None` inherits the reset scope of the declaring entity.
    pub reset_scope: Option<ResetScope>,
    pub access_widths: RegisterAccessWidthPolicy,
    /// `None` selects `INDEPENDENT`, or `LOW_TO_HIGH` for a wide register.
    pub transaction: Option<TransactionPolicy>,
    pub log: LogPolicy,
    pub snapshot: SnapshotKind,
    pub stable_id: &'static str,
    pub order: Option<u32>,
    pub initial_reset: bool,
}

impl RegDesc {
    pub const DEFAULT: Self = Self {
        name: "",
        offset: 0,
        value_bits: 32,
        dims: [1; MAX_REG_DIMS],
        strides: [0; MAX_REG_DIMS],
        rank: 0,
        access: Access::Rw,
        rules: &[],
        wide_rules: &[],
        reset: RegInit::ZERO,
        writable_mask: RegInit::ALL,
        reset_domains: ResetDomains::STANDARD,
        reset_scope: None,
        access_widths: RegisterAccessWidthPolicy::LEGACY,
        transaction: None,
        log: LogPolicy::Normal,
        snapshot: SnapshotKind::Migratable,
        stable_id: "",
        order: None,
        initial_reset: true,
    };

    pub const fn new(name: &'static str, offset: u64, value_bits: u32) -> Self {
        Self {
            name,
            offset,
            value_bits,
            ..Self::DEFAULT
        }
    }

    pub const fn reset(mut self, value: RegData) -> Self {
        self.reset = RegInit::scalar(value);
        self
    }

    /// Reset value of a wide register, little-endian words.
    pub const fn reset_words(mut self, words: &'static [u64]) -> Self {
        self.reset = RegInit::words(words);
        self
    }

    pub const fn mask(mut self, value: RegData) -> Self {
        self.writable_mask = RegInit::scalar(value);
        self
    }

    /// Writable mask of a wide register, little-endian words.
    pub const fn mask_words(mut self, words: &'static [u64]) -> Self {
        self.writable_mask = RegInit::words(words);
        self
    }

    pub const fn access(mut self, access: Access) -> Self {
        self.access = access;
        self
    }

    pub const fn mixed(mut self, rules: &'static [AccessRule]) -> Self {
        self.rules = rules;
        self
    }

    pub const fn mixed_wide(mut self, rules: &'static [WideAccessRule]) -> Self {
        self.wide_rules = rules;
        self
    }

    /// Declares an array. `dims` and `strides` have the same length, 1..=8.
    pub const fn array(mut self, dims: &'static [u32], strides: &'static [u64]) -> Self {
        let mut d = 0;
        while d < dims.len() {
            self.dims[d] = dims[d];
            self.strides[d] = strides[d];
            d += 1;
        }
        self.rank = dims.len() as u8;
        self
    }

    pub const fn reset_domains(mut self, domains: ResetDomains) -> Self {
        self.reset_domains = domains;
        self
    }

    pub const fn reset_scope(mut self, scope: ResetScope) -> Self {
        self.reset_scope = Some(scope);
        self
    }

    pub const fn access_widths(mut self, widths: RegisterAccessWidthPolicy) -> Self {
        self.access_widths = widths;
        self
    }

    pub const fn transaction(mut self, policy: TransactionPolicy) -> Self {
        self.transaction = Some(policy);
        self
    }

    pub const fn log(mut self, policy: LogPolicy) -> Self {
        self.log = policy;
        self
    }

    pub const fn snapshot(mut self, kind: SnapshotKind) -> Self {
        self.snapshot = kind;
        self
    }

    pub const fn stable_id(mut self, id: &'static str) -> Self {
        self.stable_id = id;
        self
    }

    pub const fn order(mut self, order: u32) -> Self {
        self.order = Some(order);
        self
    }

    /// Storage starts at zero instead of the reset value.
    pub const fn defer_initial_reset(mut self) -> Self {
        self.initial_reset = false;
        self
    }
}

// ---------------------------------------------------------------------------
// Access group plans
// ---------------------------------------------------------------------------

pub(crate) struct Coordinate {
    pub key: FieldDesc,
    pub dimension: u8,
    pub identity: bool,
}

pub(crate) enum Resolver {
    /// Index into `MapCore::index_slots`; `u32::MAX` while a derivation has none.
    Slot(u32),
    Inline(Box<IndexResolverCallback>),
}

pub(crate) struct Condition {
    pub callback: ConditionCallback,
}

pub(crate) struct PlanDerivation {
    pub source: FieldDesc,
    pub output: FieldDesc,
    pub condition: Option<Condition>,
    /// Domain an identity-domain condition names; a user predicate keeps `None`.
    pub condition_domain: Option<u32>,
    pub resolver: Resolver,
    /// Key of a keyed resolver; `None` for an inline one.
    pub resolver_name: Option<&'static str>,
    pub fallback: Option<FieldDesc>,
    /// When the condition fails, the logical index passes through.
    pub passthrough: bool,
    pub metadata_only: bool,
}

/// Type-erased plan of one access group, shared by every member register.
pub(crate) struct AccessGroupPlan {
    pub name: Rc<str>,
    pub coordinates: Vec<Coordinate>,
    pub derivations: Vec<PlanDerivation>,
}

impl AccessGroupPlan {
    /// Fills the access fields of `info`: coordinates first, then each derivation.
    pub(crate) fn run(
        &self,
        core: &MapCore,
        ctx: CtxPtr,
        info: &mut RegAccessInfo<'_>,
    ) -> Result<(), Failure> {
        for c in &self.coordinates {
            let value = if c.identity {
                match info.identity {
                    Some(identity) => RegData::from(identity.resolved_id),
                    None => return Err(Failure::new(ErrorKind::Identity, "access has no identity")),
                }
            } else {
                match info.request_index.dimension(usize::from(c.dimension)) {
                    Some(coordinate) => RegData::from(coordinate) & low_mask(u32::from(c.key.bits)),
                    None => return Err(Failure::new(ErrorKind::Device, "coordinate dimension missing")),
                }
            };
            info.index_fields
                .insert(c.key.id, c.key.name, value, (!c.identity).then_some(c.dimension))?;
        }
        for d in &self.derivations {
            let (logical, dimension) = match info.index_fields.get(d.source.id) {
                Some(field) => (field.value, field.dimension),
                None => (0, None),
            };
            let Some(dimension) = dimension else {
                return Err(Failure::new(ErrorKind::Device, "missing derivation source coordinate"));
            };
            let enabled = match &d.condition {
                Some(condition) => core.call_condition(condition, ctx, info)?,
                None => true,
            };
            let value = if enabled {
                match &d.resolver {
                    Resolver::Slot(slot) => core.resolve_index_slot(*slot, ctx, info, logical)?,
                    Resolver::Inline(resolver) => resolver.resolve(ctx, info, logical)?,
                }
            } else if d.passthrough {
                logical
            } else {
                match d.fallback.and_then(|key| info.index_fields.get(key.id)) {
                    Some(field) => field.value,
                    None => {
                        return Err(Failure::new(
                            ErrorKind::Device,
                            "missing derivation fallback coordinate",
                        ))
                    }
                }
            };
            info.mapped_fields.insert(
                d.output.id,
                d.output.name,
                value,
                if d.metadata_only { None } else { Some(dimension) },
            )?;
        }
        Ok(())
    }
}

/// One access group installed on a register.
pub(crate) struct Derivation {
    pub name: Rc<str>,
    pub plan: Rc<AccessGroupPlan>,
}

/// Fast plan of a group with one `u32` coordinate and one keyed, unconditional resolver.
pub(crate) struct SingleIndexPlan {
    pub site: MappedIndexSite,
    pub extent: u32,
    pub coefficient: u32,
    /// Index into `MapCore::access_resolvers`.
    pub resolver: u32,
    pub metadata_only: bool,
}

// ---------------------------------------------------------------------------
// Entity state
// ---------------------------------------------------------------------------

/// Address metadata of one register: where its elements live.
pub(crate) struct RegViewLayout {
    /// Declared stride of each dimension.
    pub(crate) strides: Box<[u64]>,
    /// Element offsets relative to the entity origin, in declaration order.
    pub(crate) local_addresses: Box<[u64]>,
    /// Address of the first mapping of each element.
    pub(crate) mapped_addresses: Box<[u64]>,
    pub(crate) element_mapped: Box<[bool]>,
    /// True once a view maps any element.
    pub(crate) mapped: bool,
    pub(crate) layout_scope: usize,
    pub(crate) display_name: String,
}

pub(crate) struct CustomBehavior {
    pub write: ScalarWriteBehavior,
    pub read: ScalarReadBehavior,
}

pub(crate) struct WideCustomBehavior {
    pub write: WideWriteBehavior,
    pub read: WideReadBehavior,
}

/// Data only wide registers (above 64 bits) carry.
pub(crate) struct WideNode {
    pub rules: Option<Box<[WideAccessRule]>>,
    pub writable_mask: WideRegData,
    pub reset_value: WideRegData,
    pub custom: Option<Box<WideCustomBehavior>>,
    pub read: Option<WideReadSource>,
    pub on_write: Option<WideEventCallback>,
    pub on_read_complete: Option<WideEventCallback>,
}

pub(crate) struct EntityCallbacks {
    pub custom: Option<Box<CustomBehavior>>,
    pub read: Option<ScalarReadSource>,
    pub on_write: Option<EventCallback>,
    pub on_read_complete: Option<EventCallback>,
}

/// Runtime state of one register; its array elements share it.
pub(crate) struct EntityState {
    // Written on the MMIO path.
    /// Element storage; each word is independently mutable during serialized access.
    pub(crate) storage: Box<[Cell<u64>]>,
    /// Sorted `(element, state)` of the elements with in-flight multi-beat state.
    /// Allocated when the first multi-beat transaction starts.
    pub(crate) transactions: UnsafeCell<Vec<(u32, TransactionState)>>,
    pub(crate) generation: Cell<u64>,
    // Immutable after creation.
    pub(crate) value_bytes: u32,
    pub(crate) value_bits: u32,
    pub(crate) writable_mask: RegData,
    pub(crate) reset_value: RegData,
    pub(crate) dims: [u32; MAX_REG_DIMS],
    /// `linear / multipliers[d] % dims[d]` is coordinate `d` of an element.
    pub(crate) multipliers: [u32; MAX_REG_DIMS],
    pub(crate) rank: u8,
    pub(crate) count: u32,
    pub(crate) reset_domains: ResetDomains,
    pub(crate) reset_scope: ResetScope,
    pub(crate) widths: RegisterAccessWidthPolicy,
    pub(crate) transaction_policy: TransactionPolicy,
    pub(crate) log_policy: LogPolicy,
    pub(crate) snapshot: SnapshotMeta,
    pub(crate) instance: Option<u32>,
    pub(crate) id: u32,
    pub(crate) name: String,
    pub(crate) layout: RegViewLayout,
    // Frozen at finish.
    pub(crate) builtin: Access,
    pub(crate) rules: Option<Box<[AccessRule]>>,
    pub(crate) callbacks: UnsafeCell<EntityCallbacks>,
    /// Owned by the entity; empty for registers of 64 bits or less.
    pub(crate) wide: Option<Box<UnsafeCell<WideNode>>>,
    pub(crate) single_index: Option<Box<SingleIndexPlan>>,
    pub(crate) derivations: Vec<Derivation>,
    /// Native access size served by the fast path: 1, 2 or 4; 0 when none.
    pub(crate) fast_size: u8,
    /// Fast path directions: bit 0 read, bit 1 write.
    pub(crate) fast_directions: u8,
}

fn overflow() -> Error {
    Error::configuration("register address overflow")
}

/// # Safety
/// Entities belong to one `MapCore`. Handles and nodes must not outlive it,
/// and MMIO, reset and snapshots of a map run one at a time on one thread.
impl EntityState {
    /// Creates one register with storage for all of its elements.
    ///
    /// `map_size` bounds every element; their addresses start at the declared
    /// offset.
    pub(crate) fn create(
        spec: &RegDesc,
        name: String,
        instance: Option<u32>,
        default_scope: ResetScope,
        id: u32,
        map_size: u64,
    ) -> Result<Self, Error> {
        let bits = spec.value_bits;
        let wide = bits > 64;
        if !(matches!(bits, 8 | 16 | 32 | 64)
            || (wide && bits <= MAX_REGISTER_BITS as u32 && bits % 8 == 0))
        {
            return Err(Error::configuration(format!(
                "{}: register storage must be 8/16/32/64 or byte-aligned wide up to {MAX_REGISTER_BITS} bits",
                spec.name
            )));
        }
        let rank = spec.rank as usize;
        if spec.offset % 4 != 0 || rank > MAX_REG_DIMS {
            return Err(Error::configuration(format!(
                "{}: invalid register base or rank",
                spec.name
            )));
        }
        let dims = &spec.dims[..rank];
        let mut count: u64 = 1;
        for &d in dims {
            if d == 0 || count > u32::MAX as u64 / d as u64 {
                return Err(Error::configuration("invalid/overflowing register dimensions"));
            }
            count *= d as u64;
        }
        if spec.strides[..rank].iter().any(|&stride| stride % 4 != 0) {
            return Err(Error::configuration("register stride must be 4-byte aligned"));
        }
        behavior::validate_mixed(spec.rules)?;
        behavior::validate_wide_mixed(spec.wide_rules)?;
        if !spec.wide_rules.is_empty() && !wide {
            return Err(Error::configuration("wide behavior rules require a wide register"));
        }

        let count = count as u32;
        let mut full_dims = [1; MAX_REG_DIMS];
        full_dims[..rank].copy_from_slice(dims);
        let mut multipliers = [1; MAX_REG_DIMS];
        for d in (0..rank.saturating_sub(1)).rev() {
            multipliers[d] = multipliers[d + 1] * dims[d + 1];
        }

        let value_bytes = bits / 8;
        let limbs = WideRegData::limbs(bits);
        let occupied = (value_bytes as u64 + 3) & !3;
        let value_mask = low_mask(bits);
        let mut local_addresses = Vec::with_capacity(count as usize);
        for element in 0..count {
            let (mut address, mut rest) = (spec.offset, element);
            for d in (0..rank).rev() {
                let coordinate = (rest % dims[d]) as u64;
                rest /= dims[d];
                let Some(step) = coordinate.checked_mul(spec.strides[d]) else {
                    return Err(overflow());
                };
                let Some(sum) = address.checked_add(step) else {
                    return Err(overflow());
                };
                address = sum;
            }
            local_addresses.push(address);
        }
        // Element intervals must not overlap, whatever the declaration axis order is.
        let mut order: Vec<u32> = (0..count).collect();
        order.sort_unstable_by_key(|&k| local_addresses[k as usize]);
        for pair in order.windows(2) {
            let (before, after) = (
                local_addresses[pair[0] as usize],
                local_addresses[pair[1] as usize],
            );
            if before + occupied > after {
                return Err(Error::configuration(format!(
                    "{}: register array elements overlap at 0x{before:x} and 0x{after:x}",
                    spec.name
                )));
            }
        }
        for &local in &local_addresses {
            if local.checked_add(occupied).is_none_or(|end| end > map_size) {
                return Err(Error::configuration(format!("{}: register outside map", spec.name)));
            }
        }

        let reset_wide = spec.reset.to_wide(bits);
        let mask_wide = spec.writable_mask.to_wide(bits);
        let mut words = vec![0u64; count as usize * limbs];
        if spec.initial_reset {
            for element in 0..count as usize {
                words[element * limbs..(element + 1) * limbs].copy_from_slice(&reset_wide.words()[..limbs]);
            }
        }
        let storage = words.into_iter().map(Cell::new).collect::<Vec<_>>().into_boxed_slice();

        let (rules, builtin) = if spec.rules.is_empty() && spec.wide_rules.is_empty() {
            (None, spec.access)
        } else {
            (Some(Box::from(spec.rules)), Access::Rw)
        };
        let transaction_policy = spec.transaction.unwrap_or(if wide {
            TransactionPolicy::LOW_TO_HIGH
        } else {
            TransactionPolicy::INDEPENDENT
        });
        let stable_id = if spec.stable_id.is_empty() {
            match instance.filter(|_| !name.contains('[')) {
                Some(instance) => format!("{name}[{instance}]"),
                None => name.clone(),
            }
        } else {
            spec.stable_id.to_owned()
        };
        let layout = RegViewLayout {
            strides: spec.strides[..rank].into(),
            local_addresses: local_addresses.clone().into(),
            mapped_addresses: local_addresses.into(),
            element_mapped: vec![false; count as usize].into(),
            mapped: false,
            layout_scope: usize::MAX,
            display_name: name.clone(),
        };
        let wide = wide.then(|| Box::new(UnsafeCell::new(WideNode {
            rules: (!spec.wide_rules.is_empty()).then(|| Box::from(spec.wide_rules)),
            writable_mask: mask_wide,
            reset_value: reset_wide,
            custom: None,
            read: None,
            on_write: None,
            on_read_complete: None,
        })));
        Ok(Self {
            storage,
            transactions: UnsafeCell::new(Vec::new()),
            generation: Cell::new(0),
            value_bytes,
            value_bits: bits,
            writable_mask: mask_wide.low_u64() & value_mask,
            reset_value: reset_wide.low_u64() & value_mask,
            dims: full_dims,
            multipliers,
            rank: spec.rank,
            count,
            reset_domains: spec.reset_domains,
            reset_scope: spec.reset_scope.unwrap_or(default_scope),
            widths: spec.access_widths,
            transaction_policy,
            log_policy: spec.log,
            snapshot: SnapshotMeta {
                stable_id,
                order: spec.order,
                kind: spec.snapshot,
            },
            instance,
            id,
            name,
            layout,
            builtin,
            rules,
            callbacks: UnsafeCell::new(EntityCallbacks {
                custom: None,
                read: None,
                on_write: None,
                on_read_complete: None,
            }),
            wide,
            single_index: None,
            derivations: Vec::new(),
            fast_size: 0,
            fast_directions: 0,
        })
    }

    // ---- traits ----

    /// Freezes what the fast path may serve: the native access size and the
    /// directions that need neither transaction state nor the generic pipeline.
    pub(crate) fn prepare_fast_path(&mut self) {
        self.fast_size = match self.value_bytes {
            1 | 2 | 4 => self.value_bytes as u8,
            _ => 0,
        };
        self.fast_directions = 0;
        let observed = self.has_read() || self.has_on_write() || self.has_on_read_complete();
        if self.fast_size == 0 || !self.is_builtin() || observed || !self.widths.allows(self.fast_size) {
            self.fast_size = 0;
            return;
        }
        self.fast_directions = u8::from(self.transaction_policy.read == ReadMode::Independent)
            | (u8::from(self.transaction_policy.write == WriteMode::Independent) << 1);
    }

    #[inline(always)]
    pub(crate) fn element_count(&self) -> u32 {
        self.count
    }

    #[inline(always)]
    pub(crate) const fn is_wide(&self) -> bool {
        self.value_bytes > 8
    }

    /// 64-bit limbs that carry value.
    #[inline(always)]
    pub(crate) fn limbs(&self) -> usize {
        WideRegData::limbs(self.value_bits)
    }

    /// Bus footprint of one element, rounded up to 4 bytes.
    #[inline(always)]
    pub(crate) fn occupied(&self) -> u64 {
        (self.value_bytes as u64 + 3) & !3
    }

    #[inline(always)]
    pub(crate) const fn value_mask(&self) -> RegData {
        low_mask(self.value_bits)
    }

    #[inline(always)]
    pub(crate) fn wide(&self) -> Option<&WideNode> {
        // SAFETY: wide configuration is frozen before dispatch and never mutated through this reference.
        self.wide.as_deref().map(|wide| unsafe { &*wide.get() })
    }

    #[inline(always)]
    pub(crate) fn callbacks(&self) -> &EntityCallbacks {
        // SAFETY: callback configuration is frozen before dispatch.
        unsafe { &*self.callbacks.get() }
    }

    #[inline(always)]
    pub(crate) fn custom(&self) -> Option<&CustomBehavior> {
        self.callbacks().custom.as_deref()
    }

    #[inline(always)]
    pub(crate) fn has_read(&self) -> bool {
        self.callbacks().read.is_some() || self.wide().is_some_and(|wide| wide.read.is_some())
    }

    #[inline(always)]
    pub(crate) fn has_on_write(&self) -> bool {
        self.callbacks().on_write.is_some() || self.wide().is_some_and(|wide| wide.on_write.is_some())
    }

    #[inline(always)]
    pub(crate) fn has_on_read_complete(&self) -> bool {
        self.callbacks().on_read_complete.is_some()
            || self.wide().is_some_and(|wide| wide.on_read_complete.is_some())
    }

    #[inline(always)]
    pub(crate) fn is_builtin(&self) -> bool {
        self.rules.is_none()
            && self.custom().is_none()
            && self.wide().is_none_or(|wide| wide.custom.is_none() && wide.rules.is_none())
    }

    #[inline(always)]
    pub(crate) fn plain_ro(&self) -> bool {
        self.is_builtin() && self.builtin == Access::Ro
    }

    // ---- shape ----

    #[inline(always)]
    pub(crate) fn index(&self, linear: u32) -> RegElementIndex {
        RegElementIndex::from_dims_unchecked(&self.dims[..self.rank as usize], linear)
    }

    /// Coordinate of an element along one dimension.
    #[inline(always)]
    pub(crate) fn coordinate(&self, linear: u32, dimension: u8) -> u32 {
        linear / self.multipliers[dimension as usize] % self.dims[dimension as usize]
    }

    /// Name of an element as reports show it: the view path when a view
    /// mapped the register, the entity name otherwise.
    pub(crate) fn display_element_name(&self, linear: u32) -> String {
        if !self.layout.mapped {
            return self.element_name(linear);
        }
        let short = self.name.rsplit('.').next().unwrap_or(&self.name);
        let mut out = format!("{}.{}", self.layout.display_name, short);
        if self.count > 1 {
            for c in self.index(linear).coordinates() {
                let _ = write!(out, "[{c}]");
            }
        }
        out
    }

    /// Name of the entity the register belongs to: its name without the register.
    pub(crate) fn entity_name(&self) -> &str {
        self.name.rsplit_once('.').map_or(self.name.as_str(), |(entity, _)| entity)
    }

    pub(crate) fn element_name(&self, linear: u32) -> String {
        let mut out = self.name.clone();
        if self.count > 1 {
            for c in self.index(linear).coordinates() {
                let _ = write!(out, "[{c}]");
            }
        }
        out
    }

    pub(crate) fn metadata(&self) -> RegisterMetadata {
        let wide = self.wide();
        RegisterMetadata {
            name: self.name.clone(),
            address: self.layout.mapped_addresses.first().copied().unwrap_or(0),
            width_bits: self.value_bits,
            reset_value: self.reset_value,
            writable_mask: self.writable_mask,
            dimensions: self.dims[..self.rank as usize].to_vec(),
            strides: self.layout.strides.to_vec(),
            reset_domains: self.reset_domains,
            reset_scope: self.reset_scope,
            access_widths: self.widths,
            log_policy: self.log_policy,
            snapshot: self.snapshot.clone(),
            wide_reset_value: wide.map_or(WideRegData::ZERO, |wide| wide.reset_value),
            wide_writable_mask: wide.map_or_else(|| WideRegData::mask(MAX_REGISTER_BITS as u32), |wide| {
                wide.writable_mask
            }),
            transaction_policy: self.transaction_policy,
        }
    }

    // ---- storage ----

    #[inline(always)]
    fn storage_word(&self, index: u32, word: usize) -> &Cell<u64> {
        &self.storage[index as usize * self.limbs() + word]
    }

    #[inline(always)]
    pub(crate) fn read_scalar(&self, index: u32) -> RegData {
        self.storage_word(index, 0).get() & self.value_mask()
    }

    #[inline(always)]
    pub(crate) fn write_scalar(&self, index: u32, value: RegData) {
        self.storage_word(index, 0).set(value & self.value_mask());
    }

    /// Low `self.limbs()` words of an element; higher words of `out` stay clear.
    pub(crate) fn read_wide(&self, index: u32, out: &mut WideRegData) {
        *out = WideRegData::ZERO;
        for i in 0..self.limbs() {
            out.set_word(i, self.storage_word(index, i).get());
        }
    }

    pub(crate) fn write_wide(&self, index: u32, value: &WideRegData) {
        let mask = WideRegData::mask(self.value_bits);
        for i in 0..self.limbs() {
            self.storage_word(index, i).set(value.word(i) & mask.word(i));
        }
    }

    /// Restores the reset value of every element and drops in-flight transactions.
    pub(crate) fn reset(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        for index in 0..self.count {
            match self.wide() {
                Some(wide) => self.write_wide(index, &wide.reset_value),
                None => self.write_scalar(index, self.reset_value),
            }
        }
        // SAFETY: no reference into the transaction list is alive.
        unsafe { (*self.transactions.get()).clear() }
    }

    pub(crate) fn update_transaction<R>(&self, index: u32, f: impl FnOnce(&mut TransactionState) -> R) -> R {
        // SAFETY: the closure runs synchronously and never invokes user code.
        let slots = unsafe { &mut *self.transactions.get() };
        let position = match slots.binary_search_by_key(&index, |slot| slot.0) {
            Ok(position) => position,
            Err(position) => {
                slots.insert(position, (index, TransactionState::default()));
                position
            }
        };
        f(&mut slots[position].1)
    }

    pub(crate) fn transaction_state(&self, index: u32) -> Option<TransactionState> {
        // SAFETY: the cloned state does not borrow the transaction vector.
        let slots = unsafe { &*self.transactions.get() };
        slots.binary_search_by_key(&index, |slot| slot.0).ok().map(|position| slots[position].1.clone())
    }

    pub(crate) fn clear_write_pending(&self, index: u32) {
        self.update_transaction(index, |state| {
            state.write_pending = WideRegData::ZERO;
            state.write_mask = WideRegData::ZERO;
        });
    }

    /// Removes the state of element `index` once it holds nothing in flight.
    pub(crate) fn prune_transaction(&self, index: u32, words: usize) {
        // SAFETY: as `transaction_slot`.
        let slots = unsafe { &mut *self.transactions.get() };
        if let Ok(position) = slots.binary_search_by_key(&index, |slot| slot.0) {
            if !slots[position].1.is_active(words) {
                slots.remove(position);
            }
        }
    }

}

/// In-flight multi-beat state, for snapshots. Nothing here runs on the MMIO path.
impl EntityState {
    /// Elements with in-flight state and their state, ascending.
    pub(crate) fn transactions(&self) -> impl Iterator<Item = (u32, &TransactionState)> {
        // SAFETY: the list is only read here.
        let slots = unsafe { &*self.transactions.get() };
        slots.iter().map(|slot| (slot.0, &slot.1))
    }

    /// Words one element of this register occupies in a snapshot.
    pub(crate) fn snapshot_words(&self) -> usize {
        self.count as usize * if self.is_wide() { (self.value_bytes as usize).div_ceil(8) } else { 1 }
    }
}

// ---------------------------------------------------------------------------
// Erased adapters for typed callbacks
// ---------------------------------------------------------------------------

/// Return value of a read callback: `None` keeps the value that was read.
trait ReadOutcome<T: RegisterValue> {
    fn outcome(self) -> Result<Option<T>, Error>;
}

impl<T: RegisterValue> ReadOutcome<T> for Option<T> {
    #[inline(always)]
    fn outcome(self) -> Result<Option<T>, Error> {
        Ok(self)
    }
}

impl<T: RegisterValue> ReadOutcome<T> for Result<Option<T>, Error> {
    #[inline(always)]
    fn outcome(self) -> Result<Option<T>, Error> {
        self
    }
}

/// Return value of an event callback.
trait EventOutcome {
    fn check(self) -> Result<(), Error>;
}

impl EventOutcome for () {
    #[inline(always)]
    fn check(self) -> Result<(), Error> {
        Ok(())
    }
}

impl EventOutcome for Result<(), Error> {
    #[inline(always)]
    fn check(self) -> Result<(), Error> {
        self
    }
}

type Info<'i, const RANK: usize> = &'i TypedRegAccessInfo<'i, RANK>;
type Frame<'f> = &'f ScalarAccessFrame<'f>;

/// Erased entry points of a scalar read callback and the two ways to call it.
struct ReadThunk<T, Ctx, const RANK: usize, F, A, B, R>(PhantomData<fn() -> (T, Ctx, F, A, B, R)>);

impl<T: RegisterValue, Ctx: 'static, const RANK: usize, F, A, B, R> ReadThunk<T, Ctx, RANK, F, A, B, R>
where
    R: ReadOutcome<T>,
    A: for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
    B: for<'f> Fn(&F, &mut Ctx, T, Frame<'f>) -> R,
{
    fn full(
        target: *mut (),
        ctx: CtxPtr,
        value: RegData,
        info: &RegAccessInfo,
    ) -> Result<RegData, Error> {
        // SAFETY: `target` holds the `(F, A, B)` installed by `read_source` and
        // `ctx` is the device the callback was registered with.
        let ((f, via_info, _), ctx, value) =
            unsafe { (&*(target as *const (F, A, B)), &mut *(ctx as *mut Ctx), T::from_reg_data(value)) };
        let info = TypedRegAccessInfo::<RANK>::trusted(info);
        Ok(via_info(f, ctx, value, &info).outcome()?.map_or(value.into_reg_data(), |v| v.into_reg_data()))
    }

    fn frame(
        target: *mut (),
        ctx: CtxPtr,
        value: RegData,
        frame: &ScalarAccessFrame,
    ) -> Result<RegData, Error> {
        // SAFETY: as `full`.
        let ((f, _, via_frame), ctx, value) =
            unsafe { (&*(target as *const (F, A, B)), &mut *(ctx as *mut Ctx), T::from_reg_data(value)) };
        Ok(via_frame(f, ctx, value, frame).outcome()?.map_or(value.into_reg_data(), |v| v.into_reg_data()))
    }
}

fn make_read_source<T: RegisterValue, Ctx: 'static, const RANK: usize, F, A, B, R>(
    f: F,
    via_info: A,
    via_frame: B,
) -> ScalarReadSource
where
    F: 'static,
    R: ReadOutcome<T>,
    A: 'static + for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
    B: 'static + for<'f> Fn(&F, &mut Ctx, T, Frame<'f>) -> R,
{
    type Thunk<T, Ctx, const RANK: usize, F, A, B, R> = ReadThunk<T, Ctx, RANK, F, A, B, R>;
    ScalarReadSource::new(
        (f, via_info, via_frame),
        Thunk::<T, Ctx, RANK, F, A, B, R>::full,
        Thunk::<T, Ctx, RANK, F, A, B, R>::frame,
    )
}

struct WideReadThunk<T, Ctx, const RANK: usize, F, A, R>(PhantomData<fn() -> (T, Ctx, F, A, R)>);

impl<T: RegisterValue, Ctx: 'static, const RANK: usize, F, A, R> WideReadThunk<T, Ctx, RANK, F, A, R>
where
    R: ReadOutcome<T>,
    A: for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
{
    fn full(
        target: *mut (),
        ctx: CtxPtr,
        value: &WideRegData,
        info: &RegAccessInfo,
    ) -> Result<WideRegData, Error> {
        // SAFETY: as `ReadThunk::full`.
        let ((f, via_info), ctx, original) = unsafe {
            (&*(target as *const (F, A)), &mut *(ctx as *mut Ctx), T::Raw::from_wide(value))
        };
        let info = TypedRegAccessInfo::<RANK>::trusted(info);
        let value = via_info(f, ctx, T::from_raw(original), &info)
            .outcome()?
            .map_or(original, |v| v.into_raw());
        Ok(value.into_wide())
    }
}

fn make_wide_read_source<T: RegisterValue, Ctx: 'static, const RANK: usize, F, A, R>(f: F, via_info: A) -> WideReadSource
where
    R: ReadOutcome<T>,
    A: 'static + for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
{
    WideReadSource::new((f, via_info), WideReadThunk::<T, Ctx, RANK, F, A, R>::full)
}

struct EventThunk<T, Ctx, const RANK: usize, F, A, B, R>(PhantomData<fn() -> (T, Ctx, F, A, B, R)>);

impl<T: RegisterValue, Ctx: 'static, const RANK: usize, F, A, B, R> EventThunk<T, Ctx, RANK, F, A, B, R>
where
    R: EventOutcome,
    A: for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
    B: for<'f> Fn(&F, &mut Ctx, T, Frame<'f>) -> R,
{
    fn full(target: *mut (), ctx: CtxPtr, value: RegData, info: &RegAccessInfo) -> Result<(), Error> {
        // SAFETY: as `ReadThunk::full`.
        let ((f, via_info, _), ctx, value) =
            unsafe { (&*(target as *const (F, A, B)), &mut *(ctx as *mut Ctx), T::from_reg_data(value)) };
        let info = TypedRegAccessInfo::<RANK>::trusted(info);
        via_info(f, ctx, value, &info).check()
    }

    fn frame(
        target: *mut (),
        ctx: CtxPtr,
        value: RegData,
        frame: &ScalarAccessFrame,
    ) -> Result<(), Error> {
        // SAFETY: as `ReadThunk::full`.
        let ((f, _, via_frame), ctx, value) =
            unsafe { (&*(target as *const (F, A, B)), &mut *(ctx as *mut Ctx), T::from_reg_data(value)) };
        via_frame(f, ctx, value, frame).check()
    }
}

fn make_event_callback<T: RegisterValue, Ctx: 'static, const RANK: usize, F, A, B, R>(
    f: F,
    via_info: A,
    via_frame: B,
) -> EventCallback
where
    F: 'static,
    R: EventOutcome,
    A: 'static + for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
    B: 'static + for<'f> Fn(&F, &mut Ctx, T, Frame<'f>) -> R,
{
    type Thunk<T, Ctx, const RANK: usize, F, A, B, R> = EventThunk<T, Ctx, RANK, F, A, B, R>;
    EventCallback::new(
        (f, via_info, via_frame),
        Thunk::<T, Ctx, RANK, F, A, B, R>::full,
        Some(Thunk::<T, Ctx, RANK, F, A, B, R>::frame),
    )
}

struct WideEventThunk<T, Ctx, const RANK: usize, F, A, R>(PhantomData<fn() -> (T, Ctx, F, A, R)>);

impl<T: RegisterValue, Ctx: 'static, const RANK: usize, F, A, R> WideEventThunk<T, Ctx, RANK, F, A, R>
where
    R: EventOutcome,
    A: for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
{
    fn full(
        target: *mut (),
        ctx: CtxPtr,
        value: &WideRegData,
        info: &RegAccessInfo,
    ) -> Result<(), Error> {
        // SAFETY: as `ReadThunk::full`.
        let ((f, via_info), ctx, value) = unsafe {
            (
                &*(target as *const (F, A)),
                &mut *(ctx as *mut Ctx),
                T::from_raw(T::Raw::from_wide(value)),
            )
        };
        let info = TypedRegAccessInfo::<RANK>::trusted(info);
        via_info(f, ctx, value, &info).check()
    }
}

fn make_wide_event_callback<T: RegisterValue, Ctx: 'static, const RANK: usize, F, A, R>(f: F, via_info: A) -> WideEventCallback
where
    R: EventOutcome,
    A: 'static + for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
{
    WideEventCallback::new((f, via_info), WideEventThunk::<T, Ctx, RANK, F, A, R>::full)
}

fn custom_write<Ctx: 'static, W>(target: *mut (), ctx: CtxPtr, current: RegData, value: RegData, mask: RegData) -> RegData
where
    W: Fn(&mut Ctx, RegData, RegData, RegData) -> RegData,
{
    // SAFETY: `target` holds `W` and `ctx` is the device it was registered with.
    let (write, ctx) = unsafe { (&*(target as *const W), &mut *(ctx as *mut Ctx)) };
    (write)(ctx, current, value, mask)
}

fn custom_read<Ctx: 'static, R>(target: *mut (), ctx: CtxPtr, stored: &mut RegData, mask: RegData) -> RegData
where
    R: Fn(&mut Ctx, &mut RegData, RegData) -> RegData,
{
    // SAFETY: as `custom_write`.
    let (read, ctx) = unsafe { (&*(target as *const R), &mut *(ctx as *mut Ctx)) };
    (read)(ctx, stored, mask)
}

fn wide_custom_write<Ctx: 'static, W>(
    target: *mut (),
    ctx: CtxPtr,
    current: &WideRegData,
    value: &WideRegData,
    mask: &WideRegData,
) -> WideRegData
where
    W: Fn(&mut Ctx, &WideRegData, &WideRegData, &WideRegData) -> WideRegData,
{
    // SAFETY: as `custom_write`.
    let (write, ctx) = unsafe { (&*(target as *const W), &mut *(ctx as *mut Ctx)) };
    (write)(ctx, current, value, mask)
}

fn wide_custom_read<Ctx: 'static, R>(
    target: *mut (),
    ctx: CtxPtr,
    stored: &mut WideRegData,
    mask: &WideRegData,
) -> WideRegData
where
    R: Fn(&mut Ctx, &mut WideRegData, &WideRegData) -> WideRegData,
{
    // SAFETY: as `custom_write`.
    let (read, ctx) = unsafe { (&*(target as *const R), &mut *(ctx as *mut Ctx)) };
    (read)(ctx, stored, mask)
}

fn already_registered(name: &str, callback: &str) -> Error {
    Error::configuration(format!("{callback} already registered: {name}"))
}

// ---------------------------------------------------------------------------
// Typed handle
// ---------------------------------------------------------------------------

/// Typed, single-threaded handle to a register or one of its elements.
/// Cloning is cheap; every operation validates that its creating map is alive.
///
/// ```compile_fail
/// use register_framework::RegView;
/// fn assert_send<T: Send>() {}
/// assert_send::<RegView<u32>>();
/// ```
///
/// ```compile_fail
/// use register_framework::RegView;
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<RegView<u32>>();
/// ```
pub struct RegView<T: RegisterValue, Ctx: 'static = (), const RANK: usize = 0> {
    owner: Weak<MapCore>,
    entity: u32,
    base_index: u32,
    count: u32,
    marker: PhantomData<fn(T, Ctx) -> (T, Ctx)>,
}

impl<T: RegisterValue, Ctx, const RANK: usize> Clone for RegView<T, Ctx, RANK> {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.clone(),
            entity: self.entity,
            base_index: self.base_index,
            count: self.count,
            marker: PhantomData,
        }
    }
}

#[cold]
#[inline(never)]
fn element_out_of_range() -> ! {
    panic!("register view element out of range")
}

#[cold]
#[inline(never)]
fn rank_mismatch() -> ! {
    panic!("typed handle rank mismatch")
}

impl<T: RegisterValue, Ctx: 'static, const RANK: usize> RegView<T, Ctx, RANK> {
    pub(crate) fn from_node(owner: &Rc<MapCore>, node: NodePtr) -> Self {
        let register = crate::decoder::entity(node);
        Self {
            owner: Rc::downgrade(owner),
            entity: register.id,
            base_index: 0,
            count: register.element_count(),
            marker: PhantomData,
        }
    }

    /// Adopts the whole register `node` was created for, checking its owner,
    /// context, value representation, width and rank in every build.
    #[doc(hidden)]
    pub fn adopt(node: crate::view::EntityRef) -> Self {
        let owner = node.owner.upgrade().unwrap_or_else(|| panic!("register handle expired"));
        let register = owner.arena.get(node.entity).unwrap_or_else(|| panic!("register handle expired"));
        let view = Self {
            owner: Rc::downgrade(&owner),
            entity: node.entity,
            base_index: 0,
            count: register.element_count(),
            marker: PhantomData,
        };
        view.validate(&owner, register).unwrap_or_else(|error| panic!("{error}"));
        view
    }

    fn validate(&self, core: &MapCore, register: &EntityState) -> Result<(), Error> {
        if core.context_type != TypeId::of::<Ctx>()
            || T::BITS != <T::Raw as RegisterRaw>::BITS
            || register.value_bits as usize != T::BITS
            || register.rank as usize != RANK
            || register.is_wide() != (<T::Raw as RegisterRaw>::BITS > 64)
        {
            return Err(Error::configuration("typed handle does not match register context, rank, or storage"));
        }
        Ok(())
    }

    pub(crate) fn owner(&self) -> &Weak<MapCore> {
        &self.owner
    }

    pub(crate) fn entity_index(&self) -> u32 {
        self.entity
    }

    pub(crate) fn live(&self) -> Result<Rc<MapCore>, Error> {
        self.owner.upgrade().ok_or_else(|| Error::new(ErrorKind::Access, "register handle expired"))
    }

    pub(crate) fn entity_in<'a>(&self, core: &'a MapCore) -> Result<&'a EntityState, Error> {
        let register = core.arena.get(self.entity).ok_or_else(|| Error::new(ErrorKind::Access, "register handle expired"))?;
        self.validate(core, register)?;
        Ok(register)
    }

    fn with_entity<R>(&self, f: impl FnOnce(&MapCore, &EntityState) -> R) -> R {
        let core = self.live().unwrap_or_else(|error| panic!("{error}"));
        let register = self.entity_in(&core).unwrap_or_else(|error| panic!("{error}"));
        f(&core, register)
    }

    #[inline(always)]
    /// Linear index of the first element this view exposes.
    pub(crate) fn base_index(&self) -> u32 {
        self.base_index
    }

    /// Number of elements this view exposes.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// Value width in bits.
    pub const WIDTH_BITS: usize = T::BITS;

    /// True while the map that created this handle is alive.
    pub fn is_alive(&self) -> bool {
        self.owner.upgrade().is_some_and(|core| core.arena.get(self.entity).is_some())
    }

    /// Number of elements this handle spans.
    #[inline(always)]
    pub fn size(&self) -> usize {
        self.count as usize
    }

    pub fn rank(&self) -> usize {
        self.with_entity(|_, node| node.rank as usize)
    }

    // ---- element selection ----

    /// Element `i` of a rank 1 array.
    pub fn at(&self, i: usize) -> Self {
        self.at_nd(&[i])
    }

    /// Element `(i, j)` of a rank 2 array.
    pub fn at2(&self, i: usize, j: usize) -> Self {
        self.at_nd(&[i, j])
    }

    /// Element at `coords`, one coordinate per dimension.
    pub fn at_nd(&self, coords: &[usize]) -> Self {
        let linear = self.with_entity(|_, node| {
            if node.rank as usize != coords.len() {
                rank_mismatch();
            }
            let mut linear = 0;
            for (d, &c) in coords.iter().enumerate() {
                if c >= node.dims[d] as usize {
                    element_out_of_range();
                }
                linear = linear * node.dims[d] as usize + c;
            }
            linear
        });
        self.element(linear)
    }

    /// Element number `i` in declaration order, whatever the rank.
    pub fn at_element(&self, i: usize) -> Self {
        self.element(i)
    }

    /// Element selected by a typed index; it must match the register shape.
    pub fn at_index(&self, index: &TypedRegElementIndex<RANK>) -> Self {
        self.with_entity(|_, node| {
            let raw = index.raw;
            if raw.rank() != node.rank as usize || node.index(raw.linear()) != *raw {
                element_out_of_range();
            }
        });
        self.element(index.raw.linear() as usize)
    }

    /// Rank 1 slice `[offset, offset + count)`; `None` runs to the end.
    pub fn subspan(&self, offset: usize, count: Option<usize>) -> Self {
        let remaining = (self.count as usize).checked_sub(offset).unwrap_or_else(|| element_out_of_range());
        let extent = count.unwrap_or(remaining);
        if extent > remaining {
            element_out_of_range();
        }
        Self {
            owner: self.owner.clone(),
            entity: self.entity,
            base_index: self.base_index + offset as u32,
            count: extent as u32,
            marker: PhantomData,
        }
    }

    fn element(&self, linear: usize) -> Self {
        if linear < self.base_index as usize || linear - self.base_index as usize >= self.count as usize {
            element_out_of_range();
        }
        Self {
            owner: self.owner.clone(),
            entity: self.entity,
            base_index: linear as u32,
            count: 1,
            marker: PhantomData,
        }
    }

    // ---- values (direct storage access: no behavior, no callbacks) ----

    /// Raw value of the first element of this handle.
    pub fn raw(&self) -> T::Raw {
        if self.count == 0 {
            element_out_of_range();
        }
        self.with_entity(|_, node| {
            if <T::Raw as RegisterRaw>::BITS > 64 {
                let mut wide = WideRegData::ZERO;
                node.read_wide(self.base_index, &mut wide);
                T::Raw::from_wide(&wide)
            } else {
                T::Raw::from_reg_data(node.read_scalar(self.base_index))
            }
        })
    }

    /// Stores a raw value into the first element of this handle.
    pub fn set_raw(&self, value: T::Raw) {
        if self.count == 0 {
            element_out_of_range();
        }
        self.with_entity(|_, node| {
            if <T::Raw as RegisterRaw>::BITS > 64 {
                node.write_wide(self.base_index, &value.into_wide());
            } else {
                node.write_scalar(self.base_index, value.into_reg_data());
            }
        });
    }

    /// Reads the first element of this handle.
    #[inline]
    pub fn read(&self) -> T {
        T::from_raw(self.raw())
    }

    /// Writes the first element of this handle.
    #[inline]
    pub fn write(&self, value: T) {
        self.set_raw(value.into_raw())
    }

    /// Modifies the raw value in place.
    #[inline]
    pub fn modify(&self, f: impl FnOnce(&mut T::Raw)) {
        let mut raw = self.raw();
        f(&mut raw);
        self.set_raw(raw);
    }

    // ---- entity ----

    /// Restores the reset value of the whole register and drops in-flight transactions.
    pub fn reset(&self) {
        self.with_entity(|_, node| node.reset());
    }

    /// Register name with the element coordinates, e.g. `QUEUE[1][2]`.
    pub fn diagnostic_name(&self) -> String {
        self.with_entity(|_, node| {
            if self.count == 0 {
                format!("{}[empty]", node.name)
            } else {
                node.element_name(self.base_index)
            }
        })
    }

    /// Mapped address of the first element. Views must have been installed.
    pub fn address(&self) -> Result<u64, Error> {
        let core = self.live()?;
        let node = self.entity_in(&core)?;
        if self.count == 0 {
            return Err(Error::new(ErrorKind::Access, "empty register view has no address"));
        }
        let index = self.base_index as usize;
        if !node.layout.element_mapped[index] {
            return Err(Error::new(ErrorKind::Access, "register element has no address mapping"));
        }
        Ok(node.layout.mapped_addresses[index])
    }

    pub fn metadata(&self) -> RegisterMetadata {
        self.with_entity(|_, node| node.metadata())
    }

    pub fn has_on_read(&self) -> bool {
        self.with_entity(|_, node| node.has_read())
    }

    pub fn has_on_write(&self) -> bool {
        self.with_entity(|_, node| node.has_on_write())
    }

    pub fn has_on_read_complete(&self) -> bool {
        self.with_entity(|_, node| node.has_on_read_complete())
    }

    // ---- on_read ----

    /// Provides the value read: `Some` replaces it, `None` keeps it.
    /// Receives the value read and the typed access info.
    pub fn on_read<F>(&self, f: F) -> &Self
    where
        F: for<'i> Fn(&mut Ctx, T, Info<'i, RANK>) -> Option<T> + 'static,
    {
        self.read_callback::<F, Option<T>, _, _>(f, |f, ctx, value, info| f(ctx, value, info), |f, ctx, value, frame| {
            frame.with_info(|info| f(ctx, value, &TypedRegAccessInfo::trusted(info)))
        })
        .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_read`](Self::on_read). A failure is logged and returns
    /// [`REG_READ_CALLBACK_ERROR_MAGIC`] to the bus.
    pub fn try_on_read<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: for<'i> Fn(&mut Ctx, T, Info<'i, RANK>) -> Result<Option<T>, Error> + 'static,
    {
        self.read_callback::<F, Result<Option<T>, Error>, _, _>(f, |f, ctx, value, info| f(ctx, value, info), |f, ctx, value, frame| {
            frame.with_info(|info| f(ctx, value, &TypedRegAccessInfo::trusted(info)))
        })
    }

    /// [`on_read`](Self::on_read) with access info only.
    pub fn on_read_info<F>(&self, f: F) -> &Self
    where
        F: for<'i> Fn(&mut Ctx, Info<'i, RANK>) -> Option<T> + 'static,
    {
        self.read_callback::<F, Option<T>, _, _>(f, |f, ctx, _, info| f(ctx, info), |f, ctx, _, frame| {
            frame.with_info(|info| f(ctx, &TypedRegAccessInfo::trusted(info)))
        })
        .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_read_info`](Self::on_read_info).
    pub fn try_on_read_info<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: for<'i> Fn(&mut Ctx, Info<'i, RANK>) -> Result<Option<T>, Error> + 'static,
    {
        self.read_callback::<F, Result<Option<T>, Error>, _, _>(f, |f, ctx, _, info| f(ctx, info), |f, ctx, _, frame| {
            frame.with_info(|info| f(ctx, &TypedRegAccessInfo::trusted(info)))
        })
    }

    /// [`on_read`](Self::on_read) with the value read only. Access info is never assembled.
    pub fn on_read_value<F>(&self, f: F) -> &Self
    where
        F: Fn(&mut Ctx, T) -> Option<T> + 'static,
    {
        self.read_callback::<F, Option<T>, _, _>(f, |f, ctx, value, _| f(ctx, value), |f, ctx, value, _| f(ctx, value))
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_read_value`](Self::on_read_value).
    pub fn try_on_read_value<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: Fn(&mut Ctx, T) -> Result<Option<T>, Error> + 'static,
    {
        self.read_callback::<F, Result<Option<T>, Error>, _, _>(f, |f, ctx, value, _| f(ctx, value), |f, ctx, value, _| f(ctx, value))
    }

    /// [`on_read`](Self::on_read) with the bus address, target address, linear
    /// element and the value before the read.
    pub fn on_read_scalar<F>(&self, f: F) -> &Self
    where
        F: Fn(&mut Ctx, T, ScalarReadContext) -> Option<T> + 'static,
    {
        self.read_callback::<F, Option<T>, _, _>(
            f,
            |f, ctx, value, info| f(ctx, value, ScalarReadContext::from_info(info)),
            |f, ctx, value, frame| f(ctx, value, frame.read_context()),
        )
        .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_read_scalar`](Self::on_read_scalar).
    pub fn try_on_read_scalar<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: Fn(&mut Ctx, T, ScalarReadContext) -> Result<Option<T>, Error> + 'static,
    {
        self.read_callback::<F, Result<Option<T>, Error>, _, _>(
            f,
            |f, ctx, value, info| f(ctx, value, ScalarReadContext::from_info(info)),
            |f, ctx, value, frame| f(ctx, value, frame.read_context()),
        )
    }

    fn read_callback<F, R, A, B>(&self, f: F, via_info: A, via_frame: B) -> Result<&Self, Error>
    where
        F: 'static,
        R: ReadOutcome<T>,
        A: 'static + for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
        B: 'static + for<'f> Fn(&F, &mut Ctx, T, Frame<'f>) -> R,
    {
        let core = self.live()?;
        let node = self.entity_in(&core)?;
        core.mutable_bindings()?;
        if node.has_read() {
            return Err(already_registered(&node.name, "on_read"));
        }
        // SAFETY: dispatch has not started, so no callback reference is live.
        unsafe {
            if <T::Raw as RegisterRaw>::BITS > 64 {
                (*node.wide.as_deref().expect("wide storage").get()).read =
                    Some(make_wide_read_source::<T, Ctx, RANK, F, A, R>(f, via_info));
            } else {
                (*node.callbacks.get()).read =
                    Some(make_read_source::<T, Ctx, RANK, F, A, B, R>(f, via_info, via_frame));
            }
        }
        Ok(self)
    }

    // ---- on_read_complete ----

    /// Runs after the behavior and `on_read`. Receives the value returned to
    /// the bus and the typed access info. It cannot change the value.
    pub fn on_read_complete<F>(&self, f: F) -> &Self
    where
        F: for<'i> Fn(&mut Ctx, T, Info<'i, RANK>) + 'static,
    {
        self.event_callback::<F, (), _, _>(true, "on_read_complete", f, |f, ctx, value, info| f(ctx, value, info), |f, ctx, value, frame| {
            frame.with_info(|info| f(ctx, value, &TypedRegAccessInfo::trusted(info)))
        })
        .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_read_complete`](Self::on_read_complete). A failure is logged.
    pub fn try_on_read_complete<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: for<'i> Fn(&mut Ctx, T, Info<'i, RANK>) -> Result<(), Error> + 'static,
    {
        self.event_callback::<F, Result<(), Error>, _, _>(true, "on_read_complete", f, |f, ctx, value, info| f(ctx, value, info), |f, ctx, value, frame| {
            frame.with_info(|info| f(ctx, value, &TypedRegAccessInfo::trusted(info)))
        })
    }

    /// [`on_read_complete`](Self::on_read_complete) with access info only.
    pub fn on_read_complete_info<F>(&self, f: F) -> &Self
    where
        F: for<'i> Fn(&mut Ctx, Info<'i, RANK>) + 'static,
    {
        self.event_callback::<F, (), _, _>(true, "on_read_complete", f, |f, ctx, _, info| f(ctx, info), |f, ctx, _, frame| {
            frame.with_info(|info| f(ctx, &TypedRegAccessInfo::trusted(info)))
        })
        .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_read_complete_info`](Self::on_read_complete_info).
    pub fn try_on_read_complete_info<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: for<'i> Fn(&mut Ctx, Info<'i, RANK>) -> Result<(), Error> + 'static,
    {
        self.event_callback::<F, Result<(), Error>, _, _>(true, "on_read_complete", f, |f, ctx, _, info| f(ctx, info), |f, ctx, _, frame| {
            frame.with_info(|info| f(ctx, &TypedRegAccessInfo::trusted(info)))
        })
    }

    /// [`on_read_complete`](Self::on_read_complete) with the returned value only.
    pub fn on_read_complete_value<F>(&self, f: F) -> &Self
    where
        F: Fn(&mut Ctx, T) + 'static,
    {
        self.event_callback::<F, (), _, _>(true, "on_read_complete", f, |f, ctx, value, _| f(ctx, value), |f, ctx, value, _| f(ctx, value))
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_read_complete_value`](Self::on_read_complete_value).
    pub fn try_on_read_complete_value<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: Fn(&mut Ctx, T) -> Result<(), Error> + 'static,
    {
        self.event_callback::<F, Result<(), Error>, _, _>(true, "on_read_complete", f, |f, ctx, value, _| f(ctx, value), |f, ctx, value, _| f(ctx, value))
    }

    // ---- on_write ----

    /// Runs after the write was stored. Receives the value stored before the
    /// write and the typed access info.
    pub fn on_write<F>(&self, f: F) -> &Self
    where
        F: for<'i> Fn(&mut Ctx, T, Info<'i, RANK>) + 'static,
    {
        self.event_callback::<F, (), _, _>(false, "on_write", f, |f, ctx, value, info| f(ctx, value, info), |f, ctx, value, frame| {
            frame.with_info(|info| f(ctx, value, &TypedRegAccessInfo::trusted(info)))
        })
        .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_write`](Self::on_write). A failure is logged.
    pub fn try_on_write<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: for<'i> Fn(&mut Ctx, T, Info<'i, RANK>) -> Result<(), Error> + 'static,
    {
        self.event_callback::<F, Result<(), Error>, _, _>(false, "on_write", f, |f, ctx, value, info| f(ctx, value, info), |f, ctx, value, frame| {
            frame.with_info(|info| f(ctx, value, &TypedRegAccessInfo::trusted(info)))
        })
    }

    /// [`on_write`](Self::on_write) with access info only.
    pub fn on_write_info<F>(&self, f: F) -> &Self
    where
        F: for<'i> Fn(&mut Ctx, Info<'i, RANK>) + 'static,
    {
        self.event_callback::<F, (), _, _>(false, "on_write", f, |f, ctx, _, info| f(ctx, info), |f, ctx, _, frame| {
            frame.with_info(|info| f(ctx, &TypedRegAccessInfo::trusted(info)))
        })
        .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_write_info`](Self::on_write_info).
    pub fn try_on_write_info<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: for<'i> Fn(&mut Ctx, Info<'i, RANK>) -> Result<(), Error> + 'static,
    {
        self.event_callback::<F, Result<(), Error>, _, _>(false, "on_write", f, |f, ctx, _, info| f(ctx, info), |f, ctx, _, frame| {
            frame.with_info(|info| f(ctx, &TypedRegAccessInfo::trusted(info)))
        })
    }

    /// [`on_write`](Self::on_write) with the value stored before the write only.
    pub fn on_write_value<F>(&self, f: F) -> &Self
    where
        F: Fn(&mut Ctx, T) + 'static,
    {
        self.event_callback::<F, (), _, _>(false, "on_write", f, |f, ctx, value, _| f(ctx, value), |f, ctx, value, _| f(ctx, value))
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible [`on_write_value`](Self::on_write_value).
    pub fn try_on_write_value<F>(&self, f: F) -> Result<&Self, Error>
    where
        F: Fn(&mut Ctx, T) -> Result<(), Error> + 'static,
    {
        self.event_callback::<F, Result<(), Error>, _, _>(false, "on_write", f, |f, ctx, value, _| f(ctx, value), |f, ctx, value, _| f(ctx, value))
    }

    fn event_callback<F, R, A, B>(
        &self,
        read_complete: bool,
        what: &'static str,
        f: F,
        via_info: A,
        via_frame: B,
    ) -> Result<&Self, Error>
    where
        F: 'static,
        R: EventOutcome,
        A: 'static + for<'i> Fn(&F, &mut Ctx, T, Info<'i, RANK>) -> R,
        B: 'static + for<'f> Fn(&F, &mut Ctx, T, Frame<'f>) -> R,
    {
        let core = self.live()?;
        let node = self.entity_in(&core)?;
        core.mutable_bindings()?;
        let taken = if read_complete {
            node.has_on_read_complete()
        } else {
            node.has_on_write()
        };
        if taken {
            return Err(already_registered(&node.name, what));
        }
        // SAFETY: dispatch has not started, so no callback reference is live.
        unsafe {
            if let Some(wide) = &node.wide {
                let callback = make_wide_event_callback::<T, Ctx, RANK, F, A, R>(f, via_info);
                if read_complete {
                    (*wide.get()).on_read_complete = Some(callback);
                } else {
                    (*wide.get()).on_write = Some(callback);
                }
            } else {
                let callback = make_event_callback::<T, Ctx, RANK, F, A, B, R>(f, via_info, via_frame);
                if read_complete {
                    (*node.callbacks.get()).on_read_complete = Some(callback);
                } else {
                    (*node.callbacks.get()).on_write = Some(callback);
                }
            }
        }
        Ok(self)
    }

    // ---- custom behavior ----

    /// Replaces the behavior of a 64-bit or narrower register with user functions.
    ///
    /// `write(current, value, mask)` returns the new storage. `read(stored, mask)`
    /// returns the value read and may change `stored`, e.g. to clear it.
    pub fn custom_behavior<W, R>(&self, write: W, read: R) -> Result<&Self, Error>
    where
        W: Fn(&mut Ctx, RegData, RegData, RegData) -> RegData + 'static,
        R: Fn(&mut Ctx, &mut RegData, RegData) -> RegData + 'static,
    {
        self.check_custom(false)?;
        let core = self.live()?;
        let node = self.entity_in(&core)?;
        // SAFETY: dispatch has not started and custom behavior is not already installed.
        unsafe {
            (*node.callbacks.get()).custom = Some(Box::new(CustomBehavior {
                write: ScalarWriteBehavior::new(write, custom_write::<Ctx, W>),
                read: ScalarReadBehavior::new(read, custom_read::<Ctx, R>),
            }));
        }
        Ok(self)
    }

    /// [`custom_behavior`](Self::custom_behavior) for a wide register.
    pub fn custom_wide_behavior<W, R>(&self, write: W, read: R) -> Result<&Self, Error>
    where
        W: Fn(&mut Ctx, &WideRegData, &WideRegData, &WideRegData) -> WideRegData + 'static,
        R: Fn(&mut Ctx, &mut WideRegData, &WideRegData) -> WideRegData + 'static,
    {
        self.check_custom(true)?;
        let core = self.live()?;
        let node = self.entity_in(&core)?;
        // SAFETY: dispatch has not started and custom behavior is not already installed.
        unsafe {
            (*node.wide.as_deref().expect("wide storage").get()).custom = Some(Box::new(WideCustomBehavior {
                write: WideWriteBehavior::new(write, wide_custom_write::<Ctx, W>),
                read: WideReadBehavior::new(read, wide_custom_read::<Ctx, R>),
            }));
        }
        Ok(self)
    }

    fn check_custom(&self, wide: bool) -> Result<(), Error> {
        let core = self.live()?;
        let node = self.entity_in(&core)?;
        core.mutable_bindings()?;
        if (<T::Raw as RegisterRaw>::BITS > 64) != wide {
            return Err(Error::configuration("custom behavior width does not match the register"));
        }
        if node.custom().is_some() || node.wide().is_some_and(|node| node.custom.is_some()) {
            return Err(already_registered(&node.name, "custom behavior"));
        }
        Ok(())
    }
}
