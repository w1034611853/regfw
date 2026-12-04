use super::*;

/// 把本地 DSL 生成的寄存器区域挂到一个 64 位总线入口。
pub struct AddressView<Ctx> {
    name: String,
    address: u64,
    region: RegRegion,
    priority: i32,
    access_policy: AliasAccessPolicy,
    route: Option<AccessRoute>,
    pre_access: Option<PreAccessCallback<Ctx>>,
}

impl<Ctx> AddressView<Ctx> {
    pub fn new(name: impl Into<String>, address: u64, region: RegRegion) -> Self {
        Self {
            name: name.into(),
            address,
            region,
            priority: 0,
            access_policy: AliasAccessPolicy::READ_WRITE,
            route: None,
            pre_access: None,
        }
    }

    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    pub fn access_policy(mut self, policy: AliasAccessPolicy) -> Self {
        self.access_policy = policy;
        self
    }

    pub fn route(mut self, route: AccessRoute) -> Self {
        self.route = Some(route);
        self
    }

    pub fn pre_access<F, E>(mut self, hook: F) -> Self
    where
        F: Fn(&mut Ctx, &RegAccessInfo) -> Result<(), E> + Send + Sync + 'static,
        RegCallbackError: From<E>,
    {
        self.pre_access = Some(Arc::new(move |ctx, info| hook(ctx, info).map_err(RegCallbackError::from)));
        self
    }

    fn offset(&self, address: u64) -> Option<u32> {
        let delta = address.checked_sub(self.address)?;
        if delta >= u64::from(self.region.size()) {
            return None;
        }
        Some(self.region.base() + delta as u32)
    }
}

#[derive(Debug)]
pub enum AddressViewMountError {
    LocalRange(RegisterMapError),
    InvalidGuestRange { address: u64, size: u32 },
}

impl fmt::Display for AddressViewMountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalRange(error) => fmt::Display::fmt(error, f),
            Self::InvalidGuestRange { address, size } => {
                write!(f, "Invalid guest view at {address:#x}, size {size:#x}")
            }
        }
    }
}

impl std::error::Error for AddressViewMountError {}

/// 静态入口解析结果。identity 和下标 resolver 在执行 MMIO 时另行调用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestAddressMatch<'a> {
    pub view: &'a str,
    pub local_address: u32,
    pub priority: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestAddressError {
    Unaligned,
    UnsupportedWidth,
    Unmapped,
    Reserved,
    Ambiguous,
    CrossesView,
}

impl GuestAddressError {
    fn result(self) -> RegMemTxResult {
        match self {
            Self::Unaligned | Self::UnsupportedWidth => RegMemTxResult::Unsupported,
            Self::Unmapped | Self::Reserved => RegMemTxResult::DecodeError,
            Self::Ambiguous | Self::CrossesView => RegMemTxResult::AccessError,
        }
    }
}

/// 多个 guest 入口可共享同一份由 Rust DSL 构建的寄存器和值。
///
/// 高优先级 View 的空洞透传，显式保留区阻断。若同一地址有两个同优先级的
/// 不同目标，MMIO 返回 AccessError。回调中的 `address` 保留完整 guest 地址，
/// `resolved_address` 和旧 identity resolver 的 offset 则属于底层 Map。
pub struct RegisterAddressSpace<Ctx> {
    map: RegisterMap<Ctx>,
    views: Vec<AddressView<Ctx>>,
}

impl<Ctx> RegisterAddressSpace<Ctx> {
    pub fn new(mut map: RegisterMap<Ctx>) -> Result<Self, RegisterMapError> {
        map.finalize()?;
        Ok(Self { map, views: Vec::new() })
    }

    pub fn map(&self) -> &RegisterMap<Ctx> {
        &self.map
    }

    pub fn map_mut(&mut self) -> &mut RegisterMap<Ctx> {
        &mut self.map
    }

    pub fn mount(&mut self, view: AddressView<Ctx>) -> Result<(), AddressViewMountError> {
        self.map.check_address_range(view.region.base(), view.region.size())
            .map_err(AddressViewMountError::LocalRange)?;
        let size = view.region.size();
        if view.address % 4 != 0 || view.address.checked_add(u64::from(size) - 1).is_none() {
            return Err(AddressViewMountError::InvalidGuestRange { address: view.address, size });
        }
        let at = self.views.partition_point(|other| other.priority >= view.priority);
        self.views.insert(at, view);
        Ok(())
    }

