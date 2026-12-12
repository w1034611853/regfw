//! Map core and the public map and bank (C++ `runtime.hpp`,
//! `runtime/lifecycle.cpp`, `storage.cpp`, `handles.cpp`, `bindings.cpp`).
//!
//! `MapCore` is not generic and has a stable address: `RegisterMap` owns its
//! only strong `Rc`, while typed handles hold `Weak`. Typed entry points erase
//! their device context to a raw pointer, so the engine is compiled once.

use std::any::TypeId;
use std::cell::Cell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr;
use std::rc::{Rc, Weak};

use crate::access_info::RegAccessInfo;
use crate::callback::{
    condition_callback, coordinate_resolver_callback, identity_resolver_callback, index_resolver_callback, pre_access_callback, static_condition_callback, try_pre_access_callback,
    CtxPtr, ConditionCallback, IdentityResolverCallback, IndexResolverCallback, PreAccessCallback,
};
use crate::decoder::{entity, AliasEntry, FormulaDecoder, Rules};
use crate::access_info::MappedIndexSite;
use crate::dsl::{join_name, EntityDesc, FieldDesc, RegScope};
use crate::entity::{
    AccessGroupPlan, Condition, Coordinate, Derivation, EntityArena, EntityState, NodePtr, PlanDerivation, RegDesc, RegView, Resolver,
    SingleIndexPlan,
};
use crate::types::*;
use crate::view::{compile_layout, AddressSpace, EntityBundle, EntityRef, install_default_layout};

// hlog 3.2.1 raw-handle API. The logger belongs to the hlog registry and
// outlives the map; nothing here clones or frees it.
extern "C" {
    pub(crate) fn hlog_enabled(logger: *const c_void, level: u32) -> bool;
    pub(crate) fn hlog_write(
        logger: *const c_void,
        level: u32,
        function: *const u8,
        function_len: usize,
        file: *const u8,
        file_len: usize,
        line: u32,
        message: *const u8,
        message_len: usize,
    ) -> i32;
    pub(crate) fn hlog_hexdump_ex(
        logger: *const c_void,
        level: u32,
        function: *const u8,
        function_len: usize,
        file: *const u8,
        file_len: usize,
        line: u32,
        data: *const u8,
        data_len: usize,
        format: u32,
    ) -> i32;
}

/// hlog levels: lower is more verbose.
pub(crate) const LOG_TRACE: u32 = 0;
pub(crate) const LOG_DEBUG: u32 = 1;
pub(crate) const LOG_WARN: u32 = 3;
pub(crate) const LOG_ERROR: u32 = 4;

// ---------------------------------------------------------------------------
// Identity families and resolver slots
// ---------------------------------------------------------------------------

/// One identity family: a range of equally spaced apertures whose instance a
/// resolver decides.
pub(crate) struct IdentityWindow {
    pub base: u64,
    pub count: u32,
    pub stride: u64,
    pub aperture_size: u64,
    /// Part of each aperture that holds registers.
    pub region_offset: u64,
    pub region_size: u64,
    pub domain: u32,
    pub mode: IdentityRemapMode,
    /// Name of the identity family, reported by diagnostics.
    pub name: String,
    /// Index into `MapCore::identity_slots`.
    pub resolver: Option<u32>,
}

impl IdentityWindow {
    /// Instance and offset inside it for an access lying in this family.
    /// `hint` is the instance the decoded mount already serves.
    #[inline(always)]
    pub(crate) fn matches(&self, address: u64, size: u64, hint: Option<u32>) -> Option<(u32, u64)> {
        let test = |id: u64| {
            if id >= self.count as u64 {
                return None;
            }
            let inner = address.checked_sub(self.base + id * self.stride)?;
            let offset = inner.checked_sub(self.region_offset)?;
            (offset <= self.region_size && size <= self.region_size - offset).then_some((id as u32, inner))
        };
        hint.and_then(|id| test(id as u64)).or_else(|| {
            let id = address.checked_sub(self.base)? / self.stride;
            test(id)
        })
    }
}

/// A hook or resolver that a layout requires by key.
macro_rules! slot {
    ($name:ident, $callback:ty) => {
        pub(crate) struct $name {
            /// Tag type of the key that declared the slot.
            pub key: FieldKeyId,
            pub name: &'static str,
            pub callback: Option<$callback>,
            /// The layout requires a binding before finish.
            pub required: bool,
            /// The device announced a late binding; reported by diagnostics.
            pub deferred: bool,
        }
    };
}

/// Lookup, clearing and deferral of one slot list.
macro_rules! slot_bindings {
    ($has:ident, $clear:ident, $defer:ident, $require:ident, $create:ident, $slots:ident, $slot:ident, $callback:ty) => {
        pub(crate) fn $require(&mut self, slot: u32) {
            self.$slots[slot as usize].required = true;
        }

        pub(crate) fn $has(&self, key: FieldKeyId) -> bool {
            self.$slots.iter().any(|slot| slot.key == key && slot.callback.is_some())
        }

        pub(crate) fn $clear(&mut self, key: FieldKeyId) -> Option<$callback> {
            self.$slots.iter_mut().find(|slot| slot.key == key).and_then(|slot| slot.callback.take())
        }

        pub(crate) fn $create(&mut self, key: FieldKeyId, name: &'static str) -> u32 {
            match self.$slots.iter().position(|slot| slot.key == key) {
                Some(index) => index as u32,
                None => {
                    self.$slots.push($slot { key, name, callback: None, required: false, deferred: false });
                    (self.$slots.len() - 1) as u32
                }
            }
        }

        /// Creates the slot when it is new and leaves it optional.
        pub(crate) fn $defer(&mut self, key: FieldKeyId, name: &'static str) {
            let index = self.$create(key, name);
            self.$slots[index as usize].deferred = true;
        }
    };
}

slot!(IdentitySlot, IdentityResolverCallback);
slot!(IndexSlot, IndexResolverCallback);
slot!(PreSlot, PreAccessCallback);

/// Hooks of one view and its ancestors, outermost first.
pub(crate) struct PreChain {
    pub steps: Vec<(u32, Rc<str>)>,
}

/// One window of the installed layout, for reports.
pub(crate) struct LayoutScope {
    pub base: u64,
    pub size: u64,
    pub name: String,
    pub parent: Option<usize>,
    pub reserved: bool,
    /// Priority the window itself declares.
    pub priority: i32,
    /// `(count, stride, index)` inside a repeated family.
    pub repeat: Option<(u64, u64, u64)>,
    /// Registers a mapping window exposes, and the reset scope of their storage.
    pub target: Option<(String, ResetScopeKind)>,
}

