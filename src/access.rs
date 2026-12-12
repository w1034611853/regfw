//! Access pipeline (C++ `runtime/access.cpp`, `runtime/resolve.cpp`).
//!
//! Three routes serve an access. The scalar fast path reads only the mount
//! context and the register's storage. The mapped path adds identity redirect,
//! index mapping and hooks without the generic pipeline. Everything else,
//! including enabled logging, takes the generic path and assembles full
//! access info.

use std::cell::Cell;
use std::ptr;

use crate::access_info::{AccessScratch, MappedAccessFrame, RegAccessInfo, ScalarAccessFrame};
use crate::behavior::Access;
use crate::behavior::{apply_mixed_read, apply_mixed_write, apply_scalar_read, apply_scalar_write};
use crate::callback::CtxPtr;
use crate::decoder::{self, AliasEntry, MountContext, Path, PreparedHit};
use crate::entity::EntityState;
use crate::map_core::{hlog_enabled, hlog_write, IdentityWindow, MapCore, LOG_DEBUG, LOG_ERROR, LOG_TRACE, LOG_WARN};
use crate::types::*;
use crate::wide_access;

const LOG_OFF: u32 = 6;

/// Marks a dispatch on a map that is not frozen yet, so that registration
/// APIs can refuse binding changes while callbacks run.
struct DispatchGuard<'a>(&'a Cell<u32>);

impl<'a> DispatchGuard<'a> {
    fn new(depth: &'a Cell<u32>) -> Self {
        depth.set(depth.get() + 1);
        Self(depth)
    }
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

#[inline(always)]
pub(crate) fn size_bit(size: u8) -> u8 {
    match size {
        1 => 1,
        2 => 2,
        4 => 4,
        8 => 8,
        _ => 0,
    }
}

/// Whether a register of `value_bytes` with this width policy serves `size`
/// bytes that start at byte `offset` of the register. Every route asks this
/// one question, so the fast paths cannot accept what the generic path denies.
#[inline(always)]
pub(crate) fn covers(widths: RegisterAccessWidthPolicy, value_bytes: u32, offset: u32, size: u8) -> bool {
    widths.allows(size)
        && offset + u32::from(size) <= value_bytes
        && (widths.alignment != RegisterAlignment::RegisterBase || offset == 0)
}

pub(crate) fn validate_geometry(
    widths: RegisterAccessWidthPolicy,
    value_bytes: u32,
    offset: u32,
    size: u8,
) -> Result<(), Failure> {
    if covers(widths, value_bytes, offset, size) {
        Ok(())
    } else {
        Err(Failure::new(ErrorKind::Unsupported, "register width/alignment denied"))
    }
}

/// Value of a failed read of `size` bytes.
#[inline(always)]
pub(crate) fn invalid_read(size: u8) -> RegData {
    INVALID_READ_VALUE & low_mask(size as u32 * 8)
}

#[inline(always)]
fn kind_of<const WRITE: bool>() -> RegTransactionKind {
    if WRITE {
        RegTransactionKind::Write
    } else {
        RegTransactionKind::Read
    }
}

/// How a denied access ends.
#[inline(always)]
fn denied(action: DeniedAccessAction) -> RegMemTxResult {
    match action {
        DeniedAccessAction::Ignore => RegMemTxResult::Ignored,
        DeniedAccessAction::Error => RegMemTxResult::AccessError,
    }
}

/// Outcome of the fast paths.
pub(crate) enum Fast {
    /// Finished: `(value, result)`.
    Done(RegData, RegMemTxResult),
    /// The generic path must run; it reuses the decoded entry.
    Slow(AliasEntry),
}

/// One access of the generic path: its register element and full access info.
pub(crate) struct Resolution<'m> {
    pub policy: AliasAccessPolicy,
    pub pre_access: Option<u32>,
    pub node: &'m EntityState,
    pub linear: u32,
    pub info: RegAccessInfo<'m>,
}

/// New storage after writing `input` through `mask`: the built-in, mixed or
/// custom behavior of the register decides.
#[inline(always)]
fn write_value(node: &EntityState, ctx: CtxPtr, old: RegData, input: RegData, mask: RegData) -> RegData {
    match (node.custom(), &node.rules) {
        (Some(custom), _) => {
            // SAFETY: the adapter was registered with this thunk and ctx type.
            let result = unsafe { (custom.write.call)(custom.write.get(), ctx, old, input, mask) };
            (old & !mask) | (result & mask)
        }
        (None, Some(rules)) => apply_mixed_write(rules, old, input, mask),
        (None, None) => apply_scalar_write(node.builtin, old, input, mask),
    }
}

/// Value read from `stored` through `mask`. A custom or clear-on-read
/// behavior may change `stored`.
#[inline(always)]
fn read_value(node: &EntityState, ctx: CtxPtr, stored: &mut RegData, mask: RegData) -> RegData {
    match (node.custom(), &node.rules) {
        (Some(custom), _) => {
            // SAFETY: as `write_value`.
            unsafe { (custom.read.call)(custom.read.get(), ctx, stored, mask) }
        }
        (None, Some(rules)) => apply_mixed_read(rules, stored, mask),
        (None, None) => apply_scalar_read(node.builtin, stored, mask),
    }
}

/// Stores or loads a whole element of a register without callbacks or
/// logging. Only the scalar and mapped paths call this, and both admit a
/// built-in register of 1, 2, 4 or 8 bytes alone
/// (`FormulaDecoder::prepare_fast_paths`).
#[inline(always)]
fn plain_scalar<const WRITE: bool>(node: &EntityState, value: RegData, linear: u32) -> (RegData, RegMemTxResult) {
    let builtin = node.builtin;
    if WRITE {
        if builtin == Access::Rw {
            let before = node.read_scalar(linear);
            let mask = node.writable_mask;
            node.write_scalar(linear, (before & !mask) | (value & mask));
            return (0, RegMemTxResult::Ok);
        }
    } else if matches!(builtin, Access::Rw | Access::Ro) {
        return (node.read_scalar(linear), RegMemTxResult::Ok);
    }
    // Clear- and set-on-write, write-only, clear-on-read and read-only registers.
    let before = node.read_scalar(linear);
    if WRITE {
        if builtin == Access::Ro {
            return (0, RegMemTxResult::Ignored);
        }
        node.write_scalar(linear, apply_scalar_write(builtin, before, value, node.writable_mask));
        return (0, RegMemTxResult::Ok);
    }
    let mut stored = before;
    let returned = apply_scalar_read(builtin, &mut stored, node.value_mask()) & node.value_mask();
    if stored != before {
        node.write_scalar(linear, stored);
    }
    (returned, RegMemTxResult::Ok)
}

// ---------------------------------------------------------------------------
// Entry points and fast paths
// ---------------------------------------------------------------------------

