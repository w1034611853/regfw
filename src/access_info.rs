//! Access context handed to callbacks (C++ `RegAccessInfo`, `detail/access_frames.hpp`).
//!
//! MMIO keeps two sizes of context. [`ScalarAccessFrame`] is the small frame
//! the fast paths carry; [`RegAccessInfo`] is assembled from it only when a
//! callback or hook actually receives it. Access fields borrow scratch owned
//! by their individual access frame; cloning an info owns its records.

use std::any::TypeId;
use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::ptr::NonNull;

use crate::decoder::MountContext;
use crate::types::*;

/// One named value an access group attached to an access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredField {
    pub key: FieldKeyId,
    pub name: &'static str,
    pub value: RegData,
    /// Array dimension the value is a coordinate of, when it is one.
    pub dimension: Option<u8>,
}

pub(crate) const EMPTY_FIELD: StoredField = StoredField {
    key: TypeId::of::<()>(),
    name: "",
    value: 0,
    dimension: None,
};

pub(crate) type FieldArray = [StoredField; MAX_REG_ACCESS_FIELDS];

#[derive(Debug)]
enum FieldEntries {
    Detached,
    /// Per-frame scratch, valid while the access runs.
    Borrowed(*mut FieldArray),
    Owned(Box<FieldArray>),
}

/// Named values of one access.
#[derive(Debug)]
pub struct RegAccessFieldSet {
    entries: FieldEntries,
    size: usize,
}

impl RegAccessFieldSet {
    pub(crate) const EMPTY: Self = Self {
        entries: FieldEntries::Detached,
        size: 0,
    };

    pub fn len(&self) -> usize {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    pub fn get(&self, key: FieldKeyId) -> Option<&StoredField> {
        self.iter().find(|field| field.key == key)
    }

    pub fn iter(&self) -> impl Iterator<Item = &StoredField> + '_ {
        let base: *const StoredField = match &self.entries {
            FieldEntries::Borrowed(scratch) => *scratch as *const StoredField,
            FieldEntries::Owned(owned) => owned.as_ptr(),
            FieldEntries::Detached => std::ptr::null(),
        };
        // SAFETY: the first `size` entries of the borrowed or owned array are
        // initialized and stay unchanged while `self` is borrowed.
        (0..self.size).map(move |i| unsafe { &*base.add(i) })
    }

    /// Reads a field by typed key.
    pub fn read<Tag: 'static, V: RegisterRaw>(&self, key: FieldKey<Tag, V>) -> Result<V, Error> {
        self.get(key.id())
            .map(|field| V::from_reg_data(field.value))
            .ok_or_else(|| Error::device(format!("missing access field: {}", key.name)))
    }

    pub(crate) fn borrow(&mut self, scratch: *mut FieldArray) {
        self.entries = FieldEntries::Borrowed(scratch);
        self.size = 0;
    }

    fn base(&mut self) -> *mut StoredField {
        match &mut self.entries {
            FieldEntries::Borrowed(scratch) => *scratch as *mut StoredField,
            FieldEntries::Owned(owned) => owned.as_mut_ptr(),
            FieldEntries::Detached => {
                self.entries = FieldEntries::Owned(Box::new([EMPTY_FIELD; MAX_REG_ACCESS_FIELDS]));
                self.base()
            }
        }
    }

    pub(crate) fn push(&mut self, field: StoredField) {
        // SAFETY: `size` is below the array capacity.
        unsafe { *self.base().add(self.size) = field };
        self.size += 1;
    }

    /// Adds a field, or checks that a repeated key agrees with the earlier value.
    pub(crate) fn insert(
        &mut self,
        key: FieldKeyId,
        name: &'static str,
        value: RegData,
        dimension: Option<u8>,
    ) -> Result<(), Failure> {
        for i in 0..self.size {
            // SAFETY: entry `i` is initialized.
            let entry = unsafe { &mut *self.base().add(i) };
            if entry.key == key {
                if entry.value != value || (entry.dimension.is_some() && dimension.is_some() && entry.dimension != dimension) {
                    return Err(Failure::new(ErrorKind::Device, "conflicting access field: ").with_subject(name));
                }
                if entry.dimension.is_none() {
                    entry.dimension = dimension;
                }
                return Ok(());
            }
        }
        if self.size == MAX_REG_ACCESS_FIELDS {
            return Err(Failure::new(ErrorKind::Device, "access field capacity exceeded"));
        }
        self.push(StoredField {
            key,
            name,
            value,
            dimension,
        });
        Ok(())
    }
}