// ---------------------------------------------------------------------------
// Map core
// ---------------------------------------------------------------------------

/// All state of one register map.
pub(crate) struct MapCore {
    // Read on the MMIO path.
    pub(crate) formula: Option<FormulaDecoder>,
    pub(crate) identities: Vec<IdentityWindow>,
    /// Global pre-access hook.
    pub(crate) pre_access: Option<PreAccessCallback>,
    pub(crate) logger: *mut c_void,
    pub(crate) context_type: TypeId,
    pub(crate) self_ref: Weak<MapCore>,
    pub(crate) dispatch_depth: Cell<u32>,
    // Configuration; frozen at finish.
    pub(crate) arena: EntityArena,
    pub(crate) identity_slots: Vec<IdentitySlot>,
    pub(crate) index_slots: Vec<IndexSlot>,
    pub(crate) pre_slots: Vec<PreSlot>,
    pub(crate) pre_chains: Vec<PreChain>,
    pub(crate) identity_resolver: Option<IdentityResolverCallback>,
    pub(crate) warnings: Vec<LayoutWarning>,
    pub(crate) layout_scopes: Vec<LayoutScope>,
    pub(crate) compiled_names: Vec<Rc<str>>,
    pub(crate) rejection_policy: IdentityRejectionPolicy,
    pub(crate) name_prefix: String,
    pub(crate) prefix_names: bool,
    pub(crate) size: u64,
    pub(crate) default_scope: ResetScope,
    pub(crate) finalized: bool,
}

impl MapCore {
    pub(crate) fn new(size: u64, name: impl Into<String>, context_type: TypeId) -> Result<Self, Error> {
        if size == 0 || size % 4 != 0 {
            return Err(Error::configuration("invalid map size"));
        }
        Ok(Self {
            formula: None,
            identities: Vec::new(),
            pre_access: None,
            logger: ptr::null_mut(),
            context_type,
            self_ref: Weak::new(),
            dispatch_depth: Cell::new(0),
            arena: EntityArena::new(),
            identity_slots: Vec::new(),
            index_slots: Vec::new(),
            pre_slots: Vec::new(),
            pre_chains: Vec::new(),
            identity_resolver: None,
            warnings: Vec::new(),
            layout_scopes: Vec::new(),
            compiled_names: Vec::new(),
            rejection_policy: IdentityRejectionPolicy::AccessError,
            name_prefix: name.into(),
            prefix_names: true,
            size,
            default_scope: ResetScope::GLOBAL,
            finalized: false,
        })
    }

    pub(crate) fn mutable_layout(&self) -> Result<(), Error> {
        if self.finalized {
            return Err(Error::configuration("register layout is finalized"));
        }
        Ok(())
    }

    pub(crate) fn mutable_bindings(&self) -> Result<(), Error> {
        if self.finalized || self.dispatch_depth.get() != 0 {
            return Err(Error::configuration(
                "callback/resolver bindings are frozen after finish or during dispatch",
            ));
        }
        Ok(())
    }

    pub(crate) fn entities(&self) -> impl Iterator<Item = &EntityState> {
        self.arena.entities()
    }

    pub(crate) fn nodes(&self) -> impl Iterator<Item = NodePtr> + '_ {
        self.arena.entities().map(|node| node as *const EntityState as NodePtr)
    }

    slot_bindings!(has_identity_slot, clear_identity_slot, defer_identity_slot, require_identity_slot, identity_slot, identity_slots, IdentitySlot, IdentityResolverCallback);
    slot_bindings!(has_index_slot, clear_index_slot, defer_index_slot, require_index_slot, index_slot, index_slots, IndexSlot, IndexResolverCallback);
    slot_bindings!(has_pre_slot, clear_pre_slot, defer_pre_slot, require_pre_slot, pre_access_slot, pre_slots, PreSlot, PreAccessCallback);

    /// Adds a hook slot holding its own callback.
    pub(crate) fn add_pre_access_slot(&mut self, name: &'static str, callback: Option<PreAccessCallback>) -> u32 {
        self.pre_slots.push(PreSlot {
            key: TypeId::of::<()>(),
            name,
            callback,
            required: true,
            deferred: false,
        });
        (self.pre_slots.len() - 1) as u32
    }

    /// Appends one step to a parent's hook chain.
    pub(crate) fn push_pre_chain(&mut self, parent: Option<u32>, slot: u32, view: String) -> u32 {
        let mut steps = parent.map_or_else(Vec::new, |parent| self.pre_chains[parent as usize].steps.clone());
        steps.push((slot, Rc::from(view.as_str())));
        self.pre_chains.push(PreChain { steps });
        (self.pre_chains.len() - 1) as u32
    }

    /// Registers an identity family and, when it names a key, its resolver slot.
    pub(crate) fn bind_identity_window(&mut self, mut window: IdentityWindow, resolver: Option<(FieldKeyId, &'static str)>) {
        if let Some((key, name)) = resolver {
            let slot = self.identity_slot(key, name);
            self.require_identity_slot(slot);
            window.resolver = Some(slot);
        } else if self.identity_resolver.is_none() {
            self.identity_resolver = Some(identity_resolver_callback(
                |_: &mut (), request: &IdentityResolveRequest| Ok(request.request_id),
            ));
        }
        self.identities.push(window);
    }

    /// Fails when the layout refers to a resolver or hook that is not bound.
    pub(crate) fn validate_resolver_bindings(&self) -> Result<(), Error> {
        let mut missing: Vec<String> = Vec::new();
        if self.identities.iter().any(|window| window.resolver.is_none()) && self.identity_resolver.is_none() {
            missing.push("identity".to_owned());
        }
        for slot in self.identity_slots.iter().filter(|slot| slot.required && slot.callback.is_none()) {
            missing.push(format!("identity:{}", slot.name));
        }
        for slot in self.index_slots.iter().filter(|slot| slot.required && slot.callback.is_none()) {
            missing.push(format!("index:{}", slot.name));
        }
        for slot in self.pre_slots.iter().filter(|slot| slot.required && slot.callback.is_none()) {
            missing.push(format!("pre_access:{}", slot.name));
        }
        if missing.is_empty() {
            return Ok(());
        }
        missing.sort();
        Err(Error::configuration(format!(
            "unbound resolvers before finish: {}",
            missing.join(", ")
        )))
    }

    pub(crate) fn call_condition(
        &self,
        condition: &crate::entity::Condition,
        ctx: CtxPtr,
        info: &RegAccessInfo,
    ) -> Result<bool, Failure> {
        // SAFETY: the adapter was registered with this thunk and ctx type.
        unsafe { (condition.callback.call)(condition.callback.get(), ctx, info) }
            .map_err(|error| Failure::from_error(error))
    }

    pub(crate) fn resolve_index_slot(
        &self,
        slot: u32,
        ctx: CtxPtr,
        info: &RegAccessInfo,
        logical: RegData,
    ) -> Result<RegData, Failure> {
        let resolver = self.index_slots[slot as usize]
            .callback
            .as_ref()
            .ok_or_else(|| Failure::new(ErrorKind::Device, "access resolver is not bound"))?;
        // SAFETY: as `call_condition`.
        resolver.resolve(ctx, info, logical).map_err(Failure::from_error)
    }
}