impl MapCore {
    /// Write of a finished map. Its bindings are frozen, so the access needs
    /// no guard against registration while it runs.
    #[inline(always)]
    pub(crate) fn mmio_write(&self, ctx: CtxPtr, address: u64, value: RegData, size: u8) -> RegMmioWriteResult {
        if !self.finalized {
            return self.unfinished_write(ctx, address, value, size);
        }
        self.warn_if_truncated(address, value, size);
        match self.fast::<true>(ctx, address, value, size) {
            Fast::Done(_, result) => RegMmioWriteResult { result },
            Fast::Slow(selected) => self.write_slow(ctx, address, value, size, selected),
        }
    }

    /// Read of a finished map; see `mmio_write`.
    #[inline(always)]
    pub(crate) fn mmio_read(&self, ctx: CtxPtr, address: u64, size: u8) -> RegMmioReadResult {
        if !self.finalized {
            return self.unfinished_read(ctx, address, size);
        }
        match self.fast::<false>(ctx, address, 0, size) {
            Fast::Done(value, result) => RegMmioReadResult { value, result },
            Fast::Slow(selected) => self.read_slow(ctx, address, size, selected),
        }
    }

    /// Write of a map that is not frozen yet: every access takes the generic
    /// path, and bindings stay frozen while this one runs.
    #[cold]
    #[inline(never)]
    fn unfinished_write(&self, ctx: CtxPtr, address: u64, value: RegData, size: u8) -> RegMmioWriteResult {
        let _dispatch = DispatchGuard::new(&self.dispatch_depth);
        if size_bit(size) == 0 {
            return RegMmioWriteResult { result: RegMemTxResult::Unsupported };
        }
        self.warn_if_truncated(address, value, size);
        self.write_slow(ctx, address, value, size, AliasEntry::hole(address))
    }

    /// Read of a map that is not frozen yet; see `unfinished_write`.
    #[cold]
    #[inline(never)]
    fn unfinished_read(&self, ctx: CtxPtr, address: u64, size: u8) -> RegMmioReadResult {
        let _dispatch = DispatchGuard::new(&self.dispatch_depth);
        if size_bit(size) == 0 {
            return RegMmioReadResult { value: 0, result: RegMemTxResult::Unsupported };
        }
        self.read_slow(ctx, address, size, AliasEntry::hole(address))
    }

    /// Tries the routes that need no access info. A fast path only serves a
    /// whole-register access of 1, 2, 4 or 8 bytes at an address aligned to
    /// its size, or a 1 or 2 byte read inside a 4 byte register. An access
    /// of a size no register can hold ends as `Unsupported` once it reaches
    /// the generic path.
    #[inline(always)]
    fn fast<const WRITE: bool>(&self, ctx: CtxPtr, address: u64, value: RegData, size: u8) -> Fast {
        let value = value & low_mask(u32::from(size) * 8);
        // Size 0 wraps to a mask of 255, which turns away every address but a
        // 256-aligned one; that one falls through to the generic path, where
        // a size no register holds ends as `Unsupported`.
        if address & u64::from(size.wrapping_sub(1)) != 0 {
            return Fast::Slow(AliasEntry::hole(address));
        }
        let Some(decoder) = &self.formula else {
            return Fast::Slow(AliasEntry::hole(address));
        };
        let Some(hit) = decoder.find(address & !3) else {
            return self.decode_failure::<WRITE>(address, value, size);
        };
        let context = hit.context();
        if address & 3 == 0 && size == context.fast_size {
            let path = if WRITE {
                context.write_path
            } else {
                context.read_path
            };
            if path == Path::Mapped {
                return self.mapped_scalar::<WRITE>(ctx, address, value, hit);
            }
            if path == Path::Scalar {
                let linear = context.linear + hit.access.linear;
                if let Some(result) =
                    self.fast_scalar::<WRITE>(ctx, address, value, context, linear, hit.canonical(address))
                {
                    return Fast::Done(if WRITE { 0 } else { result.0 }, result.1);
                }
            }
        }
        if !WRITE && size <= 2 && context.fast_size == 4 && context.read_path == Path::Scalar {
            let node = context.entity();
            let offset = (address & 3) as u32;
            if covers(node.widths, node.value_bytes, offset, size)
                && matches!(node.builtin, Access::Rw | Access::Ro)
                && !node.observed::<false>()
                && self.access_log_level(node) == LOG_OFF
            {
                let linear = context.linear + hit.access.linear;
                let shift = offset * 8;
                let value = u64::from(node.read32(linear) >> shift) & low_mask(u32::from(size) * 8);
                return Fast::Done(value, RegMemTxResult::Ok);
            }
        }
        // A generic access reuses the decoded entry.
        let mut selected = AliasEntry::hole(address);
        decoder.fill_lane(hit, address & !3, size, &mut selected);
        Fast::Slow(selected)
    }

    /// Ends an access that no view maps. A size no register can hold was
    /// never a decode problem.
    #[cold]
    #[inline(never)]
    fn decode_failure<const WRITE: bool>(&self, address: u64, value: RegData, size: u8) -> Fast {
        let invalid = if WRITE { 0 } else { invalid_read(size) };
        if size_bit(size) == 0 {
            return Fast::Done(0, RegMemTxResult::Unsupported);
        }
        if self.logger.is_null() {
            return Fast::Done(invalid, RegMemTxResult::DecodeError);
        }
        let failure = Failure::new(
            ErrorKind::Decode,
            if address < self.size {
                "unmapped entity view address"
            } else {
                "address outside map"
            },
        );
        Fast::Done(invalid, self.request_error(kind_of::<WRITE>(), address, value, size, &failure))
    }

    /// Serves a whole-register access of a register without identity, index
    /// mapping or hooks. `None` when logging is enabled.
    #[inline(always)]
    fn fast_scalar<const WRITE: bool>(
        &self,
        ctx: CtxPtr,
        address: u64,
        value: RegData,
        site: &MountContext,
        linear: u32,
        target: u64,
    ) -> Option<(RegData, RegMemTxResult)> {
        let node = site.entity();
        if !self.logger.is_null() && self.access_log_level(node) != LOG_OFF {
            return None;
        }
        // A built-in read-only register ignores a write before its callbacks run.
        if WRITE && node.builtin == Access::Ro {
            return Some((0, RegMemTxResult::Ignored));
        }
        if !node.observed::<WRITE>() {
            return Some(plain_scalar::<WRITE>(node, value, linear));
        }
        let before = node.read_scalar(linear);
        let mut frame = ScalarAccessFrame::new(site, address, if WRITE { value } else { 0 }, before, kind_of::<WRITE>(), linear, target);
        Some(self.execute_scalar::<WRITE>(ctx, node, linear, &mut frame, value))
    }