impl Clone for RegAccessFieldSet {
    fn clone(&self) -> Self {
        if self.size == 0 {
            return Self::EMPTY;
        }
        let mut owned = Box::new([EMPTY_FIELD; MAX_REG_ACCESS_FIELDS]);
        for (slot, field) in owned.iter_mut().zip(self.iter()) {
            *slot = *field;
        }
        Self {
            entries: FieldEntries::Owned(owned),
            size: self.size,
        }
    }
}

#[derive(Debug)]
enum WideValues {
    Borrowed(NonNull<WideAccessValues>),
    Owned(Box<WideAccessValues>),
}

impl Clone for WideValues {
    fn clone(&self) -> Self {
        Self::Owned(Box::new(self.get().clone()))
    }
}

impl WideValues {
    fn get(&self) -> &WideAccessValues {
        match self {
            // SAFETY: borrowed values live in the access frame that attached
            // them, which outlives every use of the info.
            Self::Borrowed(pointer) => unsafe { pointer.as_ref() },
            Self::Owned(values) => values,
        }
    }
}

/// Everything a callback observes about one register access. Scalar fields
/// hold the low 64 bits of wide values; [`wide`](RegAccessInfo::wide) exposes the rest.
#[derive(Clone, Debug)]
pub struct RegAccessInfo<'a> {
    pub kind: RegTransactionKind,
    /// Original bus address of the access.
    pub address: u64,
    /// Address after static view mapping, before identity remap.
    pub alias_resolved_address: u64,
    /// Address that selected the accessed register element.
    pub resolved_address: u64,
    pub size: u8,
    /// Byte offset of this access inside the register.
    pub internal_byte_offset: u8,
    pub request_index: RegElementIndex,
    pub index: RegElementIndex,
    /// Raw value as seen on the bus.
    pub raw_data: RegData,
    /// `raw_data` placed at `internal_byte_offset`.
    pub bus_data: RegData,
    /// Bits of the register this access covers.
    pub bus_mask: RegData,
    pub stored_before: RegData,
    pub stored_after: RegData,
    pub register_width_bits: u32,
    wide_values: Option<WideValues>,
    pub route: AccessRoute,
    pub alias_access_policy: AliasAccessPolicy,
    pub source_instance: Option<u32>,
    pub(crate) identity: Option<AccessIdentity>,
    pub access_group: &'a str,
    /// View path that selected the access. The original bus address stays in `address`.
    pub view_path: &'a str,
    pub index_fields: RegAccessFieldSet,
    pub mapped_fields: RegAccessFieldSet,
    pub is_alias: bool,
}

impl<'a> RegAccessInfo<'a> {
    pub(crate) fn empty() -> Self {
        Self {
            kind: RegTransactionKind::Read,
            address: 0,
            alias_resolved_address: 0,
            resolved_address: 0,
            size: 0,
            internal_byte_offset: 0,
            request_index: RegElementIndex::SCALAR,
            index: RegElementIndex::SCALAR,
            raw_data: 0,
            bus_data: 0,
            bus_mask: 0,
            stored_before: 0,
            stored_after: 0,
            register_width_bits: 0,
            wide_values: None,
            route: AccessRoute::DIRECT,
            alias_access_policy: AliasAccessPolicy::READ_WRITE,
            source_instance: None,
            identity: None,
            access_group: "",
            view_path: "",
            index_fields: RegAccessFieldSet::EMPTY,
            mapped_fields: RegAccessFieldSet::EMPTY,
            is_alias: false,
        }
    }

