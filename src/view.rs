//! Address views and the layout compiler (C++ `detail/view_description.hpp`,
//! `address_view.hpp`, `layout/address_view.cpp`).
//!
//! Views own mapping descriptions, never register values. Empty parts are
//! transparent; a reserved part terminates decoding. Builders never fail: a
//! fault is recorded and reported when the layout is applied.

use std::any::TypeId;
use std::collections::HashMap;
use std::ptr;
use std::rc::{Rc, Weak};

use crate::callback::{pre_access_callback, shared_pre_access, try_pre_access_callback, PreAccessCallback};
use crate::decoder::{
    entity, intern_array, Binding, ElementRecord, FormulaArraySpec, FormulaDecoder, Mount, NONE, Reserve, Rules, Scope, MAX_REDIRECT_TARGETS,
};
use crate::entity::{EntityState, NodePtr, RegView};
use crate::access_info::RegAccessInfo;
use crate::map_core::{IdentityWindow, LayoutScope, MapCore};
use crate::types::*;

/// How many copies a repeated window has and how far apart they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepeatSpec {
    pub count: u64,
    pub stride_bytes: u64,
}

impl RepeatSpec {
    /// Distance between consecutive copies.
    pub const fn stride(mut self, bytes: u64) -> Self {
        self.stride_bytes = bytes;
        self
    }
}

/// A family of `count` copies of one window.
pub const fn repeat(count: u64) -> RepeatSpec {
    RepeatSpec {
        count,
        stride_bytes: 0,
    }
}

/// One register of a bundle, without its type.
#[derive(Clone)]
pub struct EntityRef {
    pub(crate) owner: Weak<MapCore>,
    pub(crate) entity: u32,
}

impl std::fmt::Debug for EntityRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EntityRef")
    }
}

impl EntityRef {
    /// Erases the type of one register.
    pub fn new<T: RegisterValue, Ctx: 'static, const RANK: usize>(register: &RegView<T, Ctx, RANK>) -> Self {
        Self {
            owner: register.owner().clone(),
            entity: register.entity_index(),
        }
    }

    pub(crate) fn from_node(owner: &Rc<MapCore>, node: NodePtr) -> Self {
        Self {
            owner: Rc::downgrade(owner),
            entity: entity(node).id,
        }
    }

    /// Node of the register inside `core`. A dangling weak handle keeps its
    /// allocation, so equal pointers always mean the same live map.
    ///
    /// This must not upgrade the handle: the layout compiler and `install`
    /// call it while they hold the map's only mutable borrow.
    pub(crate) fn resolve(&self, core: &MapCore) -> Result<NodePtr, Error> {
        if !self.owner.ptr_eq(&core.self_ref) {
            return Err(Error::configuration("cross-map entity"));
        }
        core.arena.node(self.entity).ok_or_else(|| Error::configuration("register handle expired"))
    }

    fn with_entity<R>(&self, f: impl FnOnce(&EntityState) -> R) -> R {
        let owner = self.owner.upgrade().unwrap_or_else(|| panic!("register handle expired"));
        let node = owner.arena.get(self.entity).unwrap_or_else(|| panic!("register handle expired"));
        f(node)
    }

    /// Name of the entity the register belongs to: its name without the register.
    #[doc(hidden)]
    pub fn entity_name(&self) -> String {
        self.with_entity(|node| node.entity_name().to_owned())
    }

    /// Static description of the register.
    #[doc(hidden)]
    pub fn metadata(&self) -> RegisterMetadata {
        self.with_entity(EntityState::metadata)
    }

    /// Restores the reset value of the register and drops its in-flight transactions.
    #[doc(hidden)]
    pub fn reset(&self) {
        self.with_entity(EntityState::reset);
    }
}

/// Where a bundle's region starts and which registers it holds.
#[derive(Clone, Debug)]
pub struct EntityBundleInfo {
    /// Offset of the bundle region inside the map.
    pub base: u64,
    /// Name of the bundle region.
    pub name: String,
    /// Registers in declaration order.
    pub registers: Vec<EntityRef>,
}

/// A group of registers that a view maps as one unit.
pub trait EntityBundle {
    /// Region and registers of the bundle.
    fn bundle(&self) -> EntityBundleInfo;

    /// Appends the registers of the bundle to `out`, in declaration order.
    fn registers_into(&self, out: &mut Vec<EntityRef>) {
        out.extend(self.bundle().registers.iter().cloned());
    }

    /// Static description of every register of the bundle, in declaration order.
    fn metadata(&self) -> Vec<RegisterMetadata> {
        let mut registers = Vec::new();
        self.registers_into(&mut registers);
        registers.iter().map(|register| register.metadata()).collect()
    }

    /// Restores the reset value of every register of the bundle.
    fn reset(&self) {
        for register in self.bundle().registers {
            register.reset();
        }
    }
}

// ---------------------------------------------------------------------------
// Owned construction data
// ---------------------------------------------------------------------------