    /// Applies the behavior of a whole-register access and runs the
    /// callbacks of the register, in the order the bus observes them.
    #[inline(always)]
    fn execute_scalar<const WRITE: bool>(
        &self,
        ctx: CtxPtr,
        node: &EntityState,
        linear: u32,
        frame: &mut ScalarAccessFrame<'_>,
        value: RegData,
    ) -> (RegData, RegMemTxResult) {
        let level = self.access_log_level(node);
        if WRITE {
            frame.after = apply_scalar_write(node.builtin, frame.before, value, node.writable_mask);
            node.write_scalar(linear, frame.after);
            if level != LOG_OFF {
                let name = node.display_element_name(linear);
                frame.with_info(|info| self.emit(level, "Write", &name, Some(info), frame.after, "", ""));
            }
            if let Some(callback) = &node.callbacks().on_write {
                if callback.from_frame(ctx, frame.before, frame).is_err() {
                    self.log_frame_error("on_write", node, frame, None);
                }
            }
            return (0, RegMemTxResult::Ok);
        }
        let mut stored = frame.before;
        let mut returned = apply_scalar_read(node.builtin, &mut stored, node.value_mask()) & node.value_mask();
        if stored != frame.before {
            node.write_scalar(linear, stored);
        }
        frame.after = stored;
        let mut source_ok = true;
        if let Some(callback) = &node.callbacks().read {
            match callback.from_frame(ctx, returned, frame) {
                Ok(value) => returned = value & node.value_mask(),
                Err(_) => {
                    self.log_frame_error("on_read", node, frame, None);
                    returned = REG_READ_CALLBACK_ERROR_MAGIC & node.value_mask();
                    source_ok = false;
                }
            }
        }
        if level != LOG_OFF {
            let name = node.display_element_name(linear);
            frame.with_info(|info| self.emit(level, "Read", &name, Some(info), returned, "", ""));
        }
        if source_ok {
            if let Some(callback) = &node.callbacks().on_read_complete {
                if callback.from_frame(ctx, returned, frame).is_err() {
                    self.log_frame_error("on_read_complete", node, frame, None);
                }
            }
        }
        (returned, RegMemTxResult::Ok)
    }

    /// Resolves the identity of an access through the window's own resolver
    /// or the map's.
    fn resolve_identity(&self, window: &IdentityWindow, ctx: CtxPtr, request: &IdentityResolveRequest) -> Result<AccessIdentity, Failure> {
        let resolver = match window.resolver {
            Some(slot) => self.identity_slots[slot as usize].callback.as_ref(),
            None => self.identity_resolver.as_ref(),
        };
        let Some(resolver) = resolver else {
            return Err(Failure::new(ErrorKind::Configuration, "identity resolver is not configured"));
        };
        // SAFETY: the adapter was registered with this thunk and ctx type.
        let resolved = unsafe { (resolver.call)(resolver.get(), ctx, request) };
        match resolved {
            Ok(id) if id < window.count => Ok(AccessIdentity {
                domain: window.domain,
                request_id: request.request_id,
                resolved_id: id,
                mode: window.mode,
                source: request.source,
            }),
            Ok(_) => Err(Failure::new(ErrorKind::Identity, "resolved identity out of range")),
            Err(error) => Err(Failure::from_error(error)),
        }
    }

    /// Fails a request on the fast paths. An identity rejection may be
    /// configured to pass silently.
    pub(crate) fn request_error(&self, kind: RegTransactionKind, address: u64, value: RegData, size: u8, failure: &Failure) -> RegMemTxResult {
        if self.log_enabled(LOG_ERROR) {
            let text = format!(
                "{} | op={} | addr=0x{address:08x} | size={size}B{}",
                failure.text(),
                if kind == RegTransactionKind::Write { "write" } else { "read" },
                if kind == RegTransactionKind::Write {
                    format!(" | write=0x{value:x}")
                } else {
                    String::new()
                }
            );
            self.emit(LOG_ERROR, if kind == RegTransactionKind::Write { "write" } else { "read" }, &self.name_prefix, None, value, "", &text);
        }
        if failure.kind == ErrorKind::Identity && self.rejection_policy == IdentityRejectionPolicy::Ignore {
            return RegMemTxResult::Ignored;
        }
        failure.result
    }
}

// ---------------------------------------------------------------------------
// Mapped path
// ---------------------------------------------------------------------------