    fn lookup(&self, address: u64) -> Result<(usize, u32), GuestAddressError> {
        let mut selected = None;
        for (index, view) in self.views.iter().enumerate() {
            if let Some((_, _, priority, _)) = selected {
                if view.priority < priority {
                    break;
                }
            }
            let Some(local) = view.offset(address) else { continue };
            let reserved = self.map.reserved_region_containing(local).is_some();
            let word = (local >> LOOKUP_WORD_SHIFT) as usize;
            let mapped = self.map.lookup.contains(word)
                || self.map.alias_lookup.get(word)
                    .is_some_and(|alias| alias.target_entry != EMPTY_LOOKUP_ENTRY);
            if !reserved && !mapped {
                continue;
            }
            if let Some((previous, previous_local, _, _)) = selected {
                let other: &AddressView<Ctx> = &self.views[previous];
                let same_hook = match (&other.pre_access, &view.pre_access) {
                    (None, None) => true,
                    (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                    _ => false,
                };
                if previous_local == local
                    && other.access_policy == view.access_policy
                    && other.route == view.route
                    && same_hook
                {
                    continue;
                }
                return Err(GuestAddressError::Ambiguous);
            }
            selected = Some((index, local, view.priority, reserved));
        }
        match selected {
            Some((_, _, _, true)) => Err(GuestAddressError::Reserved),
            Some((index, offset, _, false)) => Ok((index, offset)),
            None => Err(GuestAddressError::Unmapped),
        }
    }

    fn decode(&self, address: u64, size: u8) -> Result<(&AddressView<Ctx>, u32), GuestAddressError> {
        if !matches!(size, 1 | 2 | 4 | 8) {
            return Err(GuestAddressError::UnsupportedWidth);
        }
        if address % u64::from(size) != 0 {
            return Err(GuestAddressError::Unaligned);
        }
        let (index, offset) = self.lookup(address)?;
        let view = &self.views[index];
        if u64::from(offset) + u64::from(size) > view.region.end_exclusive() {
            return Err(GuestAddressError::CrossesView);
        }
        if size == 8 {
            let (end_view, _) = self.lookup(address + 4)?;
            if end_view != index {
                return Err(GuestAddressError::CrossesView);
            }
        }
        Ok((view, offset))
    }

    /// 查询静态 View 与本地地址，且不会触发寄存器行为或回调。
    pub fn explain_address(&self, address: u64, size: u8) -> Result<GuestAddressMatch<'_>, GuestAddressError> {
        let (view, local_address) = self.decode(address, size)?;
        Ok(GuestAddressMatch { view: &view.name, local_address, priority: view.priority })
    }

    fn access(&self, address: u64, size: u8) -> Result<(u32, MmioOrigin<Ctx>), GuestAddressError> {
        let (view, local) = self.decode(address, size)?;
        Ok((local, MmioOrigin {
            address,
            route: view.route,
            policy: view.access_policy,
            pre_access: view.pre_access.clone(),
        }))
    }

    pub fn try_mmio_read_sized(&mut self, ctx: &mut Ctx, address: u64, size: u8) -> RegMmioReadResult {
        match self.access(address, size) {
            Ok((local, origin)) => self.map.read_with_origin(ctx, local, size, Some(origin)),
            Err(error) => RegMmioReadResult::failed(RegisterMap::<Ctx>::invalid_read_value(size), error.result()),
        }
    }

    pub fn try_mmio_write_sized(
        &mut self, ctx: &mut Ctx, address: u64, value: RegData, size: u8,
    ) -> RegMmioWriteResult {
        match self.access(address, size) {
            Ok((local, origin)) => self.map.write_with_origin(ctx, local, value, size, Some(origin)),
            Err(error) => RegMmioWriteResult::failed(error.result()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsl_layout_supports_shared_high_views_holes_and_permissions() {
        let mut map = RegisterMap::<Vec<u64>>::new(0x40, "guest", None);
        let mut layout = map.layout("device");
        let background = layout.aperture_at(0, 0x10, "background", |scope| {
            let first = scope.reg::<u32>(0, "first")?.no_log();
            let second = scope.reg::<u32>(4, "second")?.no_log();
            let third = scope.reg::<u32>(8, "third")?.no_log();
            first.write(10);
            second.write(20);
            third.write(30);
            Ok(())
        }).unwrap();
        let overlay = layout.aperture_at(0x10, 0x10, "overlay", |scope| {
            let first = scope.reg::<u32>(0, "first")?.no_log();
            first.write(40);
            scope.reserve(8, 4, "deny")?;
            Ok(first)
        }).unwrap();
        layout.finish().unwrap();

        let primary = 0x12_0000_0000;
        let mirror = 0x34_0000_0000;
        let mut space = RegisterAddressSpace::new(map).unwrap();
        space.mount(AddressView::new("base", primary, background.region().clone())).unwrap();
        space.mount(AddressView::new("overlay", primary, overlay.region().clone())
            .priority(10)
            .pre_access(|ctx: &mut Vec<u64>, info| {
                ctx.push(info.address);
                Ok::<(), RegCallbackError>(())
            })).unwrap();
        space.mount(AddressView::new("mirror", mirror, overlay.region().clone())
            .access_policy(AliasAccessPolicy::READ_ONLY_IGNORE_WRITES)).unwrap();

        let mut addresses = Vec::new();
        assert_eq!(space.explain_address(primary + 4, 4).unwrap().view, "base");
        assert!(addresses.is_empty());
        assert_eq!(space.try_mmio_read_sized(&mut addresses, primary, 4).value, 40);
        assert_eq!(space.try_mmio_read_sized(&mut addresses, primary + 4, 4).value, 20);
        assert_eq!(
            space.try_mmio_read_sized(&mut addresses, primary + 8, 4).result,
            RegMemTxResult::DecodeError
        );
        assert_eq!(space.try_mmio_write_sized(&mut addresses, primary, 41, 4), RegMmioWriteResult::ok());
        assert_eq!(space.try_mmio_write_sized(&mut addresses, mirror, 99, 4), RegMmioWriteResult::ignored());
        assert_eq!(space.try_mmio_read_sized(&mut addresses, mirror, 4).value, 41);
        assert_eq!(addresses, [primary, primary]);
    }
}
