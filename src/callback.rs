//! Type-erased callbacks (C++ `detail/callable.hpp`, `detail/access_frames.hpp`).
//!
//! Every callback owns exactly one callable and has no reference count. The
//! typed adapters that wrap user closures live next to the registration APIs;
//! the engine only sees the callable (`target`) and the device (`ctx`) as raw
//! pointers. A callable of at most 16 bytes is stored inline.

use std::alloc::Layout;
use std::cell::UnsafeCell;
use std::mem::{self, MaybeUninit};
use std::ptr::{self, NonNull};
use std::rc::Rc;

use crate::access_info::{RegAccessInfo, ScalarAccessFrame};
use crate::types::{Error, IdentityResolveRequest, RegData, WideRegData};

/// Device context handed to every erased thunk.
pub(crate) type CtxPtr = *mut ();

const INLINE_BYTES: usize = 2 * mem::size_of::<usize>();

/// Storage for one callable: inline for small closures, heap otherwise. The
/// storage moves with its owner, so nothing caches the inline address.
pub(crate) struct CallbackStorage {
    inline: UnsafeCell<[MaybeUninit<usize>; 2]>,
    heap: Option<(NonNull<u8>, Layout)>,
    external: Option<NonNull<u8>>,
    drop_fn: Option<unsafe fn(*mut ())>,
}

impl CallbackStorage {
    pub(crate) fn new<F>(value: F) -> Self {
        let mut storage = Self {
            inline: UnsafeCell::new([MaybeUninit::uninit(); 2]),
            heap: None,
            external: None,
            drop_fn: None,
        };
        if mem::size_of::<F>() == 0 {
            storage.external = Some(NonNull::<F>::dangling().cast());
            mem::forget(value);
        } else if mem::size_of::<F>() <= INLINE_BYTES && mem::align_of::<F>() <= mem::align_of::<usize>() {
            // SAFETY: the inline buffer holds `F` and nothing references it yet.
            unsafe { ptr::write(storage.inline.get().cast::<F>(), value) };
        } else {
            let layout = Layout::new::<F>();
            // SAFETY: `Layout::new` has a non-zero size.
            let target = unsafe { std::alloc::alloc(layout) };
            if target.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            // SAFETY: the allocation succeeded and holds `F`.
            unsafe { ptr::write(target.cast::<F>(), value) };
            // SAFETY: `alloc` returned a non-null pointer.
            let target = unsafe { NonNull::new_unchecked(target) };
            storage.heap = Some((target, layout));
            storage.external = Some(target);
        }
        if mem::needs_drop::<F>() {
            storage.drop_fn = Some(drop_callable::<F>);
        }
        storage
    }

    /// Where the callable lives.
    #[inline(always)]
    pub(crate) fn get(&self) -> *mut () {
        match self.external {
            Some(ptr) => ptr.as_ptr().cast(),
            None => self.inline.get().cast(),
        }
    }
}

unsafe fn drop_callable<F>(target: *mut ()) {
    ptr::drop_in_place(target.cast::<F>());
}

impl Drop for CallbackStorage {
    fn drop(&mut self) {
        struct Deallocate(Option<(NonNull<u8>, Layout)>);
        impl Drop for Deallocate {
            fn drop(&mut self) {
                if let Some((ptr, layout)) = self.0 {
                    // SAFETY: this is the allocation returned by `alloc` above.
                    unsafe { std::alloc::dealloc(ptr.as_ptr(), layout) };
                }
            }
        }
        let deallocate = Deallocate(self.heap);
        // SAFETY: `target` holds the callable installed by `new`, exactly once.
        unsafe {
            if let Some(drop_fn) = self.drop_fn {
                drop_fn(self.get());
            }
        }
        drop(deallocate);
    }
}

/// One erased entry point plus its callable.
pub(crate) struct Erased<Call> {
    storage: CallbackStorage,
    pub(crate) call: Call,
}

