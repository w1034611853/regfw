//! Formula address decoder (C++ `src/internal/formula_decoder.hpp`, `src/layout/formula.cpp`).
//!
//! Every layout dispatches through this decoder. It holds base-sorted entity
//! views; each view shares one immutable per-word lookup table with every view
//! of the same geometry, so repeated instances (VF banks) decode through a
//! single table.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use crate::entity::{EntityState, NodePtr};
use crate::map_core::{IdentityWindow, MapCore};
use crate::types::*;

/// Sentinel for "no scope", "no identity family", "no mount".
pub(crate) const NONE: u32 = u32::MAX;
pub(crate) const MAX_REDIRECT_TARGETS: u64 = 64;
const MIN_VIEW_KEYS: usize = 64;
const MAX_TABLE_ELEMENTS: u32 = 16384;
const EMPTY_KEY: u64 = u64::MAX;

/// How an access reaches a register once the layout is finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Path {
    Generic,
    Scalar,
    Mapped,
}

/// Borrows an entity. Every node the engine holds belongs to the map that
/// outlives all engine state referencing it.
#[inline(always)]
pub(crate) fn entity<'a>(node: NodePtr) -> &'a EntityState {
    // SAFETY: `NodePtr` values are owned by a live `MapCore` arena.
    unsafe { &*node }
}

// ---------------------------------------------------------------------------
// Declaration shapes
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecodeKind {
    Scalar,
    Dense,
    Monotone,
    Table,
}

pub(crate) struct ElementRecord {
    pub offset: u64,
    pub linear: u32,
}

/// Reverse decoding of one register declaration shape. One instance is shared
/// by every mount of that shape.
#[derive(Clone)]
pub(crate) struct FormulaArraySpec {
    pub count: u32,
    pub occupied: u32,
    pub rank: u8,
    pub kind: DecodeKind,
    /// Axes in declaration order; this is what `RegElementIndex` exposes.
    strides_decl: [u64; MAX_REG_DIMS],
    extents_decl: [u32; MAX_REG_DIMS],
    /// Offset-sorted records of a non-monotone shape.
    pub sparse: Rc<[ElementRecord]>,
    /// Bounding span from element 0.
    pub span: u64,
}

impl FormulaArraySpec {
    /// Classifies the shape of one register. A non-monotone shape gets an
    /// offset-sorted record table of at most `MAX_TABLE_ELEMENTS` elements.
    pub(crate) fn of_entity(node: &EntityState) -> Result<Self, Error> {
        let occupied = node.occupied() as u32;
        let rank = node.rank as usize;
        let count = node.element_count();
        let (strides, dims) = (&node.layout.strides, &node.dims);
        let mut axes = [0; MAX_REG_DIMS];
        for (d, axis) in axes.iter_mut().enumerate().take(rank) {
            *axis = d;
        }
        for d in 1..rank {
            let mut j = d;
            while j > 0 && strides[axes[j]] < strides[axes[j - 1]] {
                axes.swap(j, j - 1);
                j -= 1;
            }
        }
        // Monotone: every wider axis strides past the span of the narrower ones.
        let mut monotone = true;
        let mut monotone_span = occupied as u64;
        for &k in &axes[..rank] {
            if dims[k] == 1 {
                continue;
            }
            let stride = strides[k];
            if stride < monotone_span || stride > (u64::MAX - monotone_span) / (dims[k] as u64 - 1) {
                monotone = false;
                break;
            }
            monotone_span = (dims[k] as u64 - 1) * stride + monotone_span;
        }
        // Declaration order matches physical order: row-major arithmetic applies.
        let mut linear_order = true;
        let mut previous = usize::MAX;
        for &k in &axes[..rank] {
            if dims[k] != 1 {
                if k >= previous {
                    linear_order = false;
                    break;
                }
                previous = k;
            }
        }
        let mut spec = Self::empty(count, occupied, rank as u8);
        for axis in 0..rank {
            spec.strides_decl[axis] = strides[axis];
            spec.extents_decl[axis] = dims[axis];
        }
        let dense = monotone && linear_order && rank == 1 && strides[0] == occupied as u64;
        if count == 1 {
            spec.span = occupied as u64;
        } else if dense {
            spec.kind = DecodeKind::Dense;
            spec.span = count as u64 * occupied as u64;
        } else if monotone {
            spec.kind = DecodeKind::Monotone;
            spec.span = monotone_span;
        } else {
            if count > MAX_TABLE_ELEMENTS {
                return Err(Error::configuration(format!(
                    "{}: non-monotone register shape needs a record table larger than {MAX_TABLE_ELEMENTS} elements",
                    node.name
                )));
            }
            let local = &node.layout.local_addresses;
            let origin = local[0];
            let records = (0..count as usize)
                .map(|k| ElementRecord {
                    offset: local[k] - origin,
                    linear: k as u32,
                })
                .collect();
            spec = Self::table(count, occupied, records)?;
        }
        Ok(spec)
    }

    /// A shape without geometry yet.
    pub(crate) fn empty(count: u32, occupied: u32, rank: u8) -> Self {
        Self {
            count,
            occupied,
            rank,
            kind: DecodeKind::Scalar,
            strides_decl: [0; MAX_REG_DIMS],
            extents_decl: [0; MAX_REG_DIMS],
            sparse: Rc::from(Vec::new()),
            span: 0,
        }
    }

    /// Rank-1 slice whose consecutive elements are `stride` bytes apart.
    pub(crate) fn affine(count: u32, occupied: u32, stride: u64) -> Self {
        let dense = stride == occupied as u64;
        let mut spec = Self::empty(count, occupied, 1);
        spec.strides_decl[0] = stride;
        spec.extents_decl[0] = count;
        spec.kind = if dense { DecodeKind::Dense } else { DecodeKind::Monotone };
        spec.span = if dense {
            count as u64 * occupied as u64
        } else {
            (count as u64 - 1) * stride + occupied as u64
        };
        spec
    }

    /// Sorted record table of an irregular slice. Two elements may not share
    /// bytes: such a lattice cannot be decoded.
    pub(crate) fn table(count: u32, occupied: u32, mut records: Vec<ElementRecord>) -> Result<Self, Error> {
        records.sort_by_key(|record| (record.offset, record.linear));
        if records.windows(2).any(|pair| pair[1].offset - pair[0].offset < occupied as u64) {
            return Err(Error::configuration(
                "one declaration maps elements onto the same bytes",
            ));
        }
        let mut spec = Self::empty(count, occupied, 0);
        spec.span = records.last().map_or(0, |record| record.offset) + occupied as u64;
        spec.sparse = Rc::from(records);
        spec.kind = DecodeKind::Table;
        Ok(spec)
    }