/// What a mapping window exposes.
#[derive(Clone)]
pub(crate) enum WindowTarget {
    /// Whole registers of one bundle, placed relative to its region.
    Bundle { nodes: Vec<EntityRef>, base: u64, name: String },
    /// Elements `[first, first + count)` of one register.
    Slice { node: EntityRef, first: u32, count: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Use {
    Container,
    Mapping,
    Reserved,
}

#[derive(Clone)]
pub(crate) enum PreAccessDecl {
    Key { id: FieldKeyId, name: &'static str },
    Inline { callback: Rc<PreAccessCallback>, context: TypeId },
}

/// Membership of one window in a repeated family.
#[derive(Clone)]
pub(crate) struct Repeat {
    /// Shared by every copy of one family.
    pub group: Rc<()>,
    pub count: u64,
    pub stride: u64,
    pub index: u64,
    pub template_offset: u64,
}

/// One window of a layout tree.
#[derive(Clone)]
pub(crate) struct ViewDescription {
    pub name: String,
    pub offset: u64,
    pub size: u64,
    pub children: Vec<ViewDescription>,
    pub use_: Use,
    pub target: Option<WindowTarget>,
    pub policy: AliasAccessPolicy,
    pub route: AccessRoute,
    pub domain: Option<(u32, IdentityRemapMode)>,
    pub resolver: Option<(FieldKeyId, &'static str)>,
    pub pre_access: Option<PreAccessDecl>,
    pub repeat: Option<Repeat>,
    pub priority: i32,
    pub fault: Option<String>,
}

impl ViewDescription {
    fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            offset: 0,
            size: 0,
            children: Vec::new(),
            use_: Use::Container,
            target: None,
            policy: AliasAccessPolicy::READ_WRITE,
            route: AccessRoute::DIRECT,
            domain: None,
            resolver: None,
            pre_access: None,
            repeat: None,
            priority: 0,
            fault: None,
        }
    }

    /// Records the first fault of a builder chain.
    fn fault(mut self, message: impl Into<String>) -> Self {
        if self.fault.is_none() {
            self.fault = Some(message.into());
        }
        self
    }

    fn with_size(mut self, size: u64) -> Self {
        self.size = size;
        self
    }

    fn with_target(mut self, target: WindowTarget) -> Self {
        if self.use_ != Use::Container {
            return self.fault("window already has an access purpose");
        }
        self.use_ = Use::Mapping;
        self.target = Some(target);
        self
    }

    fn reserved(mut self) -> Self {
        if self.use_ != Use::Container {
            return self.fault("window already has an access purpose");
        }
        self.use_ = Use::Reserved;
        self
    }

    /// Adds one child per copy; the factory sees the copy's index.
    fn sub_windows(mut self, repeat: RepeatSpec, mut factory: impl FnMut(usize) -> ViewDescription) -> Self {
        let count = repeat.count;
        if self.size == 0
            || count == 0
            || count > u32::MAX as u64
            || repeat.stride_bytes == 0
            || repeat.stride_bytes % 4 != 0
            || (count - 1) > (self.size - 1) / repeat.stride_bytes
        {
            return self.fault("invalid repeated sub_windows count/stride/span");
        }
        let group = Rc::new(());
        for index in 0..count as usize {
            let step = index as u64 * repeat.stride_bytes;
            let mut child = factory(index);
            if child.fault.is_none()
                && (child.size == 0 || child.offset > self.size - step || child.size > self.size - step - child.offset)
            {
                return self.fault(format!("repeated sub_window outside its parent: {}", child.name));
            }
            child.repeat = Some(Repeat {
                group: group.clone(),
                count,
                stride: repeat.stride_bytes,
                index: index as u64,
                template_offset: child.offset,
            });
            child.offset += step;
            self.children.push(child);
        }
        self
    }
}

/// Last `.`-separated part of a region name, without array suffixes.
fn region_name(name: &str) -> String {
    name.rsplit('.').next().unwrap_or(name).split('[').next().unwrap_or(name).to_owned()
}

/// Byte span of a register slice: from its first element to the end of its last.
fn slice_span(node: &EntityState, first: u32, count: u32) -> Result<u64, String> {
    let addresses = &node.layout.local_addresses;
    let Some(elements) = addresses.get(first as usize..first as usize + count as usize).filter(|e| !e.is_empty()) else {
        return Err("register span outside entity".to_owned());
    };
    let start = elements[0];
    let mut end = start;
    for &address in elements {
        if address < start {
            return Err("register span has addresses below its origin".to_owned());
        }
        end = end.max(address);
    }
    Ok(end - start + node.occupied())
}

// ---------------------------------------------------------------------------
// Public composition builders
// ---------------------------------------------------------------------------

/// An immutable composition of mapping windows. A view owns mapping
/// descriptions, never values.
#[derive(Clone)]
pub struct AddressView {
    window: ViewDescription,
}

impl AddressView {
    pub fn new(name: impl Into<String>, size: u64) -> Self {
        Self {
            window: ViewDescription::new(name).with_size(size),
        }
    }

    fn fault(self, message: impl Into<String>) -> Self {
        Self {
            window: self.window.fault(message),
        }
    }

    fn append(mut self, mut child: ViewDescription, offset: u64, priority: i32) -> Self {
        child.offset = offset;
        child.priority = priority;
        self.window.children.push(child);
        self
    }

    /// Maps another view at `offset`. Among overlapping windows the higher
    /// priority wins.
    pub fn map(self, target: &AddressView, offset: u64, priority: i32) -> Self {
        self.append(target.window.clone(), offset, priority)
    }

    /// Maps every register of a bundle at `offset`.
    pub fn map_entity<B: EntityBundle + ?Sized>(self, target: &B, offset: u64, priority: i32) -> Self {
        if offset >= self.window.size {
            return self.fault("view mapping offset outside view");
        }
        let bundle = target.bundle();
        let child = ViewDescription::new(region_name(&bundle.name))
            .with_size(self.window.size - offset)
            .with_target(WindowTarget::Bundle {
                nodes: bundle.registers,
                base: bundle.base,
                name: bundle.name,
            });
        self.append(child, offset, priority)
    }

    /// Maps the elements a register view exposes at `offset`.
    pub fn map_register<T: RegisterValue, Ctx: 'static, const RANK: usize>(
        self,
        target: &RegView<T, Ctx, RANK>,
        offset: u64,
        priority: i32,
    ) -> Self {
        let (first, count) = (target.base_index(), target.count());
        let size = match target.live().and_then(|core| {
            let node = target.entity_in(&core)?;
            slice_span(node, first, count).map_err(|message| Error::configuration(message))
        }) {
            Ok(size) => size,
            Err(error) => return self.fault(error.message),
        };
        let child = ViewDescription::new("REGISTER")
            .with_size(size)
            .with_target(WindowTarget::Slice { node: EntityRef::new(target), first, count });
        self.append(child, offset, priority)
    }

    /// Maps `repeat.count` copies of what `factory` builds. The factory sees
    /// the copy's index; each copy starts at offset 0 of its own window.
    pub fn map_repeat(
        self,
        name: impl Into<String>,
        offset: u64,
        repeat: RepeatSpec,
        mut factory: impl FnMut(usize) -> AddressView,
        priority: i32,
    ) -> Self {
        if repeat.count == 0 || repeat.stride_bytes == 0 || repeat.count > u64::MAX / repeat.stride_bytes {
            return self.fault("invalid repeated view span");
        }
        let span = repeat.count * repeat.stride_bytes;
        if offset > self.window.size || span > self.window.size - offset {
            return self.fault("repeated view family outside parent view");
        }
        let family = ViewDescription::new(name)
            .with_size(span)
            .sub_windows(repeat, |index| factory(index).window);
        self.append(family, offset, priority)
    }

    /// Reserves a range: accesses inside it fail to decode, whatever a lower
    /// priority maps there.
    pub fn reserve(self, offset: u64, size: u64, priority: i32) -> Self {
        self.append(ViewDescription::new("RESERVED").with_size(size).reserved(), offset, priority)
    }

    /// Runs `f` before every access through this view.
    pub fn pre_access<Ctx: 'static, F>(mut self, f: F) -> Self
    where
        F: Fn(&mut Ctx, &RegAccessInfo) + 'static,
    {
        if self.window.pre_access.is_some() {
            return self.fault("view pre_access already declared");
        }
        self.window.pre_access = Some(PreAccessDecl::Inline { callback: Rc::new(pre_access_callback(f)), context: TypeId::of::<Ctx>() });
        self
    }

    /// Runs a hook that may fail before every access through this view.
    pub fn try_pre_access<Ctx: 'static, F>(mut self, f: F) -> Self
    where
        F: Fn(&mut Ctx, &RegAccessInfo) -> Result<(), Error> + 'static,
    {
        if self.window.pre_access.is_some() {
            return self.fault("view pre_access already declared");
        }
        self.window.pre_access = Some(PreAccessDecl::Inline { callback: Rc::new(try_pre_access_callback(f)), context: TypeId::of::<Ctx>() });
        self
    }

    /// Runs the hook bound to `key` on the map before every access through this view.
    pub fn using_pre_access<Tag: 'static>(mut self, key: PreAccessKey<Tag>) -> Self {
        if self.window.pre_access.is_some() {
            return self.fault("view pre_access already declared");
        }
        self.window.pre_access = Some(PreAccessDecl::Key {
            id: key.id(),
            name: key.name,
        });
        self
    }