// ---------------------------------------------------------------------------
// Configuration, finish and reset
// ---------------------------------------------------------------------------

impl MapCore {
    /// Creates the registers of one entity from a descriptor table and
    /// installs its access groups. `scope` places the entity inside its device
    /// (see [`RegScope`]). Either everything exists afterwards, or nothing does.
    pub(crate) fn instantiate_entity(&mut self, scope: &RegScope, desc: &EntityDesc) -> Result<Vec<NodePtr>, Error> {
        self.mutable_layout()?;
        let before = self.arena.len();
        let slot_count = self.index_slots.len();
        let required: Vec<bool> = self.index_slots.iter().map(|slot| slot.required).collect();
        let nodes = self.instantiate(
            desc.registers,
            &scope.name,
            scope.instance,
            scope.reset.unwrap_or(self.default_scope),
        )?;
        for group in desc.groups {
            let group = group.describe(desc.registers, &nodes, self).and_then(|group| self.install_group(group));
            if let Err(error) = group {
                self.arena.truncate(before);
                self.index_slots.truncate(slot_count);
                for (slot, required) in self.index_slots.iter_mut().zip(required) {
                    slot.required = required;
                }
                return Err(error);
            }
        }
        Ok(nodes)
    }

    /// Creates the registers listed in `descs`. Their names start with
    /// `prefix` below the map's own name.
    pub(crate) fn instantiate(
        &mut self,
        descs: &[RegDesc],
        prefix: &str,
        instance: Option<u32>,
        scope: ResetScope,
    ) -> Result<Vec<NodePtr>, Error> {
        self.mutable_layout()?;
        if self.formula.is_some() {
            return Err(Error::configuration("register layout is installed"));
        }
        let before = self.arena.len();
        let path = if self.prefix_names {
            join_name(&self.name_prefix, prefix)
        } else {
            prefix.to_owned()
        };
        let mut nodes = Vec::with_capacity(descs.len());
        for (added, desc) in descs.iter().enumerate() {
            let name = join_name(&path, desc.name);
            let created = EntityState::create(
                desc,
                name,
                instance,
                scope,
                (before + added) as u32,
                self.size,
            );
            match created {
                Ok(entity) => nodes.push(self.arena.push(entity)),
                Err(error) => {
                    self.arena.truncate(before);
                    return Err(error);
                }
            }
        }
        Ok(nodes)
    }

    /// Freezes the layout: installs the default one when no address space was
    /// applied, validates resolver bindings and classifies every mount.
    pub(crate) fn finish(&mut self) -> Result<(), Error> {
        // A failed validation leaves the layout installed: the generic engine
        // reports the unbound resolver, and the device can bind it and retry.
        if self.formula.is_none() {
            install_default_layout(self)?;
        }
        self.validate_resolver_bindings()?;
        self.validate_snapshot_schema()?;
        if self.finalized {
            return Ok(());
        }
        for node in self.arena.entities_mut() {
            node.prepare_fast_path();
        }
        let mut decoder = self.formula.take().expect("a layout is installed");
        decoder.prepare_fast_paths(self);
        self.formula = Some(decoder);
        self.finalized = true;
        crate::diagnostics::emit_finish_logs(self);
        Ok(())
    }

    /// Resets the registers selected by `request` and returns their number.
    pub(crate) fn reset_matching(&self, request: ResetRequest) -> usize {
        let domain = request.domain();
        let mut count = 0;
        for node in self.arena.entities() {
            if node.reset_domains.contains(domain) && request.matches_scope(node.reset_scope) {
                node.reset();
                count += 1;
            }
        }
        count
    }