    #[inline(always)]
    pub fn is_wide(&self) -> bool {
        self.register_width_bits > 64
    }

    /// Full values of a wide register access.
    #[inline(always)]
    pub fn wide(&self) -> Option<&WideAccessValues> {
        self.is_wide().then(|| self.wide_values.as_ref().map(WideValues::get)).flatten()
    }

    /// Full values of an access that prepared them.
    pub(crate) fn wide_values(&self) -> &WideAccessValues {
        self.wide_values.as_ref().expect("wide values prepared").get()
    }

    /// Full values of an access that prepared them, for a short update that
    /// runs no user code.
    pub(crate) fn wide_values_mut(&mut self) -> &mut WideAccessValues {
        match self.wide_values.as_mut().expect("wide values attached") {
            WideValues::Borrowed(pointer) => {
                // SAFETY: mutation happens only between immutable callback projections.
                unsafe { pointer.as_mut() }
            }
            WideValues::Owned(values) => values,
        }
    }

    /// Borrows the wide values of an access; the caller owns the storage.
    pub(crate) fn attach_wide(&mut self, values: &mut MaybeUninit<WideAccessValues>) {
        // SAFETY: `transaction_values` initializes the record before any read.
        self.wide_values = Some(WideValues::Borrowed(unsafe { NonNull::new_unchecked(values.as_mut_ptr()) }));
    }

    /// Replaces the full values of an access that owns or borrowed storage.
    pub(crate) fn write_wide_values(&mut self, new: WideAccessValues) {
        match self.wide_values.as_mut().expect("wide values attached") {
            WideValues::Borrowed(pointer) => {
                // SAFETY: the pointer names this access's writable, possibly uninitialized slot.
                unsafe { pointer.as_ptr().write(new) };
            }
            WideValues::Owned(values) => **values = new,
        }
    }

    #[inline(always)]
    pub fn is_read(&self) -> bool {
        matches!(self.kind, RegTransactionKind::Read)
    }

    #[inline(always)]
    pub fn is_write(&self) -> bool {
        matches!(self.kind, RegTransactionKind::Write)
    }

    #[inline(always)]
    pub fn has_identity(&self) -> bool {
        self.identity.is_some()
    }

    #[inline(always)]
    pub fn is_identity_domain(&self, domain: u32) -> bool {
        self.identity.map_or(false, |identity| identity.domain == domain)
    }

    pub fn request_identity(&self) -> Option<u32> {
        self.identity.map(|identity| identity.request_id)
    }

    pub fn resolved_identity(&self) -> Option<u32> {
        self.identity.map(|identity| identity.resolved_id)
    }

    pub fn identity_domain(&self) -> Option<u32> {
        self.identity.map(|identity| identity.domain)
    }

    pub fn identity_mode(&self) -> Option<IdentityRemapMode> {
        self.identity.map(|identity| identity.mode)
    }

    pub fn identity_source(&self) -> Option<IdentityAddressSource> {
        self.identity.map(|identity| identity.source)
    }

    /// The request identity when an identity window applied, else the source instance.
    #[inline(always)]
    pub fn request_id_or_instance(&self) -> Option<u32> {
        self.identity
            .map(|identity| identity.request_id)
            .or(self.source_instance)
    }

    #[inline(always)]
    pub fn was_identity_remapped(&self) -> bool {
        self.identity.map_or(false, |identity| identity.was_remapped())
    }

    pub fn index_as<Tag: 'static, V: RegisterRaw>(&self, key: FieldKey<Tag, V>) -> Result<V, Error> {
        self.index_fields.read(key)
    }

    pub fn mapped_as<Tag: 'static, V: RegisterRaw>(&self, key: FieldKey<Tag, V>) -> Result<V, Error> {
        self.mapped_fields.read(key)
    }
}

/// [`RegAccessInfo`] of a rank `RANK` register: the indices are typed.
#[derive(Clone, Copy, Debug)]
pub struct TypedRegAccessInfo<'a, const RANK: usize> {
    pub raw: &'a RegAccessInfo<'a>,
    pub request_index: TypedRegElementIndex<'a, RANK>,
    pub index: TypedRegElementIndex<'a, RANK>,
}