impl MapCore {
    /// Serves a whole-register access through an identity redirect, an index
    /// mapping or hooks. The decoder proved that every possible target is a
    /// built-in register of the same native size.
    #[inline(never)]
    fn mapped_scalar<const WRITE: bool>(&self, ctx: CtxPtr, address: u64, value: RegData, source: PreparedHit<'_>) -> Fast {
        let (kind, size) = (kind_of::<WRITE>(), source.context().fast_size);
        let invalid = invalid_read(size);
        let origin = source.context();
        let source_address = source.canonical(address);
        let mut target = source;
        let mut target_address = source_address;
        let mut route = origin.route;
        let mut policy = origin.policy;
        let mut instance = origin.instance;
        let mut used = origin.used;
        let mut identity = None;
        if origin.identity != decoder::NONE {
            let window = &self.identities[origin.identity as usize];
            let request = IdentityResolveRequest {
                domain: window.domain,
                request_id: origin.request_id,
                bus_offset: address,
                canonical_offset: source_address,
                offset_in_instance: origin.mount_inner + (address - origin.mount_base),
                access_size: size,
                route,
                source: IdentityAddressSource::Bus,
            };
            match self.resolve_identity(window, ctx, &request) {
                Ok(resolved) => identity = Some(resolved),
                Err(failure) => {
                    return Fast::Done(if WRITE { 0 } else { invalid }, self.request_error(kind, address, value, size, &failure));
                }
            }
            if window.mode == IdentityRemapMode::RedirectBank {
                let id = identity.map_or(0, |identity| identity.resolved_id);
                let bus = window.base + u64::from(id) * window.stride + request.offset_in_instance;
                let views = self.formula.as_ref().expect("a layout is installed").views();
                target = source.redirected(views, id);
                target_address = target.canonical(bus);
                if route.is_direct() {
                    route = target.context().route;
                }
                policy = policy.intersect(target.context().policy);
                if instance.is_none() {
                    instance = Some(request.request_id);
                }
                used |= target.context().used;
            }
        }
        let bound = target.context();
        let node = bound.entity();
        let requested = bound.linear + target.access.linear;
        let plan = node.single_index.as_ref();
        let allowed = if WRITE { policy.allow_write } else { policy.allow_read };
        let hooks = self.pre_access.is_some() || bound.pre_access.is_some();
        let unobserved = !hooks && !node.observed::<WRITE>();
        let quiet = self.access_log_level(node) == LOG_OFF;
        let logical_before = node.read_scalar(requested);
        if plan.is_none() && allowed && unobserved && quiet {
            let result = plain_scalar::<WRITE>(node, value, requested);
            return Fast::Done(if WRITE { 0 } else { result.0 }, result.1);
        }
        let coordinate = plan.map_or(0, |plan| node.coordinate(requested, plan.site.dimension));
        // A field narrower than `u32` truncates the coordinate before the resolver sees it.
        // The mask is picked on its own so that the value needs no look into the plan.
        let source_mask = plan.map(|plan| plan.site.source_mask).unwrap_or(RegData::MAX);
        let logical = plan.map_or(0, |_| RegData::from(coordinate) & source_mask);
        // A built-in read-only register ignores writes before its hooks run and
        // before any index mapping, as on the generic path.
        let ignored_ro = WRITE && allowed && node.builtin == Access::Ro;
        let mut mapped = MappedAccessFrame {
            source_address,
            target_address,
            view_name: &bound.view_name,
            mapping: plan.filter(|_| allowed && !ignored_ro).map(|plan| &plan.site),
            identity,
            request_linear: requested,
            mapped: logical,
            logical,
            linear: requested,
            has_mapped: false,
            index_valid: false,
            group: plan.filter(|_| allowed && !ignored_ro).map_or("", |_| &node.derivations[0].name),
            route,
            policy,
            instance: instance.or(bound.instance),
            used,
            scratch: std::cell::UnsafeCell::new(AccessScratch::new()),
        };
        let mut frame = ScalarAccessFrame::new(
            bound,
            address,
            if WRITE { value } else { 0 },
            logical_before,
            kind,
            requested,
            target_address,
        );
        if !allowed {
            let mut denied_frame = frame;
            denied_frame.mapped = Some(&mapped);
            if self.log_enabled(LOG_WARN) {
                let name = node.name.clone();
                denied_frame.with_info(|info| {
                    self.emit(
                        LOG_WARN,
                        if WRITE { "alias write denied" } else { "alias read denied" },
                        &name,
                        Some(info),
                        if WRITE { value } else { 0 },
                        "",
                        "",
                    )
                });
            }
            return Fast::Done(if WRITE { 0 } else { invalid }, denied(if WRITE { policy.denied_write } else { policy.denied_read }));
        }
        if ignored_ro {
            frame.mapped = Some(&mapped);
            return self.ignored_read_only(node, &mut frame);
        }
        let mut linear = requested;
        if let Some(plan) = plan {
            // Failure paths report the access as requested, before any index mapping.
            let mut requested_frame = frame;
            requested_frame.mapped = Some(&mapped);
            let slot = &self.index_slots[plan.resolver as usize];
            let Some(resolver) = &slot.callback else {
                let failure = Failure::new(ErrorKind::Device, "access resolver is not bound: ").with_subject(slot.name);
                return self.mapped_failure::<WRITE>(node, &requested_frame, size, Some(failure));
            };
            // A coordinate-only resolver skips the assembly of access info.
            let resolved = if resolver.coordinate_only() {
                let id = mapped.identity.map_or(mapped.instance.unwrap_or(0), |identity| identity.resolved_id);
                resolver.from_coordinates(ctx, id, mapped.logical)
            } else {
                requested_frame.with_info(|info| resolver.resolve(ctx, info, mapped.logical))
            };
            let index = match resolved {
                Ok(index) => index,
                Err(error) => {
                    return self.mapped_failure::<WRITE>(node, &requested_frame, size, Some(Failure::from_error(error)));
                }
            };
            mapped.mapped = index;
            mapped.has_mapped = true;
            if !plan.metadata_only {
                if index >= RegData::from(plan.extent) {
                    let mut mapped_frame = frame;
                    mapped_frame.mapped = Some(&mapped);
                    return self.mapped_failure::<WRITE>(node, &mapped_frame, size, Some(Failure::new(ErrorKind::Access, "mapped element out of range")));
                }
                mapped.index_valid = true;
                // The element moves away from the coordinate, whatever the resolver saw.
                if index != RegData::from(coordinate) {
                    linear = requested - coordinate * plan.coefficient + index as u32 * plan.coefficient;
                }
            }
            if unobserved && quiet {
                let result = plain_scalar::<WRITE>(node, value, linear);
                return Fast::Done(if WRITE { 0 } else { result.0 }, result.1);
            }
            mapped.linear = linear;
        }
        frame.mapped = Some(&mapped);
        if hooks {
            if linear != requested {
                frame.before = node.read_scalar(linear);
                frame.after = frame.before;
            }
            if !self.pre_frame(ctx, node, bound.pre_access, &frame) {
                return Fast::Done(
                    if WRITE { 0 } else { REG_READ_CALLBACK_ERROR_MAGIC & node.value_mask() },
                    if WRITE { RegMemTxResult::Ignored } else { RegMemTxResult::Ok },
                );
            }
        }
        frame.before = if plan.is_some() || hooks {
            node.read_scalar(linear)
        } else {
            logical_before
        };
        frame.after = frame.before;
        let (returned, result) = self.execute_scalar::<WRITE>(ctx, node, linear, &mut frame, value);
        Fast::Done(if WRITE { 0 } else { returned }, result)
    }

    /// Ends a write to a built-in read-only register: logged as the generic
    /// path logs it, though the hooks of the register never run.
    #[cold]
    #[inline(never)]
    fn ignored_read_only(&self, node: &EntityState, frame: &mut ScalarAccessFrame<'_>) -> Fast {
        let level = self.access_log_level(node);
        if level != LOG_OFF {
            let name = node.display_element_name(frame.linear);
            frame.with_info(|info| self.emit(level, "Write", &name, Some(info), frame.after, "ignored-read-only", ""));
        }
        Fast::Done(0, RegMemTxResult::Ignored)
    }

    /// Ends the mapped path with a failure.
    #[cold]
    #[inline(never)]
    fn mapped_failure<const WRITE: bool>(
        &self,
        node: &EntityState,
        frame: &ScalarAccessFrame<'_>,
        size: u8,
        failure: Option<Failure>,
    ) -> Fast {
        if self.log_enabled(LOG_ERROR) {
            self.log_frame_error("access mapping/validation", node, frame, failure.as_ref());
        }
        let result = failure.map_or(RegMemTxResult::DeviceError, |failure| failure.result);
        Fast::Done(if WRITE { 0 } else { invalid_read(size) }, result)
    }
}

// ---------------------------------------------------------------------------
// Generic path: decode, identity, index mapping, hooks
// ---------------------------------------------------------------------------