    /// Decodes a byte address into `out`: an unmapped address yields a hole
    /// whose target is the address itself.
    pub(crate) fn resolve_static(&self, address: u64, size: u8, out: &mut AliasEntry) -> Result<(), Failure> {
        *out = AliasEntry::hole(address);
        if let Some(decoder) = &self.formula {
            if decoder.decode(address, out).is_some() {
                let lane = address & 3;
                if lane >= out.available || size as u64 > out.available - lane {
                    return Err(Failure::new(ErrorKind::Unsupported, "access crosses selected view target"));
                }
                out.target += lane;
                out.available -= lane;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Public map
// ---------------------------------------------------------------------------

/// A register map whose callbacks take the device context `Ctx`.
///
/// Registers are created up front, placed by views, then frozen with
/// [`finish`](Self::finish). Every entry point receives the context, so the
/// map never stores it and the engine is compiled once for all devices.
///
/// ```compile_fail
/// use register_framework::RegisterMap;
/// fn assert_send<T: Send>() {}
/// assert_send::<RegisterMap<()>>();
/// ```
///
/// ```compile_fail
/// use register_framework::RegisterMap;
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<RegisterMap<()>>();
/// ```
pub struct RegisterMap<Ctx: 'static = ()> {
    pub(crate) core: Rc<MapCore>,
    marker: PhantomData<fn(Ctx) -> Ctx>,
}

/// A dangling but non-null context for maps without a device.
#[inline(always)]
fn no_context() -> CtxPtr {
    std::ptr::NonNull::<()>::dangling().as_ptr()
}

impl<Ctx: 'static> RegisterMap<Ctx> {
    pub fn new(size: u64, name: impl Into<String>) -> Result<Self, Error> {
        let mut state = MapCore::new(size, name, TypeId::of::<Ctx>())?;
        let core = Rc::new_cyclic(|owner| {
            state.self_ref = owner.clone();
            state
        });
        Ok(Self {
            core,
            marker: PhantomData,
        })
    }

    pub(crate) fn core_mut(&mut self) -> &mut MapCore {
        // SAFETY: `RegisterMap` never exposes or clones its strong `Rc`; `&mut self`
        // excludes public operations that could temporarily upgrade a weak handle.
        unsafe { &mut *(Rc::as_ptr(&self.core) as *mut MapCore) }
    }

    /// Creates the registers and access groups of one entity from a static
    /// descriptor table, as the `reg_entity!` macro emits. Prefer the macro.
    #[doc(hidden)]
    pub fn instantiate_entity(&mut self, scope: &RegScope, desc: &EntityDesc) -> Result<Vec<EntityRef>, Error> {
        Ok(self.core_mut().instantiate_entity(scope, desc)?.into_iter().map(|node| EntityRef::from_node(&self.core, node)).collect())
    }

    /// Creates one register and returns a typed view of its elements. `RANK`
    /// is the number of array dimensions declared by `desc`.
    pub fn create_reg<T: RegisterValue, const RANK: usize>(
        &mut self,
        desc: RegDesc,
        instance: Option<u32>,
    ) -> Result<RegView<T, Ctx, RANK>, Error> {
        if RANK != desc.rank as usize || T::BITS != desc.value_bits as usize {
            return Err(Error::configuration(format!(
                "{}: register type does not match its declaration",
                desc.name
            )));
        }
        if T::BITS != <T::Raw as RegisterRaw>::BITS {
            return Err(Error::configuration("register value and raw widths differ"));
        }
        let scope = self.core.default_scope;
        let node = self.core_mut().instantiate(&[desc], "", instance, scope)?[0];
        Ok(RegView::from_node(&self.core, node))
    }

    /// Freezes the layout and callback bindings. Without an explicit layout,
    /// every register is mapped at its own offset.
    pub fn finish(&mut self) -> Result<(), Error> {
        self.core_mut().finish()
    }

    /// Installs an explicit address space in place of the default layout.
    pub fn apply_layout(&mut self, space: &AddressSpace) -> Result<(), Error> {
        compile_layout(self.core_mut(), space.root(), false, Rules::Dynamic)
    }

    /// Installs the layout a device declared next to its registers. Declared
    /// layouts follow the stricter rules of the C++ static installer: registers
    /// never shadow one another and a reserve of any priority is accepted.
    pub fn apply_declared_layout(&mut self, space: &AddressSpace) -> Result<(), Error> {
        compile_layout(self.core_mut(), space.root(), false, Rules::Declared)
    }

    /// Size of the guest address space views are placed in.
    pub fn size_bytes(&self) -> u64 {
        self.core.size
    }

    pub fn name(&self) -> &str {
        &self.core.name_prefix
    }

    pub fn is_finished(&self) -> bool {
        self.core.finalized
    }

    /// Number of registers, counting an array as one.
    pub fn entity_count(&self) -> usize {
        self.core.arena.len()
    }

    /// Names of the registers in creation order.
    pub fn entity_names(&self) -> Vec<String> {
        self.core.entities().map(|node| node.name.clone()).collect()
    }

    /// `(views, distinct word tables, view words)` of the installed decoder.
    pub fn layout_stats(&self) -> (usize, usize, usize) {
        self.core.formula.as_ref().map_or((0, 0, 0), FormulaDecoder::stats)
    }

    /// Resets the registers selected by `request`; returns their number.
    pub fn reset_matching(&self, request: ResetRequest) -> usize {
        self.core.reset_matching(request)
    }

    /// Resets every register.
    pub fn reset_all(&self) -> usize {
        for node in self.core.entities() {
            node.reset();
        }
        self.core.arena.len()
    }

    // ---- MMIO ----

    /// Canonical address of an access, without running any register behavior.
    pub fn resolve_address(&self, address: u64, size: u8) -> Result<u64, Error> {
        if address >= self.core.size
            || crate::access::size_bit(size) == 0
            || address & (size as u64 - 1) != 0
            || u64::from(size) > self.core.size - address
        {
            return Err(Error::new(ErrorKind::Unsupported, "invalid resolve address"));
        }
        let mut entry = AliasEntry::hole(address);
        self.core.resolve_static(address, size, &mut entry).map_err(Failure::into_error)?;
        Ok(entry.target)
    }

    /// Reads `size` bytes (1, 2, 4 or 8) at a naturally aligned address.
    #[inline(always)]
    pub fn try_mmio_read_sized(&self, ctx: &mut Ctx, address: u64, size: u8) -> RegMmioReadResult {
        self.core.mmio_read(ctx as *mut Ctx as CtxPtr, address, size)
    }

    /// Writes `size` bytes (1, 2, 4 or 8) at a naturally aligned address.
    #[inline(always)]
    pub fn try_mmio_write_sized(&self, ctx: &mut Ctx, address: u64, value: RegData, size: u8) -> RegMmioWriteResult {
        self.core.mmio_write(ctx as *mut Ctx as CtxPtr, address, value, size)
    }

    /// Reads a 32-bit word.
    #[inline(always)]
    pub fn mmio_read(&self, ctx: &mut Ctx, address: u64) -> RegData {
        self.try_mmio_read_sized(ctx, address, 4).value
    }

    /// Reads `size` bytes.
    #[inline(always)]
    pub fn mmio_read_sized(&self, ctx: &mut Ctx, address: u64, size: u8) -> RegData {
        self.try_mmio_read_sized(ctx, address, size).value
    }

    /// Writes a 32-bit word.
    #[inline(always)]
    pub fn mmio_write(&self, ctx: &mut Ctx, address: u64, value: RegData) -> RegMmioWriteResult {
        self.try_mmio_write_sized(ctx, address, value, 4)
    }

    /// Writes `size` bytes.
    #[inline(always)]
    pub fn mmio_write_sized(&self, ctx: &mut Ctx, address: u64, value: RegData, size: u8) -> RegMmioWriteResult {
        self.try_mmio_write_sized(ctx, address, value, size)
    }

    /// QEMU `memory_region_dispatch_read` adapter: stores the value and
    /// returns the `MEMTXResult` bits.
    pub fn qemu_mmio_read(&self, ctx: &mut Ctx, address: u64, data: &mut RegData, size: u8) -> u32 {
        let result = self.try_mmio_read_sized(ctx, address, size);
        *data = result.value;
        result.result.qemu_bits()
    }

    /// QEMU `memory_region_dispatch_write` adapter: returns the `MEMTXResult` bits.
    pub fn qemu_mmio_write(&self, ctx: &mut Ctx, address: u64, value: RegData, size: u8) -> u32 {
        self.try_mmio_write_sized(ctx, address, value, size).result.qemu_bits()
    }

    // ---- hooks and resolvers ----

    /// Sets the hook that runs before every access of the map.
    pub fn set_pre_access<F>(&mut self, callback: F) -> Result<(), Error>
    where
        F: Fn(&mut Ctx, &RegAccessInfo) + 'static,
    {
        self.core.mutable_bindings()?;
        let old = self.core_mut().pre_access.replace(pre_access_callback(callback));
        drop(old);
        Ok(())
    }

    /// Sets a hook that may fail; its error ends the access.
    pub fn try_set_pre_access<F>(&mut self, callback: F) -> Result<(), Error>
    where
        F: Fn(&mut Ctx, &RegAccessInfo) -> Result<(), Error> + 'static,
    {
        self.core.mutable_bindings()?;
        let old = self.core_mut().pre_access.replace(try_pre_access_callback(callback));
        drop(old);
        Ok(())
    }

    pub fn clear_pre_access(&mut self) -> Result<(), Error> {
        self.core.mutable_bindings()?;
        let old = self.core_mut().pre_access.take();
        drop(old);
        Ok(())
    }

    pub fn has_pre_access(&self) -> bool {
        self.core.pre_access.is_some()
    }

    /// Sets the resolver of every identity family that names no key. It maps
    /// the requested instance to the instance that serves the access.
    pub fn set_identity_resolver<F>(&mut self, resolver: F) -> Result<(), Error>
    where
        F: Fn(&mut Ctx, &IdentityResolveRequest) -> Result<u32, Error> + 'static,
    {
        self.core.mutable_bindings()?;
        let old = self.core_mut().identity_resolver.replace(identity_resolver_callback(resolver));
        drop(old);
        Ok(())
    }

    /// Binds the resolver of the identity families a view declared with `key`.
    pub fn bind_window_resolver<Tag: 'static, F>(&mut self, key: FieldKey<Tag, u32>, resolver: F) -> Result<(), Error>
    where
        F: Fn(&mut Ctx, &IdentityResolveRequest) -> Result<u32, Error> + 'static,
    {
        self.core.mutable_bindings()?;
        let slot = self.core_mut().identity_slot(key.id(), key.name);
        let old = self.core_mut().identity_slots[slot as usize].callback.replace(identity_resolver_callback(resolver));
        drop(old);
        Ok(())
    }

    /// Binds the index resolver an access group declared with `key`. The
    /// resolver sees the full access info.
    pub fn bind_access_resolver<Tag: 'static, F>(&mut self, key: FieldKey<Tag, u32>, resolver: F) -> Result<(), Error>
    where
        F: Fn(&mut Ctx, &RegAccessInfo) -> Result<u32, Error> + 'static,
    {
        self.core.mutable_bindings()?;
        let slot = self.core_mut().index_slot(key.id(), key.name);
        let old = self.core_mut().index_slots[slot as usize].callback.replace(index_resolver_callback(resolver));
        drop(old);
        Ok(())
    }

    /// Binds an index resolver that needs only `(identity, logical index)`.
    /// The fast path calls it without assembling access info.
    pub fn bind_index_resolver<Tag: 'static, F>(&mut self, key: FieldKey<Tag, u32>, resolver: F) -> Result<(), Error>
    where
        F: Fn(&mut Ctx, u32, u32) -> Result<u32, Error> + 'static,
    {
        self.core.mutable_bindings()?;
        let slot = self.core_mut().index_slot(key.id(), key.name);
        let old = self.core_mut().index_slots[slot as usize].callback.replace(coordinate_resolver_callback(resolver));
        drop(old);
        Ok(())
    }

    /// Binds the hook a view declared with `key`.
    pub fn bind_pre_access<Tag: 'static, F>(&mut self, key: PreAccessKey<Tag>, callback: F) -> Result<(), Error>
    where
        F: Fn(&mut Ctx, &RegAccessInfo) + 'static,
    {
        self.core.mutable_bindings()?;
        let slot = self.core_mut().pre_access_slot(key.id(), key.name);
        let old = self.core_mut().pre_slots[slot as usize].callback.replace(pre_access_callback(callback));
        drop(old);
        Ok(())
    }

    /// Binds a hook that may fail; its error ends the access.
    pub fn try_bind_pre_access<Tag: 'static, F>(&mut self, key: PreAccessKey<Tag>, callback: F) -> Result<(), Error>
    where
        F: Fn(&mut Ctx, &RegAccessInfo) -> Result<(), Error> + 'static,
    {
        self.core.mutable_bindings()?;
        let slot = self.core_mut().pre_access_slot(key.id(), key.name);
        let old = self.core_mut().pre_slots[slot as usize].callback.replace(try_pre_access_callback(callback));
        drop(old);
        Ok(())
    }

    /// Removes the resolver of every identity family that names no key.
    pub fn clear_identity_resolver(&mut self) -> Result<(), Error> {
        self.core.mutable_bindings()?;
        let old = self.core_mut().identity_resolver.take();
        drop(old);
        Ok(())
    }

    /// Whether an identity resolver without key is bound.
    pub fn has_identity_resolver(&self) -> bool {
        self.core.identity_resolver.is_some()
    }

    /// Announces an identity resolver that is bound after the layout exists.
    pub fn defer_identity_resolver(&mut self) -> Result<(), Error> {
        self.core.mutable_layout()
    }

    /// Removes the resolver of the identity families a view declared with `key`.
    pub fn clear_window_resolver<Tag: 'static>(&mut self, key: FieldKey<Tag, u32>) -> Result<(), Error> {
        self.core.mutable_bindings()?;
        let old = self.core_mut().clear_identity_slot(key.id());
        drop(old);
        Ok(())
    }

    /// Whether the identity families a view declared with `key` have a resolver.
    pub fn has_window_resolver<Tag: 'static>(&self, key: FieldKey<Tag, u32>) -> bool {
        self.core.has_identity_slot(key.id())
    }