    fn same_shape(&self, other: &Self) -> bool {
        self.count == other.count
            && self.occupied == other.occupied
            && self.kind == other.kind
            && self.rank == other.rank
            && self.span == other.span
            && self.strides_decl == other.strides_decl
            && self.extents_decl == other.extents_decl
            && self.sparse.len() == other.sparse.len()
            && self
                .sparse
                .iter()
                .zip(other.sparse.iter())
                .all(|(a, b)| a.offset == b.offset && a.linear == b.linear)
    }

    /// `(linear element, mount-relative byte offset)` of every element.
    pub(crate) fn elements(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        let table = self.kind == DecodeKind::Table;
        (0..self.count).map(move |slot| {
            if table {
                let record = &self.sparse[slot as usize];
                (record.linear, record.offset)
            } else {
                let offset = match self.kind {
                    DecodeKind::Scalar => 0,
                    DecodeKind::Dense => slot as u64 * self.strides_decl[0],
                    _ => {
                        let (mut offset, mut rest) = (0, slot);
                        for d in (0..self.rank as usize).rev() {
                            offset += (rest % self.extents_decl[d]) as u64 * self.strides_decl[d];
                            rest /= self.extents_decl[d];
                        }
                        offset
                    }
                };
                (slot, offset)
            }
        })
    }

}

/// Index of `spec` in `arrays`, adding it when the shape is new.
pub(crate) fn intern_array(spec: FormulaArraySpec, arrays: &mut Vec<FormulaArraySpec>) -> u32 {
    match arrays.iter().position(|other| other.same_shape(&spec)) {
        Some(index) => index as u32,
        None => {
            arrays.push(spec);
            (arrays.len() - 1) as u32
        }
    }
}

// ---------------------------------------------------------------------------
// Shared per-word layout
// ---------------------------------------------------------------------------

/// One decoded 4-byte word of an entity view.
#[derive(Clone, Copy)]
pub(crate) struct PreparedAccessInfo {
    /// Mount ordinal inside the view; `NONE` for a hole.
    pub ordinal: u32,
    pub linear: u32,
    /// First byte of the word inside the element.
    pub byte: u32,
    /// Bytes from this word to the end of the element.
    pub available: u32,
}

impl Default for PreparedAccessInfo {
    fn default() -> Self {
        Self {
            ordinal: NONE,
            linear: 0,
            byte: 0,
            available: 0,
        }
    }
}