    pub fn read_only_ignore_writes(mut self) -> Self {
        self.window.policy = AliasAccessPolicy::READ_ONLY_IGNORE_WRITES;
        self
    }

    pub fn read_only_error_writes(mut self) -> Self {
        self.window.policy = AliasAccessPolicy::READ_ONLY_ERROR_WRITES;
        self
    }

    pub fn write_only_ignore_reads(mut self) -> Self {
        self.window.policy = AliasAccessPolicy::WRITE_ONLY_IGNORE_READS;
        self
    }

    pub fn write_only_error_reads(mut self) -> Self {
        self.window.policy = AliasAccessPolicy::WRITE_ONLY_ERROR_READS;
        self
    }

    /// Applies an explicit read/write permission.
    pub fn access_policy(mut self, policy: AliasAccessPolicy) -> Self {
        self.window.policy = policy;
        self
    }

    /// Tags accesses as coming from a virtual function of a physical one.
    pub fn vf_to_pf(mut self) -> Self {
        self.window.route = AccessRoute::vf_to_pf(0);
        self
    }

    /// Tags accesses as coming from a physical function of a virtual one.
    pub fn pf_to_vf(mut self) -> Self {
        self.window.route = AccessRoute::pf_to_vf(0);
        self
    }

    /// Tags accesses as coming from virtual function `instance` of another one.
    pub fn vf_to_vf(mut self, instance: u32) -> Self {
        self.window.route = AccessRoute::vf_to_vf(instance);
        self
    }