impl MapCore {
    /// Decodes an access and resolves its alias route and identity.
    fn resolve<'m>(
        &'m self,
        ctx: CtxPtr,
        address: u64,
        size: u8,
        kind: RegTransactionKind,
        value: RegData,
        selected: AliasEntry,
        scratch: &'m mut AccessScratch,
    ) -> Result<Resolution<'m>, Failure> {
        if size_bit(size) == 0 || address & (size as u64 - 1) != 0 {
            return Err(Failure::new(ErrorKind::Unsupported, "invalid/unaligned access"));
        }
        if address >= self.size || size as u64 > self.size - address {
            return Err(Failure::new(ErrorKind::Decode, "address outside map"));
        }
        // An unfinalized map hands over the address undecoded.
        let selected = if selected.is_hole() {
            let Some(decoder) = &self.formula else {
                return Err(Failure::new(ErrorKind::Decode, "unmapped entity view address"));
            };
            let mut entry = AliasEntry::hole(address);
            if decoder.decode(address, &mut entry).is_none() {
                    return Err(Failure::new(ErrorKind::Decode, "unmapped entity view address"));
            }
            entry
        } else {
            selected
        };
        self.resolve_plan(ctx, address, size, kind, value, selected, scratch)
    }

    fn resolve_plan<'m>(
        &'m self,
        ctx: CtxPtr,
        address: u64,
        size: u8,
        kind: RegTransactionKind,
        value: RegData,
        source: AliasEntry,
        scratch: &'m mut AccessScratch,
    ) -> Result<Resolution<'m>, Failure> {
        let mut lane = address & 3;
        if lane >= source.available || size as u64 > source.available - lane {
            return Err(Failure::new(ErrorKind::Unsupported, "access crosses selected view target"));
        }
        let alias_address = source.target + lane;
        let mut target = source;
        let mut route = source.route;
        let mut policy = source.policy;
        let mut instance = source.instance;
        let mut used = source.used;
        let mut identity = None;
        let decoder = self.formula.as_ref().expect("a layout is installed");
        if let Some(family) = source.identity {
            let window = &self.identities[family as usize];
            if let Some((request_id, inner)) = window.matches(address, u64::from(size), instance) {
                let request = IdentityResolveRequest {
                    domain: window.domain,
                    request_id,
                    bus_offset: address,
                    canonical_offset: alias_address,
                    offset_in_instance: inner,
                    access_size: size,
                    route,
                    source: IdentityAddressSource::Bus,
                };
                let resolved = self.resolve_identity(window, ctx, &request)?;
                identity = Some(resolved);
                if window.mode == IdentityRemapMode::RedirectBank {
                    // The access continues in the resolved instance's own bank.
                    let bus = window.base + u64::from(resolved.resolved_id) * window.stride + inner;
                    let mut redirected = AliasEntry::hole(bus);
                    if decoder.decode(bus, &mut redirected).is_none() {
                        return Err(Failure::new(ErrorKind::Decode, "unmapped entity view address"));
                    }
                    lane = bus & 3;
                    if lane >= redirected.available || size as u64 > redirected.available - lane {
                        return Err(Failure::new(ErrorKind::Unsupported, "access crosses selected view target"));
                    }
                    if route.is_direct() {
                        route = redirected.route;
                    }
                    policy = policy.intersect(redirected.policy);
                    if instance.is_none() {
                        instance = Some(request_id);
                    }
                    used |= redirected.used;
                    target = redirected;
                }
            }
        }
        let (node, entry) = (decoder::entity(target.entry.node), target.entry);
        let alias_target = target.target + lane;
        let mut byte_offset = entry.byte_offset;
        if size == 8 {
            if alias_target % 8 != 0 || byte_offset + 8 > word_end(u32::from(node.value_bytes)) {
                return Err(Failure::new(ErrorKind::Unsupported, "invalid 64-bit access pair"));
            }
        } else {
            let target_lane = alias_target & 3;
            if target_lane + u64::from(size) > 4 {
                return Err(Failure::new(ErrorKind::Unsupported, "access crosses lookup word"));
            }
            byte_offset += target_lane as u32;
        }
        let mut info = RegAccessInfo::empty();
        info.kind = kind;
        info.view_path = &decoder.scopes[target.scope as usize].name;
        info.address = address;
        info.alias_resolved_address = alias_address;
        info.resolved_address = alias_target;
        info.size = size;
        info.internal_byte_offset = byte_offset as u8;
        info.request_index = node.index(entry.linear);
        info.index = info.request_index;
        info.raw_data = if kind == RegTransactionKind::Write {
            value & low_mask(u32::from(size) * 8)
        } else {
            0
        };
        info.register_width_bits = node.value_bits;
        info.bus_data = if byte_offset < 8 {
            info.raw_data << (byte_offset * 8)
        } else {
            0
        };
        info.bus_mask = if byte_offset < 8 {
            low_mask(u32::from(size) * 8) << (byte_offset * 8)
        } else {
            0
        };
        let before = node.read_scalar(entry.linear);
        info.stored_before = before;
        info.stored_after = before;
        info.route = route;
        info.alias_access_policy = policy;
        info.source_instance = instance.or(target.instance);
        info.is_alias = used;
        info.identity = identity;
        info.index_fields.borrow(scratch.index.as_mut_ptr());
        info.mapped_fields.borrow(scratch.mapped.as_mut_ptr());
        Ok(Resolution {
            policy,
            pre_access: target.pre_access,
            node,
            linear: entry.linear,
            info,
        })
    }

    /// Checks the access against the widths and alignment the register allows.
    fn validate_access(&self, r: &Resolution<'_>) -> Result<(), Failure> {
        validate_geometry(r.node.widths, r.node.value_bytes, u32::from(r.info.internal_byte_offset), r.info.size)
    }

    /// Maps the requested element through the access groups of the register.
    fn derive(&self, ctx: CtxPtr, r: &mut Resolution<'_>) -> Result<(), Failure> {
        let node = r.node;
        if node.derivations.is_empty() {
            return Ok(());
        }
        if let Some(plan) = &node.single_index {
            let info = &mut r.info;
            info.access_group = &node.derivations[0].name;
            let coordinate = node.coordinate(r.linear, plan.site.dimension);
            let logical = RegData::from(coordinate) & plan.site.source_mask;
            info.index_fields
                .insert(plan.site.source, plan.site.source_name, logical, Some(plan.site.dimension))?;
            let value = self.resolve_index_slot(plan.resolver, ctx, info, logical)?;
            info.mapped_fields.insert(
                plan.site.output,
                plan.site.output_name,
                value,
                (!plan.metadata_only).then_some(plan.site.dimension),
            )?;
            if !plan.metadata_only {
                if value >= RegData::from(plan.extent) {
                    return Err(Failure::new(ErrorKind::Access, "mapped element out of range"));
                }
                // The element moves away from the coordinate, whatever the resolver saw.
                if value != RegData::from(coordinate) {
                    let linear = r.linear - coordinate * plan.coefficient + value as u32 * plan.coefficient;
                    r.linear = linear;
                    info.index.linear_value = linear;
                    info.index.values[usize::from(plan.site.dimension)] = value as u32;
                    let before = node.read_scalar(linear);
                    info.stored_before = before;
                    info.stored_after = before;
                }
            }
            return Ok(());
        }
        for derivation in &node.derivations {
            r.info.access_group = &derivation.name;
            derivation.plan.run(self, ctx, &mut r.info)?;
        }
        // Each mapped field that names a dimension selects the element's
        // coordinate along it. The resolved address stays the arrival address.
        let mut coords = r.info.request_index.values;
        let mut chosen: [Option<RegData>; MAX_REG_DIMS] = [None; MAX_REG_DIMS];
        let mut changed = false;
        for field in r.info.mapped_fields.iter() {
            let Some(dimension) = field.dimension else { continue };
            if usize::from(dimension) >= usize::from(node.rank) {
                return Err(Failure::new(ErrorKind::Device, "mapped dimension outside rank"));
            }
            let d = usize::from(dimension);
            if field.value >= RegData::from(node.dims[d]) {
                return Err(Failure::new(ErrorKind::Access, "mapped element out of range"));
            }
            if chosen[d].is_some_and(|value| value != field.value) {
                return Err(Failure::new(ErrorKind::Device, "conflicting physical dimension mappings"));
            }
            chosen[d] = Some(field.value);
            changed |= RegData::from(coords[d]) != field.value;
            coords[d] = field.value as u32;
        }
        if changed {
            let mut linear = 0usize;
            for d in 0..usize::from(node.rank) {
                linear = linear * node.dims[d] as usize + coords[d] as usize;
            }
            r.linear = linear as u32;
            r.info.index = node.index(r.linear);
            let before = node.read_scalar(r.linear);
            r.info.stored_before = before;
            r.info.stored_after = before;
        }
        Ok(())
    }

    /// Validates and maps the access. A failure is logged and reduced to its
    /// transaction result.
    pub(crate) fn prepare(&self, ctx: CtxPtr, r: &mut Resolution<'_>) -> Result<(), RegMemTxResult> {
        let failure = match self.validate_access(r) {
            Err(failure) => Some(failure),
            Ok(()) => self.derive(ctx, r).err(),
        };
        match failure {
            None => Ok(()),
            Some(failure) => {
                self.log_error("access mapping/validation", &r.node.name, Some(&r.info), Some(&failure));
                Err(failure.result)
            }
        }
    }

    /// Runs the map hook, then the view hook chain from the outermost view
    /// inward. False when a hook fails or a required hook is unbound.
    fn run_pre<I, U>(&self, chain: Option<u32>, mut invoke: I, mut unbound: U) -> bool
    where
        I: FnMut(&crate::callback::PreAccessCallback, &str, &str) -> bool,
        U: FnMut(&str),
    {
        if let Some(hook) = &self.pre_access {
            if !invoke(hook, "pre_access", "") {
                return false;
            }
        }
        for &(slot, ref view) in chain.iter().flat_map(|chain| self.pre_chains[*chain as usize].steps.iter()) {
            let slot = &self.pre_slots[slot as usize];
            match &slot.callback {
                Some(hook) => {
                    if !invoke(hook, slot.name, view) {
                        return false;
                    }
                }
                None => {
                    unbound(&format!("view pre_access {} @ {view}", slot.name));
                    return false;
                }
            }
        }
        true
    }

    /// Hooks of the generic path.
    pub(crate) fn pre_resolution(&self, ctx: CtxPtr, r: &Resolution<'_>) -> bool {
        let node = r.node;
        self.run_pre(
            r.pre_access,
            |hook, name, view| match unsafe { (hook.call)(hook.get(), ctx, &r.info) } {
                Err(error) => {
                    let failure = Failure::from_error(error);
                    let phase = if view.is_empty() { name.to_owned() } else { format!("view pre_access {name} @ {view}") };
                    self.log_error(&phase, &node.name, Some(&r.info), Some(&failure));
                    false
                }
                Ok(()) => true,
            },
            |phase| self.log_error(phase, &node.name, Some(&r.info), None),
        )
    }

    /// Hooks of the mapped path.
    fn pre_frame(&self, ctx: CtxPtr, node: &EntityState, chain: Option<u32>, frame: &ScalarAccessFrame<'_>) -> bool {
        self.run_pre(
            chain,
            |hook, name, view| {
                frame.with_info(|info| match unsafe { (hook.call)(hook.get(), ctx, info) } {
                    Err(error) => {
                        let failure = Failure::from_error(error);
                        let phase = if view.is_empty() { name.to_owned() } else { format!("view pre_access {name} @ {view}") };
                        self.log_error(&phase, &node.name, Some(info), Some(&failure));
                        false
                    }
                    Ok(()) => true,
                })
            },
            |phase| self.log_frame_error(phase, node, frame, None),
        )
    }
}