    /// Announces an identity resolver that is bound after the layout exists.
    pub fn defer_window_resolver<Tag: 'static>(&mut self, key: FieldKey<Tag, u32>) -> Result<(), Error> {
        self.core.mutable_layout()?;
        self.core_mut().defer_identity_slot(key.id(), key.name);
        Ok(())
    }

    /// Removes the index resolver an access group declared with `key`.
    pub fn clear_access_resolver<Tag: 'static>(&mut self, key: FieldKey<Tag, u32>) -> Result<(), Error> {
        self.core.mutable_bindings()?;
        let old = self.core_mut().clear_index_slot(key.id());
        drop(old);
        Ok(())
    }

    /// Whether the access groups that declared `key` have a resolver.
    pub fn has_access_resolver<Tag: 'static>(&self, key: FieldKey<Tag, u32>) -> bool {
        self.core.has_index_slot(key.id())
    }

    /// Announces an index resolver that is bound after the layout exists.
    pub fn defer_access_resolver<Tag: 'static>(&mut self, key: FieldKey<Tag, u32>) -> Result<(), Error> {
        self.core.mutable_layout()?;
        self.core_mut().defer_index_slot(key.id(), key.name);
        Ok(())
    }

    /// Removes the hook a view declared with `key`.
    pub fn clear_bound_pre_access<Tag: 'static>(&mut self, key: PreAccessKey<Tag>) -> Result<(), Error> {
        self.core.mutable_bindings()?;
        let old = self.core_mut().clear_pre_slot(key.id());
        drop(old);
        Ok(())
    }

    /// Whether the views that declared `key` have a hook.
    pub fn has_bound_pre_access<Tag: 'static>(&self, key: PreAccessKey<Tag>) -> bool {
        self.core.has_pre_slot(key.id())
    }

    /// Announces a hook that is bound after the layout exists.
    pub fn defer_pre_access<Tag: 'static>(&mut self, key: PreAccessKey<Tag>) -> Result<(), Error> {
        self.core.mutable_layout()?;
        self.core_mut().defer_pre_slot(key.id(), key.name);
        Ok(())
    }

    /// Attaches a logger; the hlog registry keeps ownership of it.
    pub fn set_logger(&mut self, logger: &hlog::SharedLogger) {
        self.core_mut().logger = logger.raw_handle();
    }

    pub fn clear_logger(&mut self) {
        self.core_mut().logger = ptr::null_mut();
    }

    pub fn has_logger(&self) -> bool {
        !self.core.logger.is_null()
    }

    /// How a bus access ends when an identity resolver rejects it.
    pub fn set_identity_rejection_policy(&mut self, policy: IdentityRejectionPolicy) {
        self.core_mut().rejection_policy = policy;
    }
}