impl<'a, const RANK: usize> TypedRegAccessInfo<'a, RANK> {
    /// Checks that the accessed register has rank `RANK`.
    pub fn new(raw: &'a RegAccessInfo<'a>) -> Result<Self, Error> {
        Ok(Self {
            raw,
            request_index: TypedRegElementIndex::new(&raw.request_index)?,
            index: TypedRegElementIndex::new(&raw.index)?,
        })
    }

    /// For info the framework created for a register of rank `RANK`.
    #[inline(always)]
    pub(crate) fn trusted(raw: &'a RegAccessInfo<'a>) -> Self {
        Self {
            raw,
            request_index: TypedRegElementIndex::trusted(&raw.request_index),
            index: TypedRegElementIndex::trusted(&raw.index),
        }
    }
}

impl<'a, const RANK: usize> Deref for TypedRegAccessInfo<'a, RANK> {
    type Target = RegAccessInfo<'a>;
    #[inline(always)]
    fn deref(&self) -> &RegAccessInfo<'a> {
        self.raw
    }
}

// ---------------------------------------------------------------------------
// Scalar access frames
// ---------------------------------------------------------------------------

/// Bus address and pre-read value of a scalar read, without access fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarReadContext {
    pub address: u64,
    pub resolved_address: u64,
    pub linear: u32,
    pub before: RegData,
}

impl ScalarReadContext {
    pub(crate) fn from_info(info: &RegAccessInfo<'_>) -> Self {
        Self {
            address: info.address,
            resolved_address: info.resolved_address,
            linear: info.index.linear(),
            before: info.stored_before,
        }
    }
}

/// Field buffers owned by one access frame, keeping nested dispatch disjoint.
pub(crate) struct AccessScratch {
    pub index: MaybeUninit<FieldArray>,
    pub mapped: MaybeUninit<FieldArray>,
}

impl AccessScratch {
    pub(crate) const fn new() -> Self {
        Self {
            index: MaybeUninit::uninit(),
            mapped: MaybeUninit::uninit(),
        }
    }
}

/// Index rule of a single-coordinate access group, installed on the register.
pub(crate) struct MappedIndexSite {
    pub source: FieldKeyId,
    pub output: FieldKeyId,
    pub source_name: &'static str,
    pub output_name: &'static str,
    pub dimension: u8,
    /// Bits of the source field. A field narrower than `u32` truncates the
    /// coordinate before the resolver sees it, as the general plan does.
    pub source_mask: RegData,
}

/// Frame of an access through a view with identity remap, an index mapping or hooks.
pub(crate) struct MappedAccessFrame<'a> {
    pub source_address: u64,
    pub target_address: u64,
    pub view_name: &'a str,
    pub mapping: Option<&'a MappedIndexSite>,
    pub identity: Option<AccessIdentity>,
    /// Requested element, before any index mapping.
    pub request_linear: u32,
    pub mapped: RegData,
    pub logical: RegData,
    pub linear: u32,
    pub has_mapped: bool,
    pub index_valid: bool,
    pub group: &'a str,
    pub route: AccessRoute,
    pub policy: AliasAccessPolicy,
    pub instance: Option<u32>,
    pub used: bool,
    pub scratch: UnsafeCell<AccessScratch>,
}