// ---------------------------------------------------------------------------
// Generic reads and writes
// ---------------------------------------------------------------------------

impl MapCore {
    /// Generic read: full access info, transaction or wide handling, hooks,
    /// behavior and callbacks.
    #[inline(never)]
    fn read_slow(&self, ctx: CtxPtr, address: u64, size: u8, selected: AliasEntry) -> RegMmioReadResult {
        if size_bit(size) == 0 {
            return RegMmioReadResult { value: 0, result: RegMemTxResult::Unsupported };
        }
        let kind = RegTransactionKind::Read;
        let invalid = invalid_read(size);
        let mut scratch = AccessScratch::new();
        let mut resolution = self.resolve(ctx, address, size, kind, 0, selected, &mut scratch);
        if let Err(failure) = &resolution {
            return RegMmioReadResult {
                value: invalid,
                result: self.request_error(kind, address, 0, size, failure),
            };
        }
        let mut r = resolution.as_mut().expect("resolution error handled");
        let node = r.node;
        if !r.policy.allow_read {
            self.log_denied(&r, "alias read denied", 0);
            return RegMmioReadResult {
                value: invalid,
                result: denied(r.policy.denied_read),
            };
        }
        if node.transaction_policy.read != ReadMode::Independent {
            return wide_access::read_transaction(self, ctx, &mut r);
        }
        if node.is_wide() {
            return wide_access::read_wide(self, ctx, &mut r);
        }
        if let Err(result) = self.prepare(ctx, &mut r) {
            return RegMmioReadResult { value: invalid, result };
        }
        if !self.pre_resolution(ctx, &r) {
            return RegMmioReadResult {
                value: REG_READ_CALLBACK_ERROR_MAGIC & low_mask(u32::from(size) * 8),
                result: RegMemTxResult::Ok,
            };
        }
        let index = r.linear;
        let before = node.read_scalar(index);
        let mut after = before;
        let mut returned = read_value(node, ctx, &mut after, r.info.bus_mask) & node.value_mask();
        let touched = node.custom().is_some() || after != before;
        if touched {
            node.write_scalar(index, after & node.value_mask());
        }
        r.info.stored_before = before;
        r.info.stored_after = if touched {
            after & node.value_mask()
        } else {
            node.read_scalar(index)
        };
        let mut source_ok = true;
        if let Some(callback) = &node.callbacks().read {
            match callback.call_full(ctx, returned, &r.info) {
                Ok(value) => returned = value & node.value_mask(),
                Err(error) => {
                    let failure = Failure::from_error(error);
                    self.log_error("on_read", &node.name, Some(&r.info), Some(&failure));
                    source_ok = false;
                    returned = REG_READ_CALLBACK_ERROR_MAGIC & node.value_mask();
                }
            }
        }
        let lane = (returned >> (u32::from(r.info.internal_byte_offset) * 8)) & low_mask(u32::from(size) * 8);
        self.access_log(&r, lane, "");
        // A failed `on_read` suppresses the completion event.
        if source_ok {
            if let Some(callback) = &node.callbacks().on_read_complete {
                if let Err(error) = callback.call_full(ctx, returned, &r.info) {
                    let failure = Failure::from_error(error);
                    self.log_error("on_read_complete", &node.name, Some(&r.info), Some(&failure));
                }
            }
        }
        RegMmioReadResult {
            value: lane,
            result: RegMemTxResult::Ok,
        }
    }