/// Maps without a device context take no context argument.
impl RegisterMap<()> {
    #[inline(always)]
    pub fn read(&self, address: u64) -> RegData {
        self.core.mmio_read(no_context(), address, 4).value
    }

    #[inline(always)]
    pub fn read_sized(&self, address: u64, size: u8) -> RegData {
        self.core.mmio_read(no_context(), address, size).value
    }

    #[inline(always)]
    pub fn write(&self, address: u64, value: RegData) -> RegMmioWriteResult {
        self.core.mmio_write(no_context(), address, value, 4)
    }

    #[inline(always)]
    pub fn write_sized(&self, address: u64, value: RegData, size: u8) -> RegMmioWriteResult {
        self.core.mmio_write(no_context(), address, value, size)
    }

    pub fn try_read_sized(&self, address: u64, size: u8) -> RegMmioReadResult {
        self.core.mmio_read(no_context(), address, size)
    }

    pub fn try_write_sized(&self, address: u64, value: RegData, size: u8) -> RegMmioWriteResult {
        self.core.mmio_write(no_context(), address, value, size)
    }
}

// ---------------------------------------------------------------------------
// Bank
// ---------------------------------------------------------------------------

/// Owned initialization options of a register bank. Constructing a spec does
/// not modify a map.
#[derive(Clone, Debug)]
pub struct RegisterSpaceSpec {
    /// Size of the guest address space the views are placed in.
    pub size_bytes: u64,
    /// Name of the map; it prefixes every register name.
    pub map_name: String,
    /// Reset scope of registers that do not state one.
    pub scope: ResetScope,
    /// Freeze the layout as soon as the bank is built.
    pub finalize_on_build: bool,
    /// Omit the map name from default register and snapshot names.
    pub root_scope: bool,
}

impl RegisterSpaceSpec {
    /// A space of `size` bytes.
    pub const fn new(size: u64) -> Self {
        Self {
            size_bytes: size,
            map_name: String::new(),
            scope: ResetScope::GLOBAL,
            finalize_on_build: false,
            root_scope: false,
        }
    }

    pub fn name(mut self, value: impl Into<String>) -> Self {
        self.map_name = value.into();
        self
    }

    pub fn reset_scope(mut self, scope: ResetScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn finalize(mut self) -> Self {
        self.finalize_on_build = true;
        self
    }

    /// Places generated names at the root instead of below the map name.
    pub fn root_scope(mut self) -> Self {
        self.root_scope = true;
        self
    }
}

/// A register space reaching the top of the 64-bit address space.
pub const fn space() -> RegisterSpaceSpec {
    RegisterSpaceSpec::new(u64::MAX & !3)
}

/// One owner for a map and its typed bundle. The heap state never moves, so
/// register views stay valid when the bank is moved, and the bundle is always
/// dropped before the map.
pub struct RegisterBank<B, Ctx: 'static = ()> {
    state: Option<Box<BankState<B, Ctx>>>,
}

struct BankState<B, Ctx: 'static> {
    regs: B,
    map: RegisterMap<Ctx>,
}

impl<B, Ctx: 'static> RegisterBank<B, Ctx> {
    /// Builds the bundle with `make` inside a fresh map. `make` creates the
    /// registers and may install views; nothing is frozen yet.
    pub fn build(
        spec: RegisterSpaceSpec,
        make: impl FnOnce(&mut RegisterMap<Ctx>) -> Result<B, Error>,
    ) -> Result<Self, Error> {
        let mut map = RegisterMap::<Ctx>::new(spec.size_bytes, spec.map_name)?;
        map.core_mut().default_scope = spec.scope;
        map.core_mut().prefix_names = !spec.root_scope;
        let regs = make(&mut map)?;
        if spec.finalize_on_build {
            map.finish()?;
        }
        Ok(Self {
            state: Some(Box::new(BankState { regs, map })),
        })
    }

    pub fn is_initialized(&self) -> bool {
        self.state.is_some()
    }

    fn state(&self) -> &BankState<B, Ctx> {
        self.state.as_deref().expect("register bank is initialized")
    }

    pub fn regs(&self) -> &B {
        &self.state().regs
    }

    pub fn map(&self) -> &RegisterMap<Ctx> {
        &self.state().map
    }

    pub fn map_mut(&mut self) -> &mut RegisterMap<Ctx> {
        &mut self.state.as_deref_mut().expect("register bank is initialized").map
    }

    /// Freezes the layout and callback bindings.
    pub fn finish(&mut self) -> Result<(), Error> {
        self.map_mut().finish()
    }

    /// Drops the bundle and its map.
    pub fn clear(&mut self) {
        self.state = None;
    }
}

impl<B: EntityBundle, Ctx: 'static> RegisterBank<B, Ctx> {
    /// Restores the reset value of every register of the bundle.
    pub fn reset(&self) {
        self.regs().reset();
    }
}

// ---------------------------------------------------------------------------
// Access groups
// ---------------------------------------------------------------------------

/// Type-erased access group ready to install: its members and its plan.
pub(crate) struct GroupSpec<'a> {
    pub name: &'a str,
    pub members: Vec<NodePtr>,
    pub coordinates: Vec<Coordinate>,
    pub derivations: Vec<PlanDerivation>,
}