impl<Call> Erased<Call> {
    pub(crate) fn new<F>(value: F, call: Call) -> Self {
        Self {
            storage: CallbackStorage::new(value),
            call,
        }
    }

    #[inline(always)]
    pub(crate) fn get(&self) -> *mut () {
        self.storage.get()
    }
}

pub(crate) type PreAccessCall = unsafe fn(*mut (), CtxPtr, &RegAccessInfo) -> Result<(), Error>;
pub(crate) type IdentityCall = unsafe fn(*mut (), CtxPtr, &IdentityResolveRequest) -> Result<u32, Error>;
pub(crate) type ConditionCall = unsafe fn(*mut (), CtxPtr, &RegAccessInfo) -> Result<bool, Error>;
pub(crate) type ScalarWriteCall = unsafe fn(*mut (), CtxPtr, RegData, RegData, RegData) -> RegData;
pub(crate) type ScalarReadBehaviorCall = unsafe fn(*mut (), CtxPtr, &mut RegData, RegData) -> RegData;
pub(crate) type WideWriteCall =
    unsafe fn(*mut (), CtxPtr, &WideRegData, &WideRegData, &WideRegData) -> WideRegData;
pub(crate) type WideReadBehaviorCall =
    unsafe fn(*mut (), CtxPtr, &mut WideRegData, &WideRegData) -> WideRegData;

pub(crate) type PreAccessCallback = Erased<PreAccessCall>;

/// Adapts `Fn(&mut Ctx, &IdentityResolveRequest) -> Result<u32, Error>`.
pub(crate) fn identity_resolver_callback<
    Ctx: 'static,
    F: Fn(&mut Ctx, &IdentityResolveRequest) -> Result<u32, Error> + 'static,
>(
    f: F,
) -> IdentityResolverCallback {
    unsafe fn call<
        Ctx: 'static,
        F: Fn(&mut Ctx, &IdentityResolveRequest) -> Result<u32, Error>,
    >(
        target: *mut (),
        ctx: CtxPtr,
        request: &IdentityResolveRequest,
    ) -> Result<u32, Error> {
        // SAFETY: `target` holds the `F` installed with this thunk, and `ctx`
        // is the device of the current access.
        (*target.cast::<F>())(&mut *ctx.cast::<Ctx>(), request)
    }
    IdentityResolverCallback::new(f, call::<Ctx, F>)
}

/// Adapts `Fn(&mut Ctx, &RegAccessInfo) -> Result<bool, Error>`.
pub(crate) fn condition_callback<
    Ctx: 'static,
    F: Fn(&mut Ctx, &RegAccessInfo) -> Result<bool, Error> + 'static,
>(
    f: F,
) -> ConditionCallback {
    unsafe fn call<Ctx: 'static, F: Fn(&mut Ctx, &RegAccessInfo) -> Result<bool, Error>>(
        target: *mut (),
        ctx: CtxPtr,
        info: &RegAccessInfo,
    ) -> Result<bool, Error> {
        // SAFETY: as `identity_resolver_callback`.
        (*target.cast::<F>())(&mut *ctx.cast::<Ctx>(), info)
    }
    ConditionCallback::new(f, call::<Ctx, F>)
}

pub(crate) fn static_condition_callback<F: Fn(&RegAccessInfo) -> Result<bool, Error> + 'static>(
    f: F,
) -> ConditionCallback {
    unsafe fn call<F: Fn(&RegAccessInfo) -> Result<bool, Error>>(
        target: *mut (),
        _: CtxPtr,
        info: &RegAccessInfo,
    ) -> Result<bool, Error> {
        (*target.cast::<F>())(info)
    }
    ConditionCallback::new(f, call::<F>)
}

/// Adapts an index resolver that needs the full access info.
pub(crate) fn index_resolver_callback<
    Ctx: 'static,
    F: Fn(&mut Ctx, &RegAccessInfo) -> Result<u32, Error> + 'static,