    /// Generic write: full access info, policy, transaction or wide handling,
    /// hooks, behavior and callbacks.
    #[inline(never)]
    fn write_slow(&self, ctx: CtxPtr, address: u64, value: RegData, size: u8, selected: AliasEntry) -> RegMmioWriteResult {
        if size_bit(size) == 0 {
            return RegMmioWriteResult { result: RegMemTxResult::Unsupported };
        }
        let kind = RegTransactionKind::Write;
        let mut scratch = AccessScratch::new();
        let mut resolution = self.resolve(ctx, address, size, kind, value, selected, &mut scratch);
        if let Err(failure) = &resolution {
            return RegMmioWriteResult {
                result: self.request_error(kind, address, value, size, failure),
            };
        }
        let mut r = resolution.as_mut().expect("resolution error handled");
        let node = r.node;
        if !r.policy.allow_write {
            self.log_denied(&r, "alias write denied", value);
            return RegMmioWriteResult {
                result: denied(r.policy.denied_write),
            };
        }
        // A built-in read-only register ignores writes before its hooks run.
        if node.plain_ro() {
            if let Err(failure) = self.validate_access(&r) {
                return RegMmioWriteResult {
                    result: self.request_error(kind, address, value, size, &failure),
                };
            }
            self.access_log(&r, r.info.raw_data, "ignored-read-only");
            return RegMmioWriteResult {
                result: RegMemTxResult::Ignored,
            };
        }
        if node.transaction_policy.write != WriteMode::Independent {
            return wide_access::write_transaction(self, ctx, &mut r, value);
        }
        if node.is_wide() {
            return wide_access::write_wide(self, ctx, &mut r, value);
        }
        if let Err(result) = self.prepare(ctx, &mut r) {
            return RegMmioWriteResult { result };
        }
        if !self.pre_resolution(ctx, &r) {
            return RegMmioWriteResult {
                result: RegMemTxResult::Ignored,
            };
        }
        let index = r.linear;
        let old = node.read_scalar(index);
        let mask = r.info.bus_mask & node.writable_mask;
        let input = (old & !r.info.bus_mask) | r.info.bus_data;
        node.write_scalar(index, write_value(node, ctx, old, input, mask) & node.value_mask());
        r.info.stored_before = old;
        r.info.stored_after = node.read_scalar(index);
        self.access_log(&r, r.info.stored_after, "");
        if let Some(callback) = &node.callbacks().on_write {
            if let Err(error) = callback.call_full(ctx, old, &r.info) {
                let failure = Failure::from_error(error);
                self.log_error("on_write", &node.name, Some(&r.info), Some(&failure));
            }
        }
        RegMmioWriteResult {
            result: RegMemTxResult::Ok,
        }
    }
}

// ---------------------------------------------------------------------------
// Logging
// ---------------------------------------------------------------------------

const LOG_FILE: &[u8] = b"regfw";

impl MapCore {
    #[inline(always)]
    pub(crate) fn log_enabled(&self, level: u32) -> bool {
        // SAFETY: `logger` is null or a live hlog logger handle.
        !self.logger.is_null() && unsafe { hlog_enabled(self.logger, level) }
    }

    /// Whether a logger is attached and lets a record through.
    #[inline(always)]
    pub(crate) fn logging(&self) -> bool {
        !self.logger.is_null() && self.logs()
    }

    /// Whether any level the engine logs at is enabled.
    #[cold]
    #[inline(never)]
    fn logs(&self) -> bool {
        [LOG_TRACE, LOG_DEBUG, LOG_WARN, LOG_ERROR].iter().any(|&level| self.log_enabled(level))
    }

    /// Level a register access logs at; `LOG_OFF` when nothing is emitted.
    #[inline(always)]
    fn access_log_level(&self, node: &EntityState) -> u32 {
        if self.logger.is_null() || node.log_policy == LogPolicy::Hidden {
            return LOG_OFF;
        }
        if self.log_enabled(LOG_TRACE) {
            return LOG_TRACE;
        }
        if node.log_policy == LogPolicy::Normal && self.log_enabled(LOG_DEBUG) {
            return LOG_DEBUG;
        }
        LOG_OFF
    }

    /// Writes one record through hlog. Nothing is formatted while the level
    /// is off. Diagnostics never change the outcome of an access.
    pub(crate) fn emit(
        &self,
        level: u32,
        phase: &str,
        name: &str,
        info: Option<&RegAccessInfo<'_>>,
        value: RegData,
        action: &str,
        message: &str,
    ) {
        if !self.log_enabled(level) {
            return;
        }
        let text = format_log_record(level, phase, name, info, value, action, message);
        // SAFETY: all pointers and lengths describe live buffers.
        unsafe {
            hlog_write(
                self.logger,
                level,
                ptr::null(),
                0,
                LOG_FILE.as_ptr(),
                LOG_FILE.len(),
                0,
                text.as_ptr(),
                text.len(),
            );
        }
    }

    pub(crate) fn access_log(&self, r: &Resolution<'_>, value: RegData, action: &str) {
        let level = self.access_log_level(r.node);
        if level != LOG_OFF {
            let name = r.node.display_element_name(r.linear);
            self.emit(
                level,
                if r.info.is_read() { "Read" } else { "Write" },
                &name,
                Some(&r.info),
                value,
                action,
                "",
            );
        }
    }