/// One index derivation as declared, before a resolver slot is bound.
pub(crate) struct DerivationDecl {
    /// Coordinate the logical index comes from; the group's first one by default.
    pub source: Option<FieldDesc>,
    pub output: FieldDesc,
    pub condition: Option<ConditionDecl>,
    pub resolver: Option<ResolverDecl>,
    /// Coordinate taken when the condition fails; without one the logical
    /// index passes through.
    pub fallback: Option<FieldDesc>,
    pub passthrough: bool,
    pub metadata_only: bool,
}

pub(crate) enum ConditionDecl {
    IdentityDomain(u32),
    Callback(ConditionCallback),
}

pub(crate) enum ResolverDecl {
    Slot(FieldDesc),
    Inline(IndexResolverCallback),
}

/// Condition holding while the access carries an identity of `domain`.
pub(crate) fn identity_domain_condition(domain: u32) -> Condition {
    Condition {
        callback: static_condition_callback(move |info: &RegAccessInfo| {
            Ok(info.identity_domain() == Some(domain))
        }),
    }
}

impl DerivationDecl {
    /// Binds the resolver slot of a keyed resolver and erases the condition.
    /// `source` is the coordinate the logical index comes from.
    pub(crate) fn resolve(self, source: FieldDesc, core: &mut MapCore) -> PlanDerivation {
        let (condition, condition_domain) = match self.condition {
            Some(ConditionDecl::IdentityDomain(domain)) => (Some(identity_domain_condition(domain)), Some(domain)),
            Some(ConditionDecl::Callback(callback)) => (Some(Condition { callback }), None),
            None => (None, None),
        };
        let (resolver, resolver_name) = match self.resolver {
            Some(ResolverDecl::Slot(key)) => {
                let slot = core.index_slot(key.id, key.name);
                core.require_index_slot(slot);
                (Resolver::Slot(slot), Some(key.name))
            }
            Some(ResolverDecl::Inline(callback)) => (Resolver::Inline(Box::new(callback)), None),
            None => (Resolver::Slot(u32::MAX), None),
        };
        PlanDerivation {
            source,
            output: self.output,
            condition,
            condition_domain,
            resolver,
            resolver_name,
            fallback: self.fallback,
            passthrough: self.passthrough,
            metadata_only: self.metadata_only,
        }
    }
}

impl MapCore {
    /// Installs a group on its members. A group with one plain coordinate and
    /// one keyed, unconditional resolver runs on the mapped fast path. An
    /// invalid plan changes nothing.
    pub(crate) fn install_group(&mut self, group: GroupSpec<'_>) -> Result<(), Error> {
        self.mutable_bindings()?;
        let invalid = |what: &str| Error::configuration(format!("access group {}: {what}", group.name));
        if group.members.is_empty() {
            return Err(invalid("has no member"));
        }
        // A member listed twice would run every derivation of the group twice.
        if group.members.iter().enumerate().any(|(index, node)| group.members[..index].contains(node)) {
            return Err(invalid("lists a member twice"));
        }
        let mut fields = std::collections::HashSet::new();
        if !group.coordinates.iter().all(|coordinate| fields.insert(coordinate.key.id)) {
            return Err(invalid("has duplicate coordinate names"));
        }
        for derivation in &group.derivations {
            if !group.coordinates.iter().any(|coordinate| coordinate.key.id == derivation.source.id) {
                return Err(invalid("a derivation has no source coordinate"));
            }
            if derivation.fallback.is_some_and(|key| !group.coordinates.iter().any(|coordinate| coordinate.key.id == key.id)) {
                return Err(invalid("a derivation has an unknown fallback"));
            }
            if !fields.insert(derivation.output.id) {
                return Err(invalid("has duplicate output names"));
            }
            if matches!(derivation.resolver, Resolver::Slot(u32::MAX)) {
                return Err(invalid("a derivation has no resolver"));
            }
        }
        // `(resolver slot, metadata only)` of the fast plan, if there is one.
        let single = match (group.coordinates.as_slice(), group.derivations.as_slice()) {
            ([coordinate], [derivation]) if !coordinate.identity && derivation.condition.is_none() => match derivation.resolver {
                Resolver::Slot(slot) => Some((slot, derivation.metadata_only)),
                Resolver::Inline(_) => None,
            },
            _ => None,
        };
        let GroupSpec {
            name,
            members,
            coordinates,
            derivations,
        } = group;
        let single = single.filter(|_| members.iter().all(|node| entity(*node).derivations.is_empty()));
        let plan = Rc::new(AccessGroupPlan {
            name: Rc::from(name),
            coordinates,
            derivations,
        });
        for &node in &members {
            let register = entity(node);
            for coordinate in &plan.coordinates {
                if !coordinate.identity && usize::from(coordinate.dimension) >= usize::from(register.rank) {
                    return Err(invalid("coordinate dimension outside rank"));
                }
            }
            if register.derivations.iter().any(|derivation| &*derivation.name == name) {
                return Err(invalid("is already installed on a member"));
            }
        }
        for node in members {
            let id = entity(node).id;
            let register = self.arena.get_mut(id).expect("validated group member");
            register.single_index = single.map(|(slot, metadata_only)| {
                let (coordinate, derivation) = (&plan.coordinates[0], &plan.derivations[0]);
                let dimension = usize::from(coordinate.dimension);
                Box::new(SingleIndexPlan {
                    site: MappedIndexSite {
                        source: coordinate.key.id,
                        output: derivation.output.id,
                        source_name: coordinate.key.name,
                        output_name: derivation.output.name,
                        dimension: coordinate.dimension,
                        source_mask: low_mask(u32::from(coordinate.key.bits)),
                    },
                    extent: register.dims[dimension],
                    coefficient: register.multipliers[dimension],
                    resolver: slot,
                    metadata_only,
                })
            });
            register.derivations.push(Derivation {
                name: Rc::clone(&plan.name),
                plan: Rc::clone(&plan),
            });
        }
        Ok(())
    }
}

/// One derivation of the element index of an access group. Build it with
/// [`map_index`].
///
/// The builder is invariant in `Ctx`: a derivation is tied to the device
/// context its callbacks were written for.
///
/// ```rust,compile_fail,E0308
/// use register_framework::DerivationBuilder;
/// type Static = fn(&'static str);
/// type Any = fn(&str);
/// fn coerce(d: DerivationBuilder<Static>) -> DerivationBuilder<Any> {
///     d
/// }
/// ```
pub struct DerivationBuilder<Ctx: 'static> {
    decl: DerivationDecl,
    marker: PhantomData<fn(Ctx) -> Ctx>,
}