>(
    f: F,
) -> IndexResolverCallback {
    unsafe fn call<Ctx: 'static, F: Fn(&mut Ctx, &RegAccessInfo) -> Result<u32, Error>>(
        target: *mut (),
        ctx: CtxPtr,
        info: &RegAccessInfo,
    ) -> Result<RegData, Error> {
        // SAFETY: as `identity_resolver_callback`.
        (*target.cast::<F>())(&mut *ctx.cast::<Ctx>(), info).map(RegData::from)
    }
    IndexResolverCallback::with_info(f, call::<Ctx, F>)
}

/// Adapts an index resolver that needs only `(identity, logical index)`. The
/// fast path calls it without assembling access info.
pub(crate) fn coordinate_resolver_callback<
    Ctx: 'static,
    F: Fn(&mut Ctx, u32, u32) -> Result<u32, Error> + 'static,
>(
    f: F,
) -> IndexResolverCallback {
    unsafe fn call<Ctx: 'static, F: Fn(&mut Ctx, u32, u32) -> Result<u32, Error>>(
        target: *mut (),
        ctx: CtxPtr,
        id: u32,
        logical: RegData,
    ) -> Result<RegData, Error> {
        // SAFETY: as `identity_resolver_callback`.
        (*target.cast::<F>())(&mut *ctx.cast::<Ctx>(), id, logical as u32).map(RegData::from)
    }
    IndexResolverCallback::with_coordinates(f, call::<Ctx, F>)
}

/// A hook that forwards to a shared one, so one view description can serve
/// several maps.
pub(crate) fn shared_pre_access(callback: Rc<PreAccessCallback>) -> PreAccessCallback {
    unsafe fn call(target: *mut (), ctx: CtxPtr, info: &RegAccessInfo) -> Result<(), Error> {
        // SAFETY: `target` holds the `Rc` installed with this thunk.
        let inner = unsafe { &*target.cast::<Rc<PreAccessCallback>>() };
        // SAFETY: the inner adapter was registered with its own thunk and ctx type.
        unsafe { (inner.call)(inner.get(), ctx, info) }
    }
    PreAccessCallback::new(callback, call)
}

/// Adapts a hook that may fail; the error ends the access.
pub(crate) fn try_pre_access_callback<
    Ctx: 'static,
    F: Fn(&mut Ctx, &RegAccessInfo) -> Result<(), Error> + 'static,
>(
    f: F,
) -> PreAccessCallback {
    unsafe fn call<Ctx: 'static, F: Fn(&mut Ctx, &RegAccessInfo) -> Result<(), Error>>(
        target: *mut (),
        ctx: CtxPtr,
        info: &RegAccessInfo,
    ) -> Result<(), Error> {
        // SAFETY: as `identity_resolver_callback`.
        (*target.cast::<F>())(&mut *ctx.cast::<Ctx>(), info)
    }
    PreAccessCallback::new(f, call::<Ctx, F>)
}

/// Adapts `Fn(&mut Ctx, &RegAccessInfo)` to the erased pre-access entry.
pub(crate) fn pre_access_callback<Ctx: 'static, F: Fn(&mut Ctx, &RegAccessInfo) + 'static>(
    f: F,
) -> PreAccessCallback {
    unsafe fn call<Ctx: 'static, F: Fn(&mut Ctx, &RegAccessInfo)>(
        target: *mut (),
        ctx: CtxPtr,
        info: &RegAccessInfo,
    ) -> Result<(), Error> {
        // SAFETY: `target` holds the `F` installed with this thunk, and `ctx`
        // is the device of the current access.
        ((*target.cast::<F>())(&mut *ctx.cast::<Ctx>(), info), Ok(())).1
    }
    PreAccessCallback::new(f, call::<Ctx, F>)
}
pub(crate) type IdentityResolverCallback = Erased<IdentityCall>;
pub(crate) type ConditionCallback = Erased<ConditionCall>;
pub(crate) type ScalarWriteBehavior = Erased<ScalarWriteCall>;
pub(crate) type ScalarReadBehavior = Erased<ScalarReadBehaviorCall>;
pub(crate) type WideWriteBehavior = Erased<WideWriteCall>;
pub(crate) type WideReadBehavior = Erased<WideReadBehaviorCall>;