#[inline(always)]
fn hash_word(key: u64) -> u64 {
    (key >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// One slot of the open-addressed table of a sparse layout. Key and record
/// travel together, so a probe loads one cache line.
#[derive(Clone, Copy)]
struct SparseSlot {
    key: u64,
    access: PreparedAccessInfo,
}

/// Per-word lookup of one entity geometry: direct indexing for compact spans,
/// an open-addressed table for sparse ones. Built once, never on the MMIO path.
pub(crate) struct EntityLayout {
    dense: Box<[PreparedAccessInfo]>,
    dense_base: u64,
    sparse: Box<[SparseSlot]>,
    pub key_count: usize,
}

impl EntityLayout {
    fn build(words: Vec<(u64, PreparedAccessInfo)>) -> Self {
        let key_count = words.len();
        let (first, last) = (
            words.first().map_or(0, |word| word.0),
            words.last().map_or(0, |word| word.0),
        );
        let slots = ((last - first) >> 2) + 1;
        // Direct indexing costs 16 bytes per 4-byte address: only worth it
        // when the span is at least half full.
        if key_count > 0 && slots / 2 + slots % 2 <= key_count as u64 {
            let mut dense = vec![PreparedAccessInfo::default(); slots as usize];
            for (key, access) in words {
                dense[((key - first) >> 2) as usize] = access;
            }
            return Self {
                dense: dense.into(),
                dense_base: first,
                sparse: Vec::new().into(),
                key_count,
            };
        }
        let capacity = (key_count * 2).max(1).next_power_of_two();
        let empty = SparseSlot {
            key: EMPTY_KEY,
            access: PreparedAccessInfo::default(),
        };
        let mut sparse = vec![empty; capacity];
        let mask = capacity - 1;
        for (key, access) in words {
            let mut index = hash_word(key) as usize & mask;
            while sparse[index].key != EMPTY_KEY {
                index = (index + 1) & mask;
            }
            sparse[index] = SparseSlot { key, access };
        }
        Self {
            dense: Vec::new().into(),
            dense_base: 0,
            sparse: sparse.into(),
            key_count,
        }
    }

    #[inline(always)]
    pub(crate) fn find(&self, key: u64) -> Option<&PreparedAccessInfo> {
        if !self.dense.is_empty() {
            let access = self.dense.get((key.wrapping_sub(self.dense_base) >> 2) as usize)?;
            return (access.ordinal != NONE).then_some(access);
        }
        let mask = self.sparse.len() - 1;
        let mut index = hash_word(key) as usize & mask;
        loop {
            let slot = &self.sparse[index];
            match slot.key {
                EMPTY_KEY => return None,
                stored if stored == key => return Some(&slot.access),
                _ => index = (index + 1) & mask,
            }
        }
    }

}

/// Layout inspection for diagnostics. Nothing here runs on the MMIO path.
impl EntityLayout {
    /// Every mapped word, as a view-relative byte offset (diagnostics only).
    pub(crate) fn keys(&self) -> Vec<u64> {
        if !self.dense.is_empty() {
            let base = self.dense_base;
            return self
                .dense
                .iter()
                .enumerate()
                .filter(|(_, access)| access.ordinal != NONE)
                .map(|(i, _)| base + (i as u64) * 4)
                .collect();
        }
        self.sparse.iter().map(|slot| slot.key).filter(|&key| key != EMPTY_KEY).collect()
    }
}

// ---------------------------------------------------------------------------
// Decoder tables
// ---------------------------------------------------------------------------

pub(crate) struct Scope {
    pub parent: u32,
    pub base: u64,
    pub size: u64,
    pub priority: i32,
    /// Priority of the nearest view in the chain that states one.
    pub outer_priority: i32,
    pub instance: Option<u32>,
    /// Effective down the view chain; its instance is the view's own.
    pub route: AccessRoute,
    /// Effective down the view chain.
    pub policy: AliasAccessPolicy,
    /// Effective pre-access chain of this view, into `MapCore::pre_chains`.
    pub pre_access: Option<u32>,
    /// Identity family of this view, or `NONE`.
    pub identity: u32,
    /// Keeps a small view apart when its identities redirect to other banks.
    pub preserve_identity_view: bool,
    pub name: Rc<str>,
}

#[derive(Clone, Copy)]
pub(crate) struct Mount {
    pub base: u64,
    pub end: u64,
    pub binding: u32,
    pub scope: u32,
    pub array: u32,
}

/// Node traits snapshotted at finish: the hot path must not chase the node
/// pointer just to select an execution path.
pub(crate) struct Binding {
    pub node: NodePtr,
    pub canonical_base: u64,
    /// First element of the mount inside the register.
    pub linear: u32,
    /// Native access size the register serves on the fast path: 1, 2 or 4.
    pub fast_size: u8,
    /// Fast path directions: bit 0 read, bit 1 write.
    pub fast_directions: u8,
    pub has_derivations: bool,
    pub single_index: bool,
    pub single_metadata_only: bool,
}

impl Binding {
    pub(crate) const fn new(node: NodePtr, canonical_base: u64, linear: u32) -> Self {
        Self {
            node,
            canonical_base,
            linear,
            fast_size: 0,
            fast_directions: 0,
            has_derivations: false,
            single_index: false,
            single_metadata_only: false,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Reserve {
    pub base: u64,
    pub end: u64,
    pub scope: u32,
}

/// Everything bound once per mount. The engine reads only this during an access.
pub(crate) struct MountContext {
    pub mount: u32,
    pub binding: u32,
    pub node: NodePtr,
    /// Canonical base of the binding.
    pub target: u64,
    pub mount_base: u64,
    pub linear: u32,
    pub scope: u32,
    pub route: AccessRoute,
    pub policy: AliasAccessPolicy,
    pub instance: Option<u32>,
    pub view_name: Rc<str>,
    pub used: bool,
    pub pre_access: Option<u32>,
    /// Index into `MapCore::identities`, or `NONE`.
    pub identity: u32,
    pub priority: i32,
    pub read_path: Path,
    pub write_path: Path,
    pub fast_size: u8,
    /// Identity window: the instance this mount serves and its offset inside.
    pub request_id: u32,
    pub mount_inner: u64,
}

impl MountContext {
    #[inline(always)]
    pub(crate) fn entity(&self) -> &EntityState {
        entity(self.node)
    }
}

pub(crate) struct EntityView {
    pub base: u64,
    pub end: u64,
    pub scope: u32,
    /// Mount ordinal → per-instance binding.
    pub prepared: Vec<MountContext>,
    pub layout: Rc<EntityLayout>,
    /// RedirectBank target view per resolved identity.
    pub identity_targets: Vec<Option<u32>>,
    reserve_begin: usize,
    reserve_count: usize,
}

/// Selected register element of a decoded access.
#[derive(Clone, Copy)]
pub(crate) struct Entry {
    pub node: NodePtr,
    pub linear: u32,
    /// First byte of the accessed word inside the element.
    pub byte_offset: u32,
}

/// One decoded access before policy and identity resolution.
#[derive(Clone, Copy)]
pub(crate) struct AliasEntry {
    /// Scope of the mount that won the address.
    pub scope: u32,
    /// Canonical address of the accessed word.
    pub target: u64,
    /// Bytes from this word to the end of the element inside one mount.
    pub available: u64,
    pub entry: Entry,
    pub identity: Option<u32>,
    pub priority: i32,
    pub pre_access: Option<u32>,
    pub route: AccessRoute,
    pub policy: AliasAccessPolicy,
    pub instance: Option<u32>,
    pub used: bool,
}

impl AliasEntry {
    /// An address that no view maps: the entry points at the address itself.
    pub(crate) fn hole(address: u64) -> Self {
        Self {
            scope: NONE,
            target: address,
            available: 0,
            entry: Entry {
                node: std::ptr::null_mut(),
                linear: 0,
                byte_offset: 0,
            },
            identity: None,
            priority: 0,
            pre_access: None,
            route: AccessRoute::DIRECT,
            policy: AliasAccessPolicy::READ_WRITE,
            instance: None,
            used: false,
        }
    }

    /// True when no view maps the address.
    pub(crate) fn is_hole(&self) -> bool {
        self.entry.node.is_null()
    }
}

/// A word decoded into one view. Two references fit a pair of registers, so a
/// decoded word travels without a copy through the stack.
#[derive(Clone, Copy)]
pub(crate) struct PreparedHit<'a> {
    pub view: &'a EntityView,
    pub access: &'a PreparedAccessInfo,
}

impl<'a> PreparedHit<'a> {
    /// Per-instance binding of the mount the word belongs to.
    #[inline(always)]
    pub(crate) fn context(&self) -> &'a MountContext {
        &self.view.prepared[self.access.ordinal as usize]
    }

    /// Canonical address of a bus address inside this mount.
    #[inline(always)]
    pub(crate) fn canonical(&self, bus_address: u64) -> u64 {
        self.context().target.wrapping_add(bus_address.wrapping_sub(self.context().mount_base))
    }

    /// The same word in the view of identity `id`. `identity_targets` must be
    /// complete for the view.
    #[inline(always)]
    pub(crate) fn redirected(&self, views: &'a [EntityView], id: u32) -> PreparedHit<'a> {
        PreparedHit {
            view: &views[self.view.identity_targets[id as usize].unwrap() as usize],
            access: self.access,
        }
    }
}

struct ViewMeta {
    end: u64,
    prefix_max_end: u64,
    isolated: bool,
}

pub(crate) struct FormulaDecoder {
    pub scopes: Vec<Scope>,
    /// Base-sorted.
    mounts: Vec<Mount>,
    bindings: Vec<Binding>,
    arrays: Vec<FormulaArraySpec>,
    /// Base-sorted. A reserve hides register bytes of equal or lower rank.
    reserves: Vec<Reserve>,
    /// Sorted by `(base, scope)`.
    views: Vec<EntityView>,
    view_bases: Box<[u64]>,
    view_metas: Box<[ViewMeta]>,
    /// Per view, indices into `reserves`.
    view_reserves: Box<[u32]>,
}

/// Which overlaps a layout accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rules {
    /// A layout installed with `apply_layout`: a higher priority shadows a
    /// lower one, equal priorities may map the same bytes twice.
    Dynamic,
    /// A layout declared next to its registers, as `reg_device!` installs it.
    /// Registers never shadow one another, and a reserve of any priority is
    /// accepted.
    Declared,
}

impl FormulaDecoder {
    /// Validates the layout and builds the decode tables. Mounts need not be
    /// sorted; equal bases keep their order.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install(
        scopes: Vec<Scope>,
        mut mounts: Vec<Mount>,
        bindings: Vec<Binding>,
        arrays: Vec<FormulaArraySpec>,
        mut reserves: Vec<Reserve>,
        identity_base: usize,
        implicit_root: bool,
        rules: Rules,
    ) -> Result<(Self, Vec<LayoutWarning>), Error> {
        let overflow = || Error::configuration("formula layout: view range overflow");
        for scope in &scopes {
            scope.base.checked_add(scope.size).ok_or_else(overflow)?;
        }
        // A stable sort keeps equal bases in scope order, so the same bundle
        // produces matching mount ordinals under every mount base.
        mounts.sort_by_key(|mount| mount.base);
        reserves.sort_by_key(|reserve| reserve.base);
        let mut decoder = Self {
            scopes,
            mounts,
            bindings,
            arrays,
            reserves,
            views: Vec::new(),
            view_bases: Vec::new().into(),
            view_metas: Vec::new().into(),
            view_reserves: Vec::new().into(),
        };
        let warnings = decoder.validate(rules)?;
        decoder.finish_tables(identity_base, implicit_root)?;
        Ok((decoder, warnings))
    }

    /// Mounts may overlap only where they expose identical register bytes; a
    /// higher rank hides a lower one and a reserve is terminal. Sweeps the
    /// element intervals once, O(N log N) for N intervals, where the legacy
    /// validator compared every pair of mounts. A declared layout follows the
    /// stricter [`Rules::Declared`].
    fn validate(&self, rules: Rules) -> Result<Vec<LayoutWarning>, Error> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Kind {
            Register { mount: u32, binding: u32, linear: u32 },
            Reserve,
        }
        struct Span {
            start: u64,
            end: u64,
            scope: u32,
            kind: Kind,
        }
        let mut spans: Vec<Span> = self
            .reserves
            .iter()
            .map(|reserve| Span {
                start: reserve.base,
                end: reserve.end,
                scope: reserve.scope,
                kind: Kind::Reserve,
            })
            .collect();
        for (index, mount) in self.mounts.iter().enumerate() {
            let array = &self.arrays[mount.array as usize];
            for (linear, offset) in array.elements() {
                let start = mount.base + offset;
                spans.push(Span {
                    start,
                    end: start + array.occupied as u64,
                    scope: mount.scope,
                    kind: Kind::Register {
                        mount: index as u32,
                        binding: mount.binding,
                        linear,
                    },
                });
            }
        }
        // Stable: equal starts keep mount order, which decides which side of
        // a conflict is named first.
        spans.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));

        let mut warnings = Vec::new();
        // Pairs already reported: `(low mount, high mount)` and `(node, reserve scope)`.
        let (mut reported, mut reported_reserves) = (Vec::<(u32, u32)>::new(), Vec::<(u32, u32)>::new());
        let (mut registers, mut reserves): (Vec<(usize, u32, u32, u32)>, Vec<(usize, u32)>) = (Vec::new(), Vec::new());
        // Overlapping mount pairs of a declared layout: `(low, high)`, the
        // first byte they map differently and whether their priorities tie.
        let mut overlaps: Vec<(u32, u32, Option<u64>, bool)> = Vec::new();
        let mut overlap_of: HashMap<(u32, u32), usize> = HashMap::new();
        let mut active: Vec<usize> = Vec::new();
        let mut next = 0;
        while next < spans.len() || !active.is_empty() {
            // Between two event points the set of covering spans is constant.
            let point = if active.is_empty() {
                spans[next].start
            } else {
                let started = spans.get(next).map_or(u64::MAX, |span| span.start);
                let ended = active.iter().map(|&k| spans[k].end).min().unwrap_or(u64::MAX);
                started.min(ended)
            };
            active.retain(|&k| spans[k].end > point);
            while spans.get(next).is_some_and(|span| span.start == point) {
                active.push(next);
                next += 1;
            }
            registers.clear();
            reserves.clear();
            for &k in &active {
                match spans[k].kind {
                    Kind::Register { mount, binding, linear } => registers.push((k, mount, binding, linear)),
                    Kind::Reserve => reserves.push((k, spans[k].scope)),
                }
            }
            if registers.len() + reserves.len() < 2 {
                continue;
            }
            let rank = |a: usize, b: usize| self.compare(spans[a].scope, spans[b].scope);
            let name_of = |k: usize| &self.scopes[spans[k].scope as usize].name;
            if rules == Rules::Declared {
                // Every pair of mounts that share a byte, in mount order.
                // A reserve only warns, whatever its priority.
                for (position, first) in registers.iter().copied().enumerate() {
                    for second in registers[position + 1..].iter().copied() {
                        if first.1 == second.1 {
                            continue;
                        }
                        let (a, b) = if first.1 <= second.1 { (first, second) } else { (second, first) };
                        let index = *overlap_of.entry((a.1, b.1)).or_insert_with(|| {
                            overlaps.push((a.1, b.1, None, false));
                            overlaps.len() - 1
                        });
                        let different = a.2 != b.2 || a.3 != b.3 || spans[a.0].start != spans[b.0].start;
                        if different && overlaps[index].2.is_none() {
                            overlaps[index].2 = Some(point);
                        }
                        overlaps[index].3 |= rank(a.0, b.0) == Ordering::Equal;
                    }
                }
                for &(reserve, reserve_scope) in &reserves {
                    for &(register, _, binding, _) in &registers {
                        if rank(reserve, register) != Ordering::Greater {
                            continue;
                        }
                        let node = entity(self.bindings[binding as usize].node);
                        let key = (node.id, reserve_scope);
                        if reported_reserves.contains(&key) {
                            continue;
                        }
                        reported_reserves.push(key);
                        warnings.push(LayoutWarning {
                            code: "REGFW_ENTITY_SHADOWED",
                            subject: node.name.clone(),
                            message: "register bytes are shadowed by a reserved view".to_owned(),
                        });
                    }
                }
                continue;
            }
            let top_reserve = reserves.iter().map(|&(k, _)| k).max_by(|&a, &b| rank(a, b));
            let top_register = registers.iter().map(|&(k, ..)| k).max_by(|&a, &b| rank(a, b));
            // A reserve is terminal: equal rank is a conflict, whatever else
            // covers the same bytes and whichever view shadows the register.
            for &(reserve, _) in &reserves {
                for &(register, ..) in &registers {
                    if rank(reserve, register) == Ordering::Equal {
                        return Err(Error::configuration(format!(
                            "same-priority entity/reserved mapping conflict:\n  {}\n  {}",
                            name_of(reserve),
                            name_of(register)
                        )));
                    }
                }
            }
            // One warning per shadowed node and reserve.
            for &(reserve, reserve_scope) in &reserves {
                for &(register, _, binding, _) in &registers {
                    if rank(reserve, register) != Ordering::Greater {
                        continue;
                    }
                    let node = entity(self.bindings[binding as usize].node);
                    let key = (node.id, reserve_scope);
                    if reported_reserves.contains(&key) {
                        continue;
                    }
                    reported_reserves.push(key);
                    warnings.push(LayoutWarning {
                        code: "REGFW_ENTITY_SHADOWED",
                        subject: node.name.clone(),
                        message: "register bytes are shadowed by a reserved view".to_owned(),
                    });
                }
            }
            let Some(top) = top_register else { continue };
            // A higher reserve hides every conflict below it.
            if top_reserve.is_some_and(|reserve| rank(reserve, top) == Ordering::Greater) {
                continue;
            }
            let is_top = |r: &(usize, u32, u32, u32)| rank(r.0, top) == Ordering::Equal;
            let same_bytes = |a: (usize, u32, u32, u32), b: (usize, u32, u32, u32)| {
                a.2 == b.2 && a.3 == b.3 && spans[a.0].start == spans[b.0].start
            };
            // Equal-rank mounts may share a word only when they expose the
            // same register bytes: a view mapped twice agrees with itself.
            let first = registers.iter().find(|r| is_top(r)).copied().expect("the top span is a register");
            if let Some(other) = registers.iter().copied().filter(|r| is_top(r)).find(|r| !same_bytes(first, *r)) {
                return Err(Error::configuration(format!(
                    "same-priority register address conflict:\n  {}\n  {}\n  address={}",
                    name_of(first.0),
                    name_of(other.0),
                    point
                )));
            }
            for lower in registers.iter().copied().filter(|r| !is_top(r)) {
                for winner in registers.iter().copied().filter(|r| is_top(r)) {
                    if same_bytes(lower, winner) || reported.contains(&(lower.1, winner.1)) {
                        continue;
                    }
                    reported.push((lower.1, winner.1));
                    let low_node = entity(self.bindings[lower.2 as usize].node);
                    let high_node = entity(self.bindings[winner.2 as usize].node);
                    let low = &self.scopes[spans[lower.0].scope as usize];
                    let high = &self.scopes[spans[winner.0].scope as usize];
                    warnings.push(LayoutWarning {
                        code: "REGFW_ENTITY_SHADOWED",
                        subject: low_node.name.clone(),
                        message: format!(
                            "entity {} in {} is shadowed by {} in {} at [0x{point:x}, 0x{:x}); priority paths {} -> {}",
                            low_node.name,
                            low.name,
                            high_node.name,
                            high.name,
                            point + 4,
                            low.priority,
                            high.priority
                        ),
                    });
                }
            }
        }
        if rules == Rules::Declared {
            overlaps.sort_unstable();
            for (a, b, different, same_priority) in overlaps {
                let (first, second) = (
                    &self.scopes[self.mounts[a as usize].scope as usize].name,
                    &self.scopes[self.mounts[b as usize].scope as usize].name,
                );
                if let Some(point) = different {
                    return Err(Error::configuration(format!(
                        "static register address conflict:\n  {first} {point}\n  {second} maps different registers to the same bytes"
                    )));
                }
                if same_priority {
                    return Err(Error::configuration(format!(
                        "same-priority static register address conflict:\n  {first}\n  {second}"
                    )));
                }
            }
        }
        Ok(warnings)
    }

    /// Builds one view per mapping scope and its shared word table. A scope
    /// with too few words to amortize the range probe groups under the nearest
    /// parent that has enough.
    fn finish_tables(&mut self, identity_base: usize, implicit_root: bool) -> Result<(), Error> {
        let mut scope_words = vec![0usize; self.scopes.len()];
        for mount in &self.mounts {
            let array = &self.arrays[mount.array as usize];
            let words = array.count as usize * (array.occupied as usize / 4);
            let mut scope = mount.scope;
            while scope != NONE {
                scope_words[scope as usize] += words;
                scope = self.scopes[scope as usize].parent;
            }
        }
        let mut groups: Vec<(u32, Vec<u32>)> = Vec::new();
        let mut group_of: HashMap<u32, usize> = HashMap::new();
        for (id, mount) in self.mounts.iter().enumerate() {
            let mut group = mount.scope;
            // A small VF keeps its own binding table so a redirected identity
            // selects the matching instance without decoding again.
            loop {
                let scope = &self.scopes[group as usize];
                let descend = scope.parent != NONE
                    && scope_words[group as usize] < MIN_VIEW_KEYS
                    && (!scope.preserve_identity_view
                        || self.scopes[scope.parent as usize].identity == scope.identity);
                if !descend {
                    break;
                }
                group = scope.parent;
            }
            let index = match group_of.get(&group) {
                Some(&index) => index,
                None => {
                    groups.push((group, Vec::new()));
                    let index = groups.len() - 1;
                    group_of.insert(group, index);
                    index
                }
            };
            groups[index].1.push(id as u32);
        }
        // Views of one geometry (the same bundle under other bases) share a table.
        let mut layouts: Vec<Option<Rc<EntityLayout>>> = (0..groups.len()).map(|_| None).collect();
        let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
        for index in 0..groups.len() {
            let hash = self.geometry_hash(&groups[index].1);
            let shared = buckets.get(&hash).and_then(|candidates| {
                candidates
                    .iter()
                    .find(|&&other| self.same_geometry(&groups[other].1, &groups[index].1))
                    .map(|&other| layouts[other].clone())
            });
            match shared {
                Some(layout) => layouts[index] = layout,
                None => {
                    let (layout, shareable) = self.build_layout(&groups[index].1)?;
                    if shareable {
                        buckets.entry(hash).or_default().push(index);
                    }
                    layouts[index] = Some(Rc::new(layout));
                }
            }
        }
        let mut views: Vec<EntityView> = groups
            .iter()
            .zip(layouts)
            .map(|(&(scope, ref mounts), layout)| {
                self.make_view(scope, mounts, layout.expect("every view gets a layout"), identity_base, implicit_root)
            })
            .collect();
        views.sort_by(|a, b| a.base.cmp(&b.base).then(a.scope.cmp(&b.scope)));
        let mut max_end = 0;
        let (mut bases, mut metas, mut reserves) = (Vec::new(), Vec::new(), Vec::new());
        for view in &mut views {
            max_end = max_end.max(view.end);
            bases.push(view.base);
            metas.push(ViewMeta {
                end: view.end,
                prefix_max_end: max_end,
                isolated: false,
            });
            view.reserve_begin = reserves.len();
            reserves.extend(
                self.reserves
                    .iter()
                    .enumerate()
                    .take_while(|(_, reserve)| reserve.base < view.end)
                    .filter(|(_, reserve)| reserve.end > view.base)
                    .map(|(index, _)| index as u32),
            );
            view.reserve_count = reserves.len() - view.reserve_begin;
        }
        for index in 0..metas.len() {
            metas[index].isolated = (index == 0 || metas[index - 1].prefix_max_end <= bases[index])
                && (index + 1 == metas.len() || bases[index + 1] >= metas[index].end);
        }
        self.views = views;
        self.view_bases = bases.into();
        self.view_metas = metas.into();
        self.view_reserves = reserves.into();
        Ok(())
    }

    /// Binds every mount of one view. The interval covers mounted registers
    /// only, not the whole view aperture.
    fn make_view(
        &self,
        scope: u32,
        mounts: &[u32],
        layout: Rc<EntityLayout>,
        identity_base: usize,
        implicit_root: bool,
    ) -> EntityView {
        let base = self.mounts[mounts[0] as usize].base;
        let end = mounts.iter().fold(base, |end, &id| end.max(self.mounts[id as usize].end));
        let prepared = mounts
            .iter()
            .map(|&id| {
                let mount = self.mounts[id as usize];
                let binding = &self.bindings[mount.binding as usize];
                let owner = &self.scopes[mount.scope as usize];
                MountContext {
                    mount: id,
                    binding: mount.binding,
                    node: binding.node,
                    target: binding.canonical_base,
                    mount_base: mount.base,
                    linear: binding.linear,
                    scope: mount.scope,
                    route: AccessRoute {
                        kind: owner.route.kind,
                        instance: owner.instance.unwrap_or(owner.route.instance),
                    },
                    policy: owner.policy,
                    instance: if implicit_root {
                        entity(binding.node).instance
                    } else {
                        owner.instance
                    },
                    view_name: owner.name.clone(),
                    used: binding.canonical_base != mount.base,
                    pre_access: owner.pre_access,
                    identity: if owner.identity == NONE {
                        NONE
                    } else {
                        identity_base as u32 + owner.identity
                    },
                    priority: owner.outer_priority,
                    read_path: Path::Generic,
                    write_path: Path::Generic,
                    fast_size: 0,
                    request_id: 0,
                    mount_inner: 0,
                }
            })
            .collect();
        EntityView {
            base,
            end,
            scope,
            prepared,
            layout,
            identity_targets: Vec::new(),
            reserve_begin: 0,
            reserve_count: 0,
        }
    }

    /// Fingerprint of a view's geometry, relative to its first mount.
    fn geometry_hash(&self, mounts: &[u32]) -> u64 {
        let base = self.mounts[mounts[0] as usize].base;
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |value: u64| {
            hash ^= value;
            hash = hash.wrapping_mul(0x100_0000_01b3);
        };
        mix(mounts.len() as u64);
        for &id in mounts {
            let mount = self.mounts[id as usize];
            let binding = &self.bindings[mount.binding as usize];
            let array = &self.arrays[mount.array as usize];
            mix(mount.base - base);
            mix(mount.end - mount.base);
            mix(binding.linear as u64);
            mix(array.count as u64);
            mix(array.occupied as u64);
            mix(array.rank as u64);
            mix(array.span);
            for d in 0..MAX_REG_DIMS {
                mix(array.strides_decl[d]);
                mix(array.extents_decl[d] as u64);
            }
            let node = entity(binding.node);
            mix(node.rank as u64);
            for &dim in &node.dims[..node.rank as usize] {
                mix(dim as u64);
            }
        }
        hash
    }

    /// True when both mount lists place the same shapes at the same offsets,
    /// so one word table serves both views.
    fn same_geometry(&self, a: &[u32], b: &[u32]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let (a_base, b_base) = (self.mounts[a[0] as usize].base, self.mounts[b[0] as usize].base);
        a.iter().zip(b).all(|(&x, &y)| {
            let (x, y) = (self.mounts[x as usize], self.mounts[y as usize]);
            let (xb, yb) = (&self.bindings[x.binding as usize], &self.bindings[y.binding as usize]);
            let (xn, yn) = (entity(xb.node), entity(yb.node));
            x.base - a_base == y.base - b_base
                && x.end - x.base == y.end - y.base
                && xb.linear == yb.linear
                && self.arrays[x.array as usize].same_shape(&self.arrays[y.array as usize])
                && xn.dims[..xn.rank as usize] == yn.dims[..yn.rank as usize]
        })
    }

    /// Lays out every 4-byte word of a view. A word mounted twice keeps the
    /// higher scope; legality was checked by the overlap sweep. The second
    /// result is false when the table is specific to this view's overlaps.
    fn build_layout(&self, mounts: &[u32]) -> Result<(EntityLayout, bool), Error> {
        let base = self.mounts[mounts[0] as usize].base;
        let mut entries: Vec<(u64, PreparedAccessInfo, u32)> = Vec::new();
        for (ordinal, &id) in mounts.iter().enumerate() {
            let mount = self.mounts[id as usize];
            let array = &self.arrays[mount.array as usize];
            let binding = &self.bindings[mount.binding as usize];
            let elements = entity(binding.node).element_count();
            for (linear, offset) in array.elements() {
                if binding.linear as u64 + linear as u64 >= elements as u64 {
                    return Err(Error::configuration("prepared access: invalid array element"));
                }
                let span = array.occupied;
                for byte in (0..array.occupied).step_by(4) {
                    entries.push((
                        mount.base - base + offset + byte as u64,
                        PreparedAccessInfo {
                            ordinal: ordinal as u32,
                            linear,
                            byte,
                            available: span - byte,
                        },
                        mount.scope,
                    ));
                }
            }
        }
        entries.sort_unstable_by_key(|entry| (entry.0, entry.1.ordinal));
        let mut words: Vec<(u64, PreparedAccessInfo)> = Vec::with_capacity(entries.len());
        let mut aliases = false;
        for entry in entries {
            match words.last_mut().filter(|last| last.0 == entry.0) {
                Some(last) => {
                    aliases = true;
                    let previous = self.mounts[mounts[last.1.ordinal as usize] as usize].scope;
                    if self.compare(entry.2, previous) == Ordering::Greater {
                        last.1 = entry.1;
                    }
                }
                None => words.push((entry.0, entry.1)),
            }
        }
        Ok((EntityLayout::build(words), !aliases))
    }

    /// Precomputes where a RedirectBank view lands for each identity, when
    /// every target is an isolated view of the same geometry.
    fn prepare_identity_targets(&mut self, windows: &[IdentityWindow]) {
        for index in 0..self.views.len() {
            let view = &self.views[index];
            let Some(first) = view.prepared.first() else { continue };
            let identity = first.identity;
            if identity == NONE || view.prepared.iter().any(|context| context.identity != identity) {
                continue;
            }
            let window = &windows[identity as usize];
            if window.mode != IdentityRemapMode::RedirectBank
                || window.count as u64 > MAX_REDIRECT_TARGETS
                || window.stride == 0
                || view.base < window.base
            {
                continue;
            }
            let inner = (view.base - window.base) % window.stride;
            let span = view.end - view.base;
            if span > window.stride - inner {
                continue;
            }
            let mut targets = vec![None; window.count as usize];
            for (id, target) in targets.iter_mut().enumerate() {
                let base = window.base + id as u64 * window.stride + inner;
                *target = self.view_bases.binary_search(&base).ok().filter(|&candidate| {
                    let (meta, other) = (&self.view_metas[candidate], &self.views[candidate]);
                    meta.end - base == span
                        && Rc::ptr_eq(&other.layout, &view.layout)
                        && meta.isolated
                        && other.reserve_count == 0
                }).map(|candidate| candidate as u32);
            }
            if targets.iter().any(Option::is_some) {
                self.views[index].identity_targets = targets;
            }
        }
    }

    /// Resolves identity and single-index fast-path eligibility once at
    /// finish: geometry and node traits cannot change afterwards.
    pub(crate) fn prepare_fast_paths(&mut self, core: &MapCore) {
        self.prepare_identity_targets(&core.identities);
        for binding in &mut self.bindings {
            let node = entity(binding.node);
            binding.fast_size = node.fast_size;
            binding.fast_directions = node.fast_directions;
            binding.has_derivations = !node.derivations.is_empty();
            binding.single_index = node.single_index.is_some();
            binding.single_metadata_only =
                binding.single_index && node.single_index.as_ref().is_none_or(|plan| plan.metadata_only);
        }
        // An 8-byte access covers two words. The fast path may serve it where
        // every element of the mount starts 8-aligned and both words are the
        // element's own: a reserve or an overlapping view would end the access
        // before its second word on the generic path.
        let paired: Box<[bool]> = self
            .mounts
            .iter()
            .map(|mount| {
                let binding = &self.bindings[mount.binding as usize];
                binding.fast_size != 8
                    || self.arrays[mount.array as usize].elements().all(|(linear, offset)| {
                        let word = mount.base + offset;
                        let mut entry = AliasEntry::hole(word);
                        word % 8 == 0
                            && self.decode(word, &mut entry).is_some()
                            && entry.entry.node == binding.node
                            && entry.entry.linear == binding.linear + linear
                            && entry.entry.byte_offset == 0
                            && entry.available >= 8
                    })
            })
            .collect();
        // Native access size the fast path may serve from this mount.
        let native = |context: &MountContext| -> u8 {
            let size = self.bindings[context.binding as usize].fast_size;
            if size == 8 && !paired[context.mount as usize] {
                0
            } else {
                size
            }
        };
        let eligible = |context: &MountContext| -> u8 {
            let binding = &self.bindings[context.binding as usize];
            let occupied = self.arrays[self.mounts[context.mount as usize].array as usize].occupied;
            let occupied_ok = match native(context) {
                1 | 2 | 4 => occupied == 4,
                8 => occupied == 8,
                _ => false,
            };
            if !occupied_ok || (binding.has_derivations && (!binding.single_index || binding.single_metadata_only)) {
                return 0;
            }
            binding.fast_directions
        };
        // Plans per mount context, in view and ordinal order.
        let mut plans = Vec::new();
        for view in &self.views {
            for (ordinal, context) in view.prepared.iter().enumerate() {
                let binding = &self.bindings[context.binding as usize];
                let mut scalar = eligible(context);
                let (mut mapped, mut request_id, mut mount_inner) = (0u8, 0u32, 0u64);
                if context.identity != NONE {
                    // A resolver may select any VF on any beat: intersect the
                    // fast directions of every possible winner.
                    scalar = 0;
                    let window = &core.identities[context.identity as usize];
                    if !view.identity_targets.is_empty()
                        && view.identity_targets.len() == window.count as usize
                    {
                        let mount = self.mounts[context.mount as usize];
                        let offset = mount.base.wrapping_sub(window.base);
                        let inner = offset % window.stride;
                        let span = mount.end - mount.base;
                        if inner >= window.region_offset
                            && span <= window.region_size
                            && inner - window.region_offset <= window.region_size - span
                        {
                            request_id = (offset / window.stride) as u32;
                            mount_inner = inner;
                            mapped = 3;
                            for target in &view.identity_targets {
                                match target {
                                    Some(index) => {
                                        // A redirect keeps the access size, so its
                                        // target must hold that native size: then its
                                        // width policy admits the access as well.
                                        // An equal width keeps both directions of the
                                        // target, read and write alike; a mismatched
                                        // one keeps neither.
                                        let target = &self.views[*index as usize].prepared[ordinal];
                                        let same_size =
                                            self.bindings[target.binding as usize].fast_size == binding.fast_size;
                                        mapped &= if same_size { eligible(target) } else { 0 };
                                    }
                                    None => {
                                        mapped = 0;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                } else if binding.has_derivations {
                    mapped = scalar;
                    scalar = 0;
                }
                let policy = u8::from(context.policy.allow_read) | (u8::from(context.policy.allow_write) << 1);
                scalar &= policy;
                let scalar_path = if core.pre_access.is_some() || context.pre_access.is_some() {
                    Path::Mapped
                } else {
                    Path::Scalar
                };
                let path = |direction: u8| {
                    if scalar & direction != 0 {
                        scalar_path
                    } else if mapped & direction != 0 {
                        Path::Mapped
                    } else {
                        Path::Generic
                    }
                };
                plans.push((path(1), path(2), native(context), request_id, mount_inner));
            }
        }
        let mut plans = plans.into_iter();
        for context in self.views.iter_mut().flat_map(|view| view.prepared.iter_mut()) {
            let (read_path, write_path, fast_size, request_id, mount_inner) = plans.next().expect("one plan per mount context");
            context.read_path = read_path;
            context.write_path = write_path;
            context.fast_size = fast_size;
            context.request_id = request_id;
            context.mount_inner = mount_inner;
        }
    }

    #[inline(always)]
    fn in_view<'v>(&self, view: &'v EntityView, word: u64) -> Option<PreparedHit<'v>> {
        let access = view.layout.find(word.wrapping_sub(view.base))?;
        Some(PreparedHit { view, access })
    }

    /// Finds the word among overlapping views; the deeper or higher-priority
    /// scope wins. Isolated views need no search below their own record.
    #[inline(always)]
    fn lookup(&self, word: u64) -> Option<PreparedHit<'_>> {
        if let [single] = &self.views[..] {
            return (word >= single.base && word < single.end)
                .then(|| self.in_view(single, word))
                .flatten();
        }
        let top = self.view_bases.partition_point(|&base| base <= word).checked_sub(1)?;
        let meta = &self.view_metas[top];
        if meta.isolated {
            return (word < meta.end).then(|| self.in_view(&self.views[top], word)).flatten();
        }
        self.best_overlap(word, top)
    }

    /// Winner among the views that may cover `word` and overlap the last one
    /// that starts at or below it.
    #[cold]
    #[inline(never)]
    fn best_overlap(&self, word: u64, top: usize) -> Option<PreparedHit<'_>> {
        let mut hit: Option<PreparedHit<'_>> = None;
        for index in (0..=top).rev() {
            let meta = &self.view_metas[index];
            if meta.prefix_max_end <= word {
                break;
            }
            if word >= meta.end {
                continue;
            }
            if let Some(candidate) = self.in_view(&self.views[index], word) {
                let better = hit.is_none_or(|hit| {
                    self.compare(candidate.context().scope, hit.context().scope) == Ordering::Greater
                });
                if better {
                    hit = Some(candidate);
                }
            }
        }
        hit
    }

    /// Decodes a 4-byte word. A reserve of equal or higher rank than the
    /// winning mount hides the word.
    #[inline(always)]
    pub(crate) fn find(&self, word: u64) -> Option<PreparedHit<'_>> {
        let hit = self.lookup(word)?;
        if hit.view.reserve_count == 0 {
            return Some(hit);
        }
        self.clear_of_reserves(hit, word)
    }

    /// The same word once no reserve of equal or higher rank than its winning
    /// mount covers it.
    #[cold]
    #[inline(never)]
    fn clear_of_reserves<'a>(&'a self, hit: PreparedHit<'a>, word: u64) -> Option<PreparedHit<'a>> {
        let view = hit.view;
        let reserves = &self.view_reserves[view.reserve_begin..view.reserve_begin + view.reserve_count];
        for &index in reserves {
            let reserve = self.reserves[index as usize];
            if word < reserve.base {
                break;
            }
            if word < reserve.end && self.compare(reserve.scope, hit.context().scope) != Ordering::Less {
                return None;
            }
        }
        Some(hit)
    }

    /// Binds a decoded word to its register element. Only this per-request
    /// entry is built per access; everything else was bound at finish.
    pub(crate) fn fill(&self, hit: PreparedHit<'_>, word: u64, out: &mut AliasEntry) {
        self.fill_inner(hit, word, true, out);
    }

    /// Binds a decoded word for an access of `size` bytes. An access of at
    /// most four bytes stays inside its word and skips the successor lookup.
    pub(crate) fn fill_lane(&self, hit: PreparedHit<'_>, word: u64, size: u8, out: &mut AliasEntry) {
        self.fill_inner(hit, word, size > 4, out);
    }

    fn fill_inner(&self, hit: PreparedHit<'_>, word: u64, check_next: bool, out: &mut AliasEntry) {
        let (info, bound) = (hit.access, hit.context());
        out.scope = bound.scope;
        out.target = bound.target.wrapping_add(word.wrapping_sub(bound.mount_base));
        out.used = out.target != word;
        out.available = info.available as u64;
        if check_next && out.available > 4 {
            // A view overlap or reserve can interrupt an otherwise continuous
            // wide register; its last word has no successor to check.
            let last = u64::from(info.byte + 4) >= entity(bound.node).occupied();
            let contiguous = last || self.find(word + 4).is_some_and(|next| {
                next.context().mount == bound.mount
                    && next.access.linear == info.linear
                    && next.access.byte == info.byte + 4
            });
            if !contiguous {
                out.available = 4;
            }
        }
        out.entry = Entry {
            node: bound.node,
            linear: bound.linear + info.linear,
            byte_offset: info.byte,
        };
        out.identity = (bound.identity != NONE).then_some(bound.identity);
        out.priority = bound.priority;
        out.pre_access = bound.pre_access;
        out.route = bound.route;
        out.policy = bound.policy;
        out.instance = bound.instance;
    }

    /// Decodes a byte address into an alias entry.
    pub(crate) fn decode(&self, address: u64, out: &mut AliasEntry) -> Option<PreparedHit<'_>> {
        let word = address & !3;
        let hit = self.find(word)?;
        self.fill(hit, word, out);
        Some(hit)
    }

    /// Legacy scope ordering: deeper scopes win ties, the higher priority wins
    /// at the first divergent view level.
    pub(crate) fn compare(&self, a: u32, b: u32) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        let (mut x, mut y) = ([0u32; 64], [0u32; 64]);
        let (mut nx, mut ny) = (0, 0);
        let mut scope = a;
        while scope != NONE {
            if nx == 64 {
                return Ordering::Equal;
            }
            x[nx] = scope;
            nx += 1;
            scope = self.scopes[scope as usize].parent;
        }
        let mut scope = b;
        while scope != NONE {
            if ny == 64 {
                return Ordering::Equal;
            }
            y[ny] = scope;
            ny += 1;
            scope = self.scopes[scope as usize].parent;
        }
        let mut k = 0;
        while k < nx.min(ny) && x[nx - 1 - k] == y[ny - 1 - k] {
            k += 1;
        }
        if k == nx || k == ny {
            return nx.cmp(&ny);
        }
        // First divergent view level; each priority indexed from its own chain end.
        let xp = self.scopes[x[nx - 1 - k] as usize].priority;
        let yp = self.scopes[y[ny - 1 - k] as usize].priority;
        xp.cmp(&yp)
    }

}

/// Layout inspection for diagnostics. Nothing here runs on the MMIO path.
impl FormulaDecoder {
    /// Every mapped word in ascending address order with its winning context.
    pub(crate) fn words(&self) -> impl Iterator<Item = (u64, PreparedHit<'_>)> + '_ {
        let mut addresses: Vec<u64> = Vec::new();
        for view in &self.views {
            addresses.extend(view.layout.keys().into_iter().map(|key| view.base + key));
        }
        addresses.sort_unstable();
        addresses.dedup();
        addresses.into_iter().filter_map(move |address| self.find(address).map(|hit| (address, hit)))
    }

}

impl FormulaDecoder {
    pub(crate) fn views(&self) -> &[EntityView] {
        &self.views
    }

    /// `(views, distinct word tables, view words)` for layout reports.
    pub(crate) fn stats(&self) -> (usize, usize, usize) {
        let mut layouts: Vec<*const EntityLayout> =
            self.views.iter().map(|view| Rc::as_ptr(&view.layout)).collect();
        layouts.sort_unstable();
        layouts.dedup();
        let words: usize = self.views.iter().map(|view| view.layout.key_count).sum();
        (self.views.len(), layouts.len(), words)
    }
}