impl MappedAccessFrame<'_> {
    fn fill<'i>(&'i self, i: &mut RegAccessInfo<'i>, f: &ScalarAccessFrame<'_>) {
        let node = f.site.entity();
        let bits = node.value_bits;
        i.kind = f.kind;
        i.address = f.address;
        i.alias_resolved_address = self.source_address;
        i.resolved_address = self.target_address;
        i.size = f.site.fast_size;
        i.register_width_bits = bits;
        i.bus_mask = low_mask(bits);
        i.request_index = node.index(self.request_linear);
        i.index = i.request_index;
        if let Some(mapping) = self.mapping {
            if self.has_mapped && self.index_valid {
                i.index.linear_value = self.linear;
                i.index.set_coordinate(mapping.dimension, self.mapped as u32);
            }
        }
        i.raw_data = f.raw;
        i.bus_data = f.raw;
        i.stored_before = f.before;
        i.stored_after = f.after;
        i.route = self.route;
        i.alias_access_policy = self.policy;
        i.source_instance = self.instance;
        i.identity = self.identity;
        i.view_path = self.view_name;
        i.is_alias = self.used;
        i.access_group = self.group;
        i.index_fields = RegAccessFieldSet::EMPTY;
        i.mapped_fields = RegAccessFieldSet::EMPTY;
        // SAFETY: this scratch belongs exclusively to this mapped access frame.
        unsafe {
            i.index_fields.borrow((*self.scratch.get()).index.as_mut_ptr());
            i.mapped_fields.borrow((*self.scratch.get()).mapped.as_mut_ptr());
        }
        if let Some(mapping) = self.mapping {
            i.index_fields.push(StoredField {
                key: mapping.source,
                name: mapping.source_name,
                value: self.logical,
                dimension: Some(mapping.dimension),
            });
            // A metadata-only mapping publishes the index without moving the element.
            if self.has_mapped && self.index_valid {
                i.mapped_fields.push(StoredField {
                    key: mapping.output,
                    name: mapping.output_name,
                    value: self.mapped,
                    dimension: Some(mapping.dimension),
                });
            }
        }
    }
}

/// Small frame the fast paths carry. Access info is built from it on demand.
#[derive(Clone, Copy)]
pub(crate) struct ScalarAccessFrame<'a> {
    pub site: &'a MountContext,
    pub address: u64,
    pub raw: RegData,
    pub before: RegData,
    pub after: RegData,
    pub kind: RegTransactionKind,
    pub mapped: Option<&'a MappedAccessFrame<'a>>,
    /// Requested element, before any index mapping.
    pub linear: u32,
    pub target: u64,
}

impl<'a> ScalarAccessFrame<'a> {
    pub(crate) fn new(
        site: &'a MountContext,
        address: u64,
        raw: RegData,
        before: RegData,
        kind: RegTransactionKind,
        linear: u32,
        target: u64,
    ) -> Self {
        Self {
            site,
            address,
            raw,
            before,
            after: before,
            kind,
            mapped: None,
            linear,
            target,
        }
    }

    /// Lends fully assembled access info for the duration of `f`.
    #[inline(always)]
    pub(crate) fn with_info<R>(&self, f: impl FnOnce(&RegAccessInfo<'_>) -> R) -> R {
        if self.mapped.is_none() {
            let node = self.site.entity();
            let index = node.index(self.linear);
            let info = RegAccessInfo {
                kind: self.kind,
                address: self.address,
                alias_resolved_address: self.target,
                resolved_address: self.target,
                size: self.site.fast_size,
                internal_byte_offset: 0,
                request_index: index,
                index,
                raw_data: self.raw,
                bus_data: self.raw,
                bus_mask: low_mask(node.value_bits),
                stored_before: self.before,
                stored_after: self.after,
                register_width_bits: node.value_bits,
                wide_values: None,
                route: self.site.route,
                alias_access_policy: self.site.policy,
                source_instance: self.site.instance,
                identity: None,
                access_group: "",
                view_path: &self.site.view_name,
                index_fields: RegAccessFieldSet::EMPTY,
                mapped_fields: RegAccessFieldSet::EMPTY,
                is_alias: self.site.used,
            };
            return f(&info);
        }
        let mut info = RegAccessInfo::empty();
        self.mapped.expect("mapped frame").fill(&mut info, self);
        f(&info)
    }

    /// Scalar read context of this access.
    #[inline(always)]
    pub(crate) fn read_context(&self) -> ScalarReadContext {
        if self.mapped.is_some() {
            self.with_info(ScalarReadContext::from_info)
        } else {
            ScalarReadContext {
                address: self.address,
                resolved_address: self.target,
                linear: self.linear,
                before: self.before,
            }
        }
    }

}