/// `on_read` of a 64-bit or narrower register. `full` receives assembled access
/// info; `frame` lets value-only callbacks skip that assembly.
pub(crate) struct ScalarReadSource {
    storage: CallbackStorage,
    full: unsafe fn(*mut (), CtxPtr, RegData, &RegAccessInfo) -> Result<RegData, Error>,
    frame: unsafe fn(*mut (), CtxPtr, RegData, &ScalarAccessFrame) -> Result<RegData, Error>,
}

impl ScalarReadSource {
    pub(crate) fn new<F>(
        value: F,
        full: unsafe fn(*mut (), CtxPtr, RegData, &RegAccessInfo) -> Result<RegData, Error>,
        frame: unsafe fn(*mut (), CtxPtr, RegData, &ScalarAccessFrame) -> Result<RegData, Error>,
    ) -> Self {
        Self {
            storage: CallbackStorage::new(value),
            full,
            frame,
        }
    }

    #[inline(always)]
    pub(crate) fn call_full(
        &self,
        ctx: CtxPtr,
        value: RegData,
        info: &RegAccessInfo,
    ) -> Result<RegData, Error> {
        // SAFETY: callers pass the ctx type the adapter was registered with.
        unsafe { (self.full)(self.storage.get(), ctx, value, info) }
    }

    #[inline(always)]
    pub(crate) fn from_frame(
        &self,
        ctx: CtxPtr,
        value: RegData,
        frame: &ScalarAccessFrame,
    ) -> Result<RegData, Error> {
        // SAFETY: as `call_full`.
        unsafe { (self.frame)(self.storage.get(), ctx, value, frame) }
    }
}

/// `on_read` of a wide register.
pub(crate) struct WideReadSource {
    storage: CallbackStorage,
    full: unsafe fn(*mut (), CtxPtr, &WideRegData, &RegAccessInfo) -> Result<WideRegData, Error>,
}

impl WideReadSource {
    pub(crate) fn new<F>(
        value: F,
        full: unsafe fn(*mut (), CtxPtr, &WideRegData, &RegAccessInfo) -> Result<WideRegData, Error>,
    ) -> Self {
        Self {
            storage: CallbackStorage::new(value),
            full,
        }
    }

    pub(crate) fn call(
        &self,
        ctx: CtxPtr,
        value: &WideRegData,
        info: &RegAccessInfo,
    ) -> Result<WideRegData, Error> {
        // SAFETY: callers pass the ctx type the adapter was registered with.
        unsafe { (self.full)(self.storage.get(), ctx, value, info) }
    }
}

/// `on_write` or `on_read_complete` of a 64-bit or narrower register.
pub(crate) struct EventCallback {
    storage: CallbackStorage,
    full: unsafe fn(*mut (), CtxPtr, RegData, &RegAccessInfo) -> Result<(), Error>,
    frame: Option<unsafe fn(*mut (), CtxPtr, RegData, &ScalarAccessFrame) -> Result<(), Error>>,
}

impl EventCallback {
    pub(crate) fn new<F>(
        value: F,
        full: unsafe fn(*mut (), CtxPtr, RegData, &RegAccessInfo) -> Result<(), Error>,
        frame: Option<unsafe fn(*mut (), CtxPtr, RegData, &ScalarAccessFrame) -> Result<(), Error>>,
    ) -> Self {
        Self {
            storage: CallbackStorage::new(value),
            full,
            frame,
        }
    }

    #[inline(always)]
    pub(crate) fn call_full(&self, ctx: CtxPtr, value: RegData, info: &RegAccessInfo) -> Result<(), Error> {
        // SAFETY: callers pass the ctx type the adapter was registered with.
        unsafe { (self.full)(self.storage.get(), ctx, value, info) }
    }