    /// Tags accesses as coming from physical function `instance` of another one.
    pub fn pf_to_pf(mut self, instance: u32) -> Self {
        self.window.route = AccessRoute::pf_to_pf(instance);
        self
    }

    /// Resolves the instance of each access through this view: `domain`
    /// selects the identity family, `mode` what the resolved identity does.
    pub fn identity(mut self, domain: u32, mode: IdentityRemapMode) -> Self {
        self.window.domain = Some((domain, mode));
        self
    }

    /// Resolves identities of this view through the resolver bound to `key`.
    pub fn using_resolver<Tag: 'static>(mut self, key: FieldKey<Tag, u32>) -> Self {
        self.window.resolver = Some((key.id(), key.name));
        self
    }
}

/// A view of `size` bytes.
pub fn view(name: impl Into<String>, size: u64) -> AddressView {
    AddressView::new(name, size)
}

/// Several guest entrances sharing one set of registers.
#[derive(Clone)]
pub struct AddressSpace {
    root: ViewDescription,
}

impl AddressSpace {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            root: ViewDescription::new(name),
        }
    }

    pub(crate) fn root(&self) -> &ViewDescription {
        &self.root
    }

    /// Places a view at guest `base`. Among overlapping views the higher
    /// priority wins; a view's holes are transparent to lower priorities.
    pub fn map(mut self, target: &AddressView, base: u64, priority: i32) -> Self {
        let mut child = target.window.clone();
        child.offset = base;
        child.priority = priority;
        self.root.children.push(child);
        self
    }

    /// Places `repeat.count` copies of a view; the factory sees the copy's index.
    pub fn map_repeat(
        mut self,
        name: impl Into<String>,
        base: u64,
        repeat: RepeatSpec,
        mut factory: impl FnMut(usize) -> AddressView,
        priority: i32,
    ) -> Self {
        if repeat.count == 0 || repeat.stride_bytes == 0 || repeat.count > u64::MAX / repeat.stride_bytes {
            return Self {
                root: self.root.fault("invalid repeated view span"),
            };
        }
        let mut family = ViewDescription::new(name).with_size(repeat.count * repeat.stride_bytes);
        family.offset = base;
        family.priority = priority;
        family = family.sub_windows(repeat, |index| factory(index).window);
        self.root.children.push(family);
        self
    }
}

/// An address space whose root is `name`.
pub fn address_space(name: impl Into<String>) -> AddressSpace {
    AddressSpace::new(name)
}

// ---------------------------------------------------------------------------
// Layout compiler
// ---------------------------------------------------------------------------

/// A flattened window with its resolved placement.
struct Flat<'r> {
    window: &'r ViewDescription,
    base: u64,
    parent: Option<usize>,
    name: String,
    instance: Option<u32>,
    route: AccessRoute,
    family: Option<(u64, u64, u64, u64)>,
    /// `(node, element, offset inside the window)`.
    elements: Vec<(NodePtr, u32, u64)>,
}

/// Canonical placement of one register's elements.
struct Canonical {
    addresses: Vec<u64>,
    mapped: Vec<bool>,
    /// Window that first mapped each element.
    owners: Vec<Option<usize>>,
}

/// Flattens a view tree into windows, then hands scopes, mounts, bindings and
/// identity families to the decoder.
struct ViewCompiler<'c, 'r> {
    core: &'c mut MapCore,
    flat: Vec<Flat<'r>>,
    canonical: HashMap<NodePtr, Canonical>,
    groups: HashMap<*const (), usize>,
}

fn fits(offset: u64, size: u64, parent: u64) -> bool {
    size != 0 && offset <= parent && size <= parent - offset
}

/// `parent.name`, or whichever of the two is not empty.
fn join_name(parent: &str, name: &str) -> String {
    if parent.is_empty() || name.is_empty() {
        return format!("{parent}{name}");
    }
    format!("{parent}.{name}")
}

fn path(parent: &str, window: &ViewDescription) -> String {
    let mut out = join_name(parent, &window.name);
    if let Some(repeat) = &window.repeat {
        out.push_str(&format!("[{}]", repeat.index));
    }
    out
}

fn declaration(name: &str, base: u64, size: u64) -> String {
    format!("{name} at 0x{base:x}, size 0x{size:x}")
}

/// Whether two windows of one repeated family declare the same thing.
fn same_shape(a: &ViewDescription, b: &ViewDescription) -> bool {
    let offset = |w: &ViewDescription| w.repeat.as_ref().map_or(w.offset, |repeat| repeat.template_offset);
    let key_id = |decl: &Option<PreAccessDecl>| match decl {
        Some(PreAccessDecl::Key { id, .. }) => Some(*id),
        Some(_) => None,
        None => None,
    };
    let inline = |decl: &Option<PreAccessDecl>| matches!(decl, Some(PreAccessDecl::Inline { .. }));
    let repeat = |w: &ViewDescription| w.repeat.as_ref().map(|repeat| (repeat.count, repeat.stride));
    if a.name != b.name
        || a.size != b.size
        || offset(a) != offset(b)
        || a.use_ != b.use_
        || a.domain != b.domain
        || a.resolver.map(|resolver| resolver.0) != b.resolver.map(|resolver| resolver.0)
        || key_id(&a.pre_access) != key_id(&b.pre_access)
        || inline(&a.pre_access) != inline(&b.pre_access)
        || a.route != b.route
        || a.children.len() != b.children.len()
        || a.priority != b.priority
        || repeat(a) != repeat(b)
        || a.policy != b.policy
    {
        return false;
    }
    a.children.iter().zip(&b.children).all(|(x, y)| same_shape(x, y))
}