    fn log_denied(&self, r: &Resolution<'_>, phase: &str, value: RegData) {
        if self.log_enabled(LOG_WARN) {
            self.emit(LOG_WARN, phase, &r.node.name, Some(&r.info), value, "", "");
        }
    }

    pub(crate) fn log_error(&self, phase: &str, name: &str, info: Option<&RegAccessInfo<'_>>, failure: Option<&Failure>) {
        if self.log_enabled(LOG_ERROR) {
            let text = failure.map_or_else(String::new, Failure::text);
            self.emit(LOG_ERROR, phase, name, info, 0, "", &text);
        }
    }

    fn log_frame_error(&self, phase: &str, node: &EntityState, frame: &ScalarAccessFrame<'_>, failure: Option<&Failure>) {
        if self.log_enabled(LOG_ERROR) {
            frame.with_info(|info| self.log_error(phase, &node.name, Some(info), failure));
        }
    }

    #[cold]
    fn warn_truncated_write(&self, address: u64, value: RegData, size: u8) {
        self.emit(
            LOG_WARN,
            "write-truncation",
            &self.name_prefix,
            None,
            value,
            "",
            &format!(
                "write value exceeds access size; high bits discarded (addr=0x{address:08x} size={size}B)"
            ),
        );
    }

    /// Logs a write whose value does not fit its access size. The logger
    /// pointer is tested first, so a map without a logger only loads it.
    #[inline(always)]
    fn warn_if_truncated(&self, address: u64, value: RegData, size: u8) {
        if !self.logger.is_null()
            && size < 8
            && size_bit(size) != 0
            && value >> (size * 8) != 0
            && self.log_enabled(LOG_WARN)
        {
            self.warn_truncated_write(address, value, size);
        }
    }
}

fn route_name(route: AccessRouteKind) -> &'static str {
    match route {
        AccessRouteKind::Direct => "DIRECT",
        AccessRouteKind::Alias => "ALIAS",
        AccessRouteKind::VfToPf => "VF_TO_PF",
        AccessRouteKind::PfToVf => "PF_TO_VF",
        AccessRouteKind::VfToVf => "VF_TO_VF",
        AccessRouteKind::PfToPf => "PF_TO_PF",
    }
}

fn coordinates(index: &RegElementIndex) -> String {
    let mut out = String::new();
    for coordinate in index.coordinates() {
        out.push_str(&format!("[{coordinate}]"));
    }
    out
}

fn identity_text(out: &mut String, i: &RegAccessInfo<'_>) {
    let vf = matches!(i.route.kind, AccessRouteKind::VfToPf | AccessRouteKind::PfToVf | AccessRouteKind::VfToVf);
    if let Some(request) = i.request_identity() {
        out.push_str(&format!(" | {}={request}", if vf { "vf" } else { "id" }));
        if let Some(resolved) = i.resolved_identity().filter(|resolved| *resolved != request) {
            out.push_str(&format!("->{resolved}"));
        }
    }
    if let Some(instance) = i.source_instance.filter(|instance| i.request_identity() != Some(*instance)) {
        out.push_str(&format!(" | src={instance}"));
    }
    if i.request_index != i.index {
        out.push_str(&format!(" | index={}->{}", coordinates(&i.request_index), coordinates(&i.index)));
    }
}

/// Text of one log record (C++ `format_log_record`). Trace, warning and error
/// records carry the full access context.
#[cold]
fn format_log_record(
    level: u32,
    phase: &str,
    name: &str,
    info: Option<&RegAccessInfo<'_>>,
    value: RegData,
    action: &str,
    mut message: &str,
) -> String {
    if !message.is_empty() && info.is_none() {
        return message.to_owned();
    }
    let mut out = String::new();
    let short = name.rsplit('.').next().unwrap_or(name);
    let access = phase == "Write" || phase == "Read";
    let detailed = level == LOG_TRACE || level == LOG_ERROR || level == LOG_WARN;
    if access {
        if let Some(i) = info {
            if i.is_write() {
                out.push_str(&format!("WRITE {short}: 0x{:x} -> 0x{:x}", i.stored_before, i.stored_after));
            } else {
                out.push_str(&format!("READ {short} -> 0x{value:x}"));
            }
            if !action.is_empty() {
                out.push_str(&format!(" | txn={action}"));
            }
            if !detailed {
                out.push_str(&format!(" | addr=0x{:08x} | size={}B", i.address, i.size));
                if i.is_write() {
                    out.push_str(&format!(" | write=0x{:x}", i.raw_data));
                }
                identity_text(&mut out, i);
            }
        }
    } else {
        out.push_str(match level {
            LOG_ERROR => "ERROR ",
            LOG_WARN => "WARN ",
            _ => "",
        });
        out.push_str(&format!("{phase} {short}"));
        if !message.is_empty() {
            out.push_str(&format!(": {message}"));
        }
        message = "";
    }
    if let Some(i) = info.filter(|_| detailed) {
        out.push_str(if level == LOG_TRACE { " | addr: " } else { "\n  addr: " });
        out.push_str(&format!("0x{:08x}", i.address));
        if i.alias_resolved_address != i.address && i.alias_resolved_address != i.resolved_address {
            out.push_str(&format!(" -> alias=0x{:08x}", i.alias_resolved_address));
        }
        if i.resolved_address != i.address {
            out.push_str(&format!(" -> 0x{:08x}", i.resolved_address));
        }
        out.push_str(&format!(" | size={}B", i.size));
        if i.is_write() {
            out.push_str(&format!(" | write=0x{:x}", i.raw_data));
        }
        out.push_str(&format!(" | mask=0x{:x}", i.bus_mask));
        if i.bus_data != i.raw_data || level == LOG_ERROR {
            out.push_str(&format!(" | data=0x{:x}", i.bus_data));
        }
        out.push_str(if level == LOG_TRACE { " | route=" } else { "\n  route=" });
        out.push_str(route_name(i.route.kind));
        identity_text(&mut out, i);
        if let Some(domain) = i.identity_domain() {
            out.push_str(&format!(" | domain={domain}"));
        }
        if !i.access_group.is_empty() {
            out.push_str(&format!(" | group={}", i.access_group));
        }
        for fields in [&i.index_fields, &i.mapped_fields] {
            for field in fields.iter() {
                out.push_str(&format!(" | {}={}", field.name, field.value));
            }
        }
        if level == LOG_ERROR {
            out.push_str(&format!("\n  path={name} | index={}", coordinates(&i.index)));
        }
    }
    if !message.is_empty() {
        out.push_str(&format!("\n  error: {message}"));
    }
    out
}