    /// Fast entry from the scalar fast path. Returns `None` when the callback
    /// has no frame entry and needs fully assembled info instead.
    #[inline(always)]
    pub(crate) fn from_frame(
        &self,
        ctx: CtxPtr,
        value: RegData,
        frame: &ScalarAccessFrame,
    ) -> Result<(), Error> {
        // SAFETY: as `call_full`.
        unsafe {
            match self.frame {
                Some(frame_thunk) => frame_thunk(self.storage.get(), ctx, value, frame),
                None => frame.with_info(|info| (self.full)(self.storage.get(), ctx, value, info)),
            }
        }
    }
}

/// `on_write` or `on_read_complete` of a wide register.
pub(crate) struct WideEventCallback {
    storage: CallbackStorage,
    full: unsafe fn(*mut (), CtxPtr, &WideRegData, &RegAccessInfo) -> Result<(), Error>,
}

impl WideEventCallback {
    pub(crate) fn new<F>(
        value: F,
        full: unsafe fn(*mut (), CtxPtr, &WideRegData, &RegAccessInfo) -> Result<(), Error>,
    ) -> Self {
        Self {
            storage: CallbackStorage::new(value),
            full,
        }
    }

    pub(crate) fn call(&self, ctx: CtxPtr, value: &WideRegData, info: &RegAccessInfo) -> Result<(), Error> {
        // SAFETY: callers pass the ctx type the adapter was registered with.
        unsafe { (self.full)(self.storage.get(), ctx, value, info) }
    }
}

/// Access index resolver (`set_access_resolver`). Exactly one shape is bound:
/// through access info, or by coordinates `(identity, logical value)` only.
pub(crate) struct IndexResolverCallback {
    storage: CallbackStorage,
    full: Option<unsafe fn(*mut (), CtxPtr, &RegAccessInfo) -> Result<RegData, Error>>,
    coordinates: Option<unsafe fn(*mut (), CtxPtr, u32, RegData) -> Result<RegData, Error>>,
}

impl IndexResolverCallback {
    pub(crate) fn with_info<F>(
        value: F,
        full: unsafe fn(*mut (), CtxPtr, &RegAccessInfo) -> Result<RegData, Error>,
    ) -> Self {
        Self {
            storage: CallbackStorage::new(value),
            full: Some(full),
            coordinates: None,
        }
    }

    pub(crate) fn with_coordinates<F>(
        value: F,
        coordinates: unsafe fn(*mut (), CtxPtr, u32, RegData) -> Result<RegData, Error>,
    ) -> Self {
        Self {
            storage: CallbackStorage::new(value),
            full: None,
            coordinates: Some(coordinates),
        }
    }

    /// True when the resolver needs only the identity and the logical value.
    #[inline(always)]
    pub(crate) fn coordinate_only(&self) -> bool {
        self.coordinates.is_some()
    }

    /// Resolves through access info. A coordinate-only resolver receives the
    /// resolved identity (or the source instance) and the logical value.
    pub(crate) fn resolve(&self, ctx: CtxPtr, info: &RegAccessInfo, logical: RegData) -> Result<RegData, Error> {
        // SAFETY: callers pass the ctx type the adapter was registered with.
        unsafe {
            match (self.full, self.coordinates) {
                (Some(full), _) => full(self.storage.get(), ctx, info),
                (_, Some(coordinates)) => coordinates(
                    self.storage.get(),
                    ctx,
                    info.resolved_identity().or(info.source_instance).unwrap_or(0),
                    logical,
                ),
                (None, None) => unreachable!("an index resolver always has an entry"),
            }
        }
    }

    /// Fast entry of a coordinate-only resolver.
    #[inline(always)]
    pub(crate) fn from_coordinates(&self, ctx: CtxPtr, id: u32, logical: RegData) -> Result<RegData, Error> {
        // SAFETY: callers pass the ctx type the adapter was registered with.
        unsafe {
            (self.coordinates.unwrap_unchecked())(self.storage.get(), ctx, id, logical)
        }
    }
}