/// Applies an address space to a map. `implicit_root` marks the automatic
/// root view, which maps every register at its own offset.
pub(crate) fn compile_layout(core: &mut MapCore, root: &ViewDescription, implicit_root: bool, rules: Rules) -> Result<(), Error> {
    let (pre_slots, pre_chains) = (core.pre_slots.len(), core.pre_chains.len());
    let required: Vec<bool> = core.pre_slots.iter().map(|slot| slot.required).collect();
    let result = compile_layout_inner(core, root, implicit_root, rules);
    if result.is_err() {
        core.pre_slots.truncate(pre_slots);
        core.pre_chains.truncate(pre_chains);
        for (slot, required) in core.pre_slots.iter_mut().zip(required) {
            slot.required = required;
        }
    }
    result
}

fn compile_layout_inner(core: &mut MapCore, root: &ViewDescription, implicit_root: bool, rules: Rules) -> Result<(), Error> {
    core.mutable_layout()?;
    let size = core.size;
    let prefix = core.name_prefix.clone();
    let bounded = ViewDescription {
        size,
        ..root.clone()
    };
    let mut compiler = ViewCompiler {
        core,
        flat: Vec::new(),
        canonical: HashMap::new(),
        groups: HashMap::new(),
    };
    compiler.flatten(&bounded, 0, size, None, &prefix, None, AccessRoute::DIRECT, None)?;
    compiler.compile(implicit_root, rules)
}

/// Installs the default layout: one root window mapping every register at its
/// own offset.
pub(crate) fn install_default_layout(core: &mut MapCore) -> Result<(), Error> {
    let size = core.size;
    let nodes: Vec<EntityRef> = core.nodes().map(|node| EntityRef {
        owner: core.self_ref.clone(),
        entity: entity(node).id,
    }).collect();
    let name = if core.name_prefix.is_empty() {
        "<map>"
    } else {
        core.name_prefix.as_str()
    };
    let mut root = ViewDescription::new(name).with_size(size);
    // A map without registers keeps a root that maps nothing.
    if !nodes.is_empty() {
        root.use_ = Use::Mapping;
        root.target = Some(WindowTarget::Bundle {
            nodes,
            base: 0,
            name: core.name_prefix.clone(),
        });
    }
    compile_layout(core, &root, true, Rules::Dynamic)
}

impl<'c, 'r> ViewCompiler<'c, 'r> {
    fn canonical(&mut self, node: NodePtr) -> &mut Canonical {
        self.canonical.entry(node).or_insert_with(|| {
            let layout = &entity(node).layout;
            Canonical {
                addresses: layout.mapped_addresses.to_vec(),
                mapped: layout.element_mapped.to_vec(),
                owners: vec![None; layout.mapped_addresses.len()],
            }
        })
    }

    fn flatten(
        &mut self,
        w: &'r ViewDescription,
        parent_base: u64,
        parent_size: u64,
        parent: Option<usize>,
        parent_name: &str,
        mut instance: Option<u32>,
        mut route: AccessRoute,
        parent_family: Option<(u64, u64, u64, u64)>,
    ) -> Result<(), Error> {
        let fail = |message: String| Error::configuration(message);
        let name = path(parent_name, w);
        if let Some(fault) = &w.fault {
            return Err(fail(format!("{name}: {fault}")));
        }
        if w.name.is_empty() || w.offset % 4 != 0 || w.size % 4 != 0 || !fits(w.offset, w.size, parent_size) {
            return Err(fail(format!(
                "invalid/out-of-parent view: {}; parent base 0x{parent_base:x} size 0x{parent_size:x}",
                declaration(&name, parent_base.wrapping_add(w.offset), w.size)
            )));
        }
        if w.resolver.is_some() && w.domain.is_none() {
            return Err(fail(format!("using_resolver requires view.identity(domain): {name}")));
        }
        if w.use_ == Use::Reserved && !w.children.is_empty() {
            return Err(fail(format!("reserved window cannot contain children: {name}")));
        }
        let base = parent_base + w.offset;
        let name = if parent.is_none() && w.name == self.core.name_prefix {
            w.name.clone()
        } else {
            name
        };
        let family = if let Some(repeat) = &w.repeat {
            instance = Some(repeat.index as u32);
            Some((repeat.count, repeat.stride, repeat.index, base - repeat.index * repeat.stride))
        } else {
            parent_family
        };
        if route.is_direct() {
            route = w.route;
        }
        let id = self.flat.len();
        self.flat.push(Flat {
            window: w,
            base,
            parent,
            name,
            instance,
            route,
            family,
            elements: Vec::new(),
        });
        if w.use_ == Use::Mapping {
            self.target(id)?;
        }
        if let Some(repeat) = &w.repeat {
            let group = Rc::as_ptr(&repeat.group);
            match self.groups.get(&group) {
                Some(&first) => {
                    let first = &self.flat[first];
                    if !same_shape(first.window, w) {
                        return Err(fail(format!(
                            "repeated windows must have the same sub-window geometry, policies and route declarations:\n  {}\n  {}",
                            declaration(&first.name, first.base, first.window.size),
                            declaration(&self.flat[id].name, base, w.size)
                        )));
                    }
                }
                None => {
                    self.groups.insert(group, id);
                }
            }
        }
        for child in &w.children {
            if !fits(child.offset, child.size, w.size) {
                return Err(fail(format!(
                    "child outside view:\n  {}\n  parent: {}",
                    declaration(&path(&self.flat[id].name, child), base + child.offset, child.size),
                    declaration(&self.flat[id].name, base, w.size)
                )));
            }
        }
        let name = self.flat[id].name.clone();
        for child in &w.children {
            self.flatten(child, base, w.size, Some(id), &name, instance, route, family)?;
        }
        Ok(())
    }