/// Derives the element index into the access field `output`.
pub fn map_index<Out: 'static, Ctx: 'static>(output: FieldKey<Out, u32>) -> DerivationBuilder<Ctx> {
    DerivationBuilder {
        decl: DerivationDecl {
            source: None,
            output: FieldDesc::key(&output),
            condition: None,
            resolver: None,
            fallback: None,
            passthrough: false,
            metadata_only: false,
        },
        marker: PhantomData,
    }
}

impl<Ctx: 'static> DerivationBuilder<Ctx> {
    /// Takes the logical index from the access field `source`. Without one,
    /// the logical index is the group's first coordinate.
    pub fn from<Tag: 'static, V: RegisterRaw>(mut self, source: FieldKey<Tag, V>) -> Self {
        self.decl.source = Some(FieldDesc::key(&source));
        self
    }

    /// Applies only to accesses that carry an identity of `domain`.
    pub fn when_identity_domain(mut self, domain: u32) -> Self {
        self.decl.condition = Some(ConditionDecl::IdentityDomain(domain));
        self
    }

    /// Applies only when `condition` holds.
    pub fn when<F>(mut self, condition: F) -> Self
    where
        F: Fn(&mut Ctx, &RegAccessInfo) -> Result<bool, Error> + 'static,
    {
        self.decl.condition = Some(ConditionDecl::Callback(condition_callback(condition)));
        self
    }

    /// Resolves through the index resolver bound to `key` on the map.
    pub fn using_resolver<Tag: 'static>(mut self, key: FieldKey<Tag, u32>) -> Self {
        self.decl.resolver = Some(ResolverDecl::Slot(FieldDesc::key(&key)));
        self
    }

    /// Resolves through `resolver` directly.
    pub fn using<F>(mut self, resolver: F) -> Self
    where
        F: Fn(&mut Ctx, &RegAccessInfo) -> Result<u32, Error> + 'static,
    {
        self.decl.resolver = Some(ResolverDecl::Inline(index_resolver_callback(resolver)));
        self
    }

    /// Keeps the logical index when the condition fails.
    pub fn otherwise_passthrough(mut self) -> Self {
        self.decl.passthrough = true;
        self.decl.fallback = None;
        self
    }

    /// Takes the index of the access field `fallback` when the condition fails.
    pub fn otherwise<Tag: 'static>(mut self, fallback: FieldKey<Tag, u32>) -> Self {
        self.decl.fallback = Some(FieldDesc::key(&fallback));
        self.decl.passthrough = false;
        self
    }

    /// Publishes the derived index as an access field without moving the element.
    pub fn metadata_only(mut self) -> Self {
        self.decl.metadata_only = true;
        self
    }
}

/// A named set of index derivations that its member registers run before an
/// access. Members share one type-erased plan.
///
/// The group borrows the map, not its core, for as long as it is built: the
/// registers may be used in between, and each use looks the map up through
/// its weak handle. The core is borrowed exclusively only while `install`
/// runs, when no register is used.
///
/// The group is invariant in `Ctx`: its callbacks are written for one device
/// context, and a covariant group would let a derivation reach the map of another.
///
/// ```rust,compile_fail,E0308
/// use register_framework::AccessGroup;
/// type Static = fn(&'static str);
/// type Any = fn(&str);
/// fn coerce<'a>(g: AccessGroup<'a, Static>) -> AccessGroup<'a, Any> {
///     g
/// }
/// ```
pub struct AccessGroup<'a, Ctx: 'static> {
    map: &'a mut RegisterMap<Ctx>,
    name: String,
    members: Vec<EntityRef>,
    coordinates: Vec<Coordinate>,
    derivations: Vec<DerivationDecl>,
    marker: PhantomData<fn(Ctx) -> Ctx>,
}

impl<Ctx: 'static> RegisterMap<Ctx> {
    /// Starts an access group named `name`. A name a member already runs
    /// makes `install` fail.
    pub fn access_group(&mut self, name: &str) -> Result<AccessGroup<'_, Ctx>, Error> {
        self.core.mutable_bindings()?;
        Ok(AccessGroup {
            map: self,
            name: name.to_owned(),
            members: Vec::new(),
            coordinates: Vec::new(),
            derivations: Vec::new(),
            marker: PhantomData,
        })
    }
}

impl<Ctx: 'static> AccessGroup<'_, Ctx> {
    /// Adds a register to the group.
    pub fn member<T: RegisterValue, const RANK: usize>(mut self, register: &RegView<T, Ctx, RANK>) -> Self {
        self.members.push(EntityRef::new(register));
        self
    }

    /// Publishes the element's coordinate along `dimension` as access field
    /// `key`. A key narrower than `u32` truncates the coordinate.
    pub fn coordinate<Tag: 'static, V: RegisterRaw>(mut self, key: FieldKey<Tag, V>, dimension: u8) -> Self {
        self.coordinates.push(Coordinate {
            key: FieldDesc::key(&key),
            dimension,
            identity: false,
        });
        self
    }

    /// Publishes the resolved identity as access field `key`.
    pub fn identity<Tag: 'static>(mut self, key: FieldKey<Tag, u32>) -> Self {
        self.coordinates.push(Coordinate {
            key: FieldDesc::key(&key),
            dimension: u8::MAX,
            identity: true,
        });
        self
    }

    /// Adds a derivation of the element index.
    pub fn derive(mut self, derivation: DerivationBuilder<Ctx>) -> Self {
        self.derivations.push(derivation.decl);
        self
    }

    /// Installs the group on its members.
    pub fn install(self) -> Result<(), Error> {
        let Self {
            map,
            name,
            members,
            coordinates,
            derivations,
            ..
        } = self;
        let core = map.core_mut();
        let first = coordinates.first().map(|coordinate| coordinate.key);
        let invalid = |what: &str| Error::configuration(format!("access group {name}: {what}"));
        let name = name.as_str();
        let slot_count = core.index_slots.len();
        let required: Vec<bool> = core.index_slots.iter().map(|slot| slot.required).collect();
        let result = (|| {
        let members = members.iter().map(|member| member.resolve(core)).collect::<Result<Vec<_>, _>>()?;
        let mut plan = Vec::with_capacity(derivations.len());
        for mut derivation in derivations {
            derivation.source = derivation.source.or(first);
            let Some(source) = derivation.source else {
                return Err(invalid("a derivation has no source coordinate"));
            };
            plan.push(derivation.resolve(source, core));
        }
        core.install_group(GroupSpec {
            name,
            members,
            coordinates,
            derivations: plan,
        })
        })();
        if result.is_err() {
            core.index_slots.truncate(slot_count);
            for (slot, required) in core.index_slots.iter_mut().zip(required) {
                slot.required = required;
            }
        }
        result
    }
}