    /// Lists the register elements a mapping window exposes, with their
    /// offsets from the window's base.
    fn target(&mut self, id: usize) -> Result<(), Error> {
        let fail = |message: String| Error::configuration(message);
        let size = self.flat[id].window.size;
        let name = self.flat[id].name.clone();
        let mut spans: Vec<(NodePtr, u32, u32)> = Vec::new();
        let origin = match self.flat[id].window.target.as_ref().expect("a mapping has a target") {
            WindowTarget::Bundle { nodes, base, .. } => {
                if nodes.is_empty() {
                    return Err(fail(format!("cannot map an empty entity group: {name}")));
                }
                for node in nodes {
                    let node = node.resolve(self.core).map_err(|error| fail(format!("{}: {name}", error.message)))?;
                    spans.push((node, 0, entity(node).element_count()));
                }
                *base
            }
            WindowTarget::Slice { node, first, count } => {
                let node = node.resolve(self.core).map_err(|error| fail(format!("{}: {name}", error.message)))?;
                let total = entity(node).element_count();
                if *count == 0 || *first >= total || *count > total - *first {
                    return Err(fail(format!("invalid empty/out-of-range mapped register span: {name}")));
                }
                spans.push((node, *first, *count));
                entity(node).layout.local_addresses[*first as usize]
            }
        };
        let base = self.flat[id].base;
        let mut extent = 0;
        let mut elements = Vec::new();
        for (node, first, count) in spans {
            let register = entity(node);
            for (element, address) in (first..first + count).map(|element| (element, register.layout.local_addresses[element as usize])) {
                if address < origin || !fits(address - origin, register.occupied(), size) {
                    return Err(fail(format!(
                        "mapped entity outside view (entity range uses its local offsets): {}; {} at 0x{address:x}, width 0x{:x}",
                        declaration(&name, base, size),
                        register.name,
                        register.occupied()
                    )));
                }
                elements.push((node, element, address - origin));
                extent = extent.max(address - origin + register.occupied());
            }
        }
        if matches!(self.flat[id].window.target, Some(WindowTarget::Slice { .. })) && extent != size {
            return Err(fail(format!("mapped register span differs from view span: {name}")));
        }
        self.flat[id].elements = elements;
        Ok(())
    }

    /// Resolves the static layout: canonical addresses, identity families,
    /// hook chains, scopes, mounts and reserves.
    fn compile(mut self, implicit_root: bool, rules: Rules) -> Result<(), Error> {
        let fail = |message: String| Error::configuration(message);
        if self.core.formula.is_some()
            || (!implicit_root && self.core.entities().any(|node| node.layout.mapped))
        {
            return Err(fail("AddressSpace requires a fresh storage-only entity map".to_owned()));
        }
        let count = self.flat.len();
        // The first mapping of an element fixes its canonical address.
        for id in 0..count {
            let base = self.flat[id].base;
            for k in 0..self.flat[id].elements.len() {
                let (node, element, offset) = self.flat[id].elements[k];
                let canonical = self.canonical(node);
                let element = element as usize;
                if !canonical.mapped[element] {
                    canonical.addresses[element] = base + offset;
                    canonical.mapped[element] = true;
                    canonical.owners[element] = Some(id);
                }
            }
        }
        struct Identity {
            window: IdentityWindow,
            resolver: Option<(FieldKeyId, &'static str)>,
        }
        let mut identities: Vec<Identity> = Vec::new();
        let mut identity_for: Vec<Option<usize>> = vec![None; count];
        for id in 0..count {
            let flat = &self.flat[id];
            identity_for[id] = flat.parent.and_then(|parent| identity_for[parent]);
            let Some((domain, mode)) = flat.window.domain else { continue };
            if identity_for[id].is_some() {
                return Err(fail(format!(
                    "nested identity transforms are not supported in one view path: {}",
                    flat.name
                )));
            }
            // Every copy of a repeated family shares one window family.
            let (copies, stride, index, family_base) = flat.family.unwrap_or((1, flat.window.size, 0, flat.base));
            let window = IdentityWindow {
                base: family_base,
                count: copies as u32,
                stride,
                aperture_size: flat.window.size,
                region_offset: flat.base - (family_base + index * stride),
                region_size: flat.window.size,
                domain,
                mode,
                name: flat.name.clone(),
                resolver: None,
            };
            // Sibling identity views of one family sit at different offsets:
            // each is a window of its own, or only the first would redirect.
            let known = identities.iter().position(|family| {
                let w = &family.window;
                w.base == window.base
                    && w.region_offset == window.region_offset
                    && w.count == window.count
                    && w.stride == stride
                    && w.aperture_size == window.aperture_size
                    && w.domain == domain
                    && w.mode == mode
                    && family.resolver == flat.window.resolver
            });
            identity_for[id] = Some(match known {
                Some(index) => index,
                None => {
                    identities.push(Identity {
                        window,
                        resolver: flat.window.resolver,
                    });
                    identities.len() - 1
                }
            });
        }
        // A view's hook chain is its parent's chain plus its own step.
        let mut pre_for: Vec<Option<u32>> = vec![None; count];
        for id in 0..count {
            let parent_chain = self.flat[id].parent.and_then(|parent| pre_for[parent]);
            pre_for[id] = parent_chain;
            let slot = match &self.flat[id].window.pre_access {
                Some(PreAccessDecl::Key { id: key, name }) => {
                    let slot = self.core.pre_access_slot(*key, *name);
                    self.core.require_pre_slot(slot);
                    Some(slot)
                }
                Some(PreAccessDecl::Inline { callback, context }) => {
                    if *context != self.core.context_type {
                        return Err(fail("view pre_access context differs from its map".to_owned()));
                    }
                    Some(self.core.add_pre_access_slot("inline", Some(shared_pre_access(callback.clone()))))
                }
                None => None,
            };
            if let Some(slot) = slot {
                pre_for[id] = Some(self.core.push_pre_chain(parent_chain, slot, self.flat[id].name.clone()));
            }
        }
        self.core.layout_scopes = self
            .flat
            .iter()
            .map(|flat| LayoutScope {
                base: flat.base,
                size: flat.window.size,
                name: flat.name.clone(),
                parent: flat.parent,
                reserved: flat.window.use_ == Use::Reserved,
                priority: flat.window.priority,
                repeat: flat.window.repeat.as_ref().map(|repeat| (repeat.count, repeat.stride, repeat.index)),
                target: flat.window.target.as_ref().map(|target| {
                    let (name, node) = match target {
                        WindowTarget::Bundle { nodes, name, .. } if !nodes.is_empty() => {
                            (name.clone(), nodes[0].resolve(self.core).expect("validated mapping"))
                        }
                        WindowTarget::Bundle { .. } => ("".to_owned(), ptr::null_mut()),
                        WindowTarget::Slice { node, .. } => {
                            let node = node.resolve(self.core).expect("validated mapping");
                            let register = entity(node);
                            (register.name.clone(), node)
                        }
                    };
                    let reset = if node.is_null() {
                        ResetScope::GLOBAL.kind
                    } else {
                        entity(node).reset_scope.kind
                    };
                    (name, reset)
                }),
            })
            .collect();
        let mut effective = vec![AliasAccessPolicy::READ_WRITE; count];
        let mut outer_priority = vec![0i32; count];
        for id in 0..count {
            let (window, parent) = (self.flat[id].window, self.flat[id].parent);
            effective[id] = parent.map_or(window.policy, |parent| window.policy.intersect(effective[parent]));
            outer_priority[id] = if window.priority != 0 {
                window.priority
            } else {
                parent.map_or(0, |parent| outer_priority[parent])
            };
        }
        let identity_base = self.core.identities.len();
        let mut scopes = Vec::with_capacity(count);
        for id in 0..count {
            let flat = &self.flat[id];
            let identity = identity_for[id].map_or(NONE, |index| index as u32);
            scopes.push(Scope {
                parent: flat.parent.map_or(NONE, |parent| parent as u32),
                base: flat.base,
                size: flat.window.size,
                priority: outer_priority[id],
                outer_priority: outer_priority[id],
                instance: flat.instance,
                route: flat.route,
                policy: effective[id],
                pre_access: pre_for[id],
                identity,
                preserve_identity_view: identity != NONE
                    && identities[identity as usize].window.count as u64 <= MAX_REDIRECT_TARGETS,
                name: Rc::from(flat.name.as_str()),
            });
        }
        let (mut bindings, mut arrays, mut mounts, mut reserves) = (
            Vec::<Binding>::new(),
            Vec::<FormulaArraySpec>::new(),
            Vec::<Mount>::new(),
            Vec::<Reserve>::new(),
        );
        let mut binding_for: HashMap<(NodePtr, u64, u32), u32> = HashMap::new();
        for id in 0..count {
            let flat = &self.flat[id];
            if flat.window.use_ == Use::Reserved {
                flat.base
                    .checked_add(flat.window.size)
                    .ok_or_else(|| fail("formula layout: reserve range overflow".to_owned()))?;
                reserves.push(Reserve {
                    base: flat.base,
                    end: flat.base + flat.window.size,
                    scope: id as u32,
                });
                continue;
            }
            // One mount per maximal run of one register's elements.
            let mut k = 0;
            while k < flat.elements.len() {
                let node = flat.elements[k].0;
                let mut j = k + 1;
                while j < flat.elements.len() && flat.elements[j].0 == node {
                    j += 1;
                }
                self.emit_segment(id, k, j, &mut bindings, &mut binding_for, &mut arrays, &mut mounts)?;
                k = j;
            }
        }
        let (decoder, warnings) =
            FormulaDecoder::install(scopes, mounts, bindings, arrays, reserves, identity_base, implicit_root, rules)?;
        let ViewCompiler {
            core,
            flat,
            canonical,
            ..
        } = self;
        // Storage keeps its identity; canonical addresses and display names
        // follow the first view that mapped each element.
        for (node, canonical) in canonical {
            let id = entity(node).id;
            let layout = &mut core.arena.get_mut(id).expect("mapped entity exists").layout;
            for (element, (owner, address)) in canonical.owners.iter().zip(&canonical.addresses).enumerate() {
                if let Some(owner) = owner {
                    layout.mapped_addresses[element] = *address;
                    layout.layout_scope = *owner;
                    layout.display_name = flat[*owner].name.clone();
                }
            }
            layout.element_mapped = canonical.mapped.into_boxed_slice();
            layout.mapped = true;
        }
        for family in identities {
            core.bind_identity_window(family.window, family.resolver);
        }
        core.compiled_names = flat.iter().map(|window| Rc::from(window.name.as_str())).collect();
        core.warnings = warnings;
        core.formula = Some(decoder);
        Ok(())
    }

    /// Emits one mount for `elements[k..j]`, a run of one register's elements.
    /// The mount describes the whole run with one shared shape: the register's
    /// own lattice, a rank-1 stride, or a sorted record table.
    #[allow(clippy::too_many_arguments)]
    fn emit_segment(
        &self,
        id: usize,
        k: usize,
        j: usize,
        bindings: &mut Vec<Binding>,
        binding_for: &mut HashMap<(NodePtr, u64, u32), u32>,
        arrays: &mut Vec<FormulaArraySpec>,
        mounts: &mut Vec<Mount>,
    ) -> Result<(), Error> {
        let fail = |message: String| Error::configuration(message);
        let flat = &self.flat[id];
        let elements = &flat.elements[k..j];
        let (node, first_index, first_offset) = elements[0];
        let (base, name) = (flat.base, flat.name.clone());
        let register = entity(node);
        let occupied = register.occupied() as u32;
        let count = elements.len() as u32;
        let first = base + first_offset;
        let origin = self.canonical[&node].addresses[first_index as usize];
        // Canonical addresses must move in lockstep with the view offsets,
        // or the shape cannot describe them.
        let canonical_ok = elements.iter().all(|&(_, index, offset)| {
            match (self.canonical[&node].addresses[index as usize].checked_sub(origin), offset.checked_sub(first_offset)) {
                (Some(canonical), Some(mapped)) => canonical == mapped,
                _ => false,
            }
        });
        let mut spec = FormulaArraySpec::empty(count, occupied, 0);
        let mut decodable = false;
        if count == 1 {
            spec.span = occupied as u64;
            decodable = true;
        } else if canonical_ok {
            let local = &register.layout.local_addresses;
            let whole = count == register.element_count()
                && first_index == 0
                && elements.iter().enumerate().all(|(m, &(_, index, offset))| {
                    index as usize == m && offset - first_offset == local[m] - local[0]
                });
            if whole {
                spec = FormulaArraySpec::of_entity(register)?;
                decodable = true;
            } else {
                // Rank-1 slice: a constant stride between consecutive elements.
                let stride = elements[1].2.checked_sub(first_offset).ok_or_else(|| fail("descending register slice".to_owned()))?;
                let affine = stride >= occupied as u64 && elements.windows(2).all(|pair| {
                    pair[1].2.checked_sub(pair[0].2) == Some(stride)
                });
                if affine {
                    spec = FormulaArraySpec::affine(count, occupied, stride);
                    decodable = true;
                }
            }
        }
        if !decodable {
            // General fallback: one sorted record table, still a single mount.
            if count > 1 << 20 {
                return Err(fail(format!(
                    "view maps a non-arithmetic register shape with more than 1048576 elements: {name}"
                )));
            }
            let records = elements
                .iter()
                .enumerate()
                .map(|(m, &(_, _, offset))| ElementRecord {
                    offset: offset - first_offset,
                    linear: m as u32,
                })
                .collect();
            spec = FormulaArraySpec::table(count, occupied, records)
                .map_err(|error| fail(format!("view maps one declaration onto the same bytes twice: {name}: {error}")))?;
        }
        let span = spec.span;
        let array = intern_array(spec, arrays);
        let binding = match binding_for.get(&(node, origin, first_index)) {
            Some(&binding) => binding,
            None => {
                let binding = bindings.len() as u32;
                bindings.push(Binding::new(node, origin, first_index));
                binding_for.insert((node, origin, first_index), binding);
                binding
            }
        };
        mounts.push(Mount {
            base: first,
            end: first + span,
            binding,
            scope: id as u32,
            array,
        });
        Ok(())
    }
}
