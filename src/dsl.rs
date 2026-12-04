// [PART 5] 声明式寄存器布局 DSL

/// 根布局构造器。
///
/// 支持绝对地址 aperture、重复实例、游标式 `PF + padding + VF*n` 排布、保留区和 alias。
///
/// 布局构建是初始化阶段的 fail-fast 流程，不提供事务回滚；任一构建闭包返回错误后，
/// 应丢弃当前 `RegisterMap` 并重新创建，而不是继续在半完成布局上注册。
pub struct RegLayout<'a, Ctx> {
    map: &'a mut RegisterMap<Ctx>,
    prefix: String,
    cursor: u32,
    claims: Vec<LocalClaim>,
}

impl<'a, Ctx> RegLayout<'a, Ctx> {
    fn new(map: &'a mut RegisterMap<Ctx>, prefix: String) -> Self {
        Self {
            map,
            prefix,
            cursor: 0,
            claims: Vec::new(),
        }
    }

    pub const fn cursor(&self) -> u32 {
        self.cursor
    }

    pub fn set_cursor(&mut self, cursor: u32) -> Result<&mut Self, LayoutError> {
        if self.map.finalized {
            return Err(RegisterMapError::Finalized.into());
        }
        if cursor as u64 > self.map.map_size_bytes as u64 {
            return Err(LayoutError::InvalidRegion {
                base: cursor,
                size: 0,
            });
        }
        self.cursor = cursor;
        Ok(self)
    }

    fn claim(&mut self, base: u32, size: u32, name: String) -> Result<(), LayoutError> {
        if self.map.finalized {
            return Err(RegisterMapError::Finalized.into());
        }
        if size == 0 || base % 4 != 0 || size % 4 != 0 {
            return Err(LayoutError::InvalidRegion { base, size });
        }
        let end = base as u64 + size as u64;
        if end > self.map.map_size_bytes as u64 {
            return Err(LayoutError::InvalidRegion { base, size });
        }
        if let Some(existing) = self
            .claims
            .iter()
            .find(|claim| ranges_overlap(base, size, claim.relative_base, claim.size))
        {
            return Err(LayoutError::RegionOverlap {
                first: name,
                second: existing.name.clone(),
            });
        }
        self.claims
            .push(LocalClaim::contiguous(base, size, name));
        Ok(())
    }

    /// 在绝对地址放置一个 aperture，并在闭包中定义其内部寄存器组。
    pub fn aperture_at<T, F>(
        &mut self,
        base: u32,
        size: u32,
        name: impl AsRef<str>,
        build: F,
    ) -> Result<Placed<T>, LayoutError>
    where
        F: FnOnce(&mut RegScope<'_, Ctx>) -> Result<T, LayoutError>,
    {
        let local_name = name.as_ref();
        let full_name = join_name(&self.prefix, local_name);
        self.claim(base, size, full_name.clone())?;
        let mut scope = RegScope::new(self.map, base, size, full_name.clone());
        let value = build(&mut scope)?;
        Ok(Placed::new(value, RegRegion::new(base, size, full_name)))
    }

    /// 从当前游标放置 aperture，并把游标移动到 aperture 末尾。
    pub fn push_aperture<T, F>(
        &mut self,
        size: u32,
        name: impl AsRef<str>,
        build: F,
    ) -> Result<Placed<T>, LayoutError>
    where
        F: FnOnce(&mut RegScope<'_, Ctx>) -> Result<T, LayoutError>,
    {
        let base = self.cursor;
        let placed = self.aperture_at(base, size, name, build)?;
        self.cursor = base
            .checked_add(size)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        Ok(placed)
    }

    /// 在绝对地址按固定 stride 重复创建多个 aperture。
    pub fn repeat_aperture_at<T, F>(
        &mut self,
        base: u32,
        count: usize,
        stride: u32,
        aperture_size: u32,
        name: impl AsRef<str>,
        mut build: F,
    ) -> Result<Vec<Placed<T>>, LayoutError>
    where
        F: FnMut(&mut RegScope<'_, Ctx>, usize) -> Result<T, LayoutError>,
    {
        if stride < aperture_size {
            return Err(LayoutError::StrideTooSmall {
                stride,
                aperture_size,
            });
        }
        let name = name.as_ref().to_string();
        let mut result = Vec::with_capacity(count);
        for index in 0..count {
            if index > u32::MAX as usize {
                return Err(LayoutError::ArithmeticOverflow);
            }
            let instance_base = base
                .checked_add(
                    (index as u32)
                        .checked_mul(stride)
                        .ok_or(LayoutError::ArithmeticOverflow)?,
                )
                .ok_or(LayoutError::ArithmeticOverflow)?;
            let placed = self.aperture_at(
                instance_base,
                aperture_size,
                format!("{name}[{index}]"),
                |scope| build(scope, index),
            )?;
            self.map.tag_source_instance_in_range(
                instance_base,
                aperture_size,
                index as u32,
            );
            result.push(placed);
        }
        Ok(result)
    }

    /// 从当前游标重复创建 aperture，并把游标移动到全部实例之后。
    pub fn repeat_aperture<T, F>(
        &mut self,
        count: usize,
        stride: u32,
        aperture_size: u32,
        name: impl AsRef<str>,
        build: F,
    ) -> Result<Vec<Placed<T>>, LayoutError>
    where
        F: FnMut(&mut RegScope<'_, Ctx>, usize) -> Result<T, LayoutError>,
    {
        if count > u32::MAX as usize {
            return Err(LayoutError::ArithmeticOverflow);
        }
        let base = self.cursor;
        let result = self.repeat_aperture_at(
            base,
            count,
            stride,
            aperture_size,
            name,
            build,
        )?;
        let repeated_size = if count == 0 {
            0
        } else {
            ((count - 1) as u32)
                .checked_mul(stride)
                .and_then(|value| value.checked_add(aperture_size))
                .ok_or(LayoutError::ArithmeticOverflow)?
        };
        self.cursor = base
            .checked_add(repeated_size)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        Ok(result)
    }

    /// 将当前游标向后移动，并把这段范围注册为不可映射的保留区。
    pub fn padding(
        &mut self,
        size: u32,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        let base = self.cursor;
        let region = self.reserve_at(base, size, name)?;
        self.cursor = base
            .checked_add(size)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        Ok(region)
    }

    pub fn reserve_at(
        &mut self,
        base: u32,
        size: u32,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        let full_name = join_name(&self.prefix, name.as_ref());
        self.claim(base, size, full_name.clone())?;
        Ok(self.map.reserve_region(base, size, full_name)?)
    }

    pub fn alias_region(
        &mut self,
        alias_base: u32,
        target: &RegRegion,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.alias_region_with_policy(
            alias_base,
            target,
            AliasAccessPolicy::READ_WRITE,
            name,
        )
    }

    pub fn alias_region_with_policy(
        &mut self,
        alias_base: u32,
        target: &RegRegion,
        access_policy: AliasAccessPolicy,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.routed_alias_region_with_policy(
            alias_base,
            target,
            AccessRoute::ALIAS,
            access_policy,
            name,
        )
    }

    pub fn routed_alias_region(
        &mut self,
        alias_base: u32,
        target: &RegRegion,
        route: AccessRoute,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.routed_alias_region_with_policy(
            alias_base,
            target,
            route,
            AliasAccessPolicy::READ_WRITE,
            name,
        )
    }

    pub fn routed_alias_region_with_policy(
        &mut self,
        alias_base: u32,
        target: &RegRegion,
        route: AccessRoute,
        access_policy: AliasAccessPolicy,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        let full_name = join_name(&self.prefix, name.as_ref());
        self.claim(alias_base, target.size(), full_name.clone())?;
        Ok(self.map.map_routed_alias_window_with_policy(
            alias_base,
            target.base(),
            target.size(),
            route,
            access_policy,
            full_name,
        )?)
    }

    /// 为一个重复 aperture 声明动态 identity 区域。
    #[allow(clippy::too_many_arguments)]
    pub fn identity_repeat_window(
        &mut self,
        base: u32,
        count: usize,
        stride: u32,
        aperture_size: u32,
        region_offset: u32,
        region_size: u32,
        domain: u32,
        mode: IdentityRemapMode,
        name: impl Into<String>,
    ) -> Result<(), LayoutError> {
        self.identity_repeat_window_with_trace(
            base,
            count,
            stride,
            aperture_size,
            region_offset,
            region_size,
            domain,
            mode,
            None,
            name,
        )
    }

/// 为一个重复 aperture 声明动态 identity 区域，并配置人类可读 Trace 标签。
    #[allow(clippy::too_many_arguments)]
    pub fn identity_repeat_window_with_trace(
        &mut self,
        base: u32,
        count: usize,
        stride: u32,
        aperture_size: u32,
        region_offset: u32,
        region_size: u32,
        domain: u32,
        mode: IdentityRemapMode,
        trace_labels: Option<IdentityTraceLabels>,
        name: impl Into<String>,
    ) -> Result<(), LayoutError> {
        let name = name.into();
        Ok(self.map.register_identity_repeat_window_with_trace(
            base,
            count,
            stride,
            aperture_size,
            region_offset,
            region_size,
            domain,
            mode,
            trace_labels,
            join_name(&self.prefix, &name),
        )?)
    }

    /// 在已经声明好的顶层 aperture 内创建普通 alias。
    ///
    /// 与 [`RegLayout::alias_region`] 不同，本方法不会再次 claim 整个 source 区域，
    /// 因而可以在 `single` / `repeat` aperture 全部创建完成后，再以声明式方式为
    /// aperture 内部的空洞添加 alias。底层仍会检查 alias source 是否与真实寄存器、
    /// reserve 或其他 alias 重叠。
    pub fn alias_in_aperture(
        &mut self,
        alias_base: u32,
        target: &RegRegion,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.alias_in_aperture_with_policy(
            alias_base,
            target,
            AliasAccessPolicy::READ_WRITE,
            name,
        )
    }

    pub fn alias_in_aperture_with_policy(
        &mut self,
        alias_base: u32,
        target: &RegRegion,
        access_policy: AliasAccessPolicy,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.routed_alias_in_aperture_with_policy(
            alias_base,
            target,
            AccessRoute::ALIAS,
            access_policy,
            name,
        )
    }

    /// 在已经声明好的顶层 aperture 内创建带路由标签的 alias。
    ///
    /// `alias_base` 必须完整落在某一个已创建 aperture 内；目标区域可来自任意
    /// `BuiltBundle::export()`。该接口专门服务于声明式设备布局宏中的 `aliases`。
    pub fn routed_alias_in_aperture(
        &mut self,
        alias_base: u32,
        target: &RegRegion,
        route: AccessRoute,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.routed_alias_in_aperture_with_policy(
            alias_base,
            target,
            route,
            AliasAccessPolicy::READ_WRITE,
            name,
        )
    }

    /// 在 aperture 内创建带路由标签和独立访问权限的 alias。
    pub fn routed_alias_in_aperture_with_policy(
        &mut self,
        alias_base: u32,
        target: &RegRegion,
        route: AccessRoute,
        access_policy: AliasAccessPolicy,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        let size = target.size();
        if !self
            .claims
            .iter()
            .any(|claim| claim.contains_contiguous_range(alias_base, size))
        {
            return Err(LayoutError::InvalidRegion {
                base: alias_base,
                size,
            });
        }

        let full_name = join_name(&self.prefix, name.as_ref());
        Ok(self.map.map_routed_alias_window_with_policy(
            alias_base,
            target.base(),
            size,
            route,
            access_policy,
            full_name,
        )?)
    }

    /// 完成布局并冻结 RegisterMap。
    pub fn finish(self) -> Result<(), LayoutError> {
        self.map.finalize()?;
        Ok(())
    }
}

/// 一个 aperture 内部的相对地址作用域。
///
/// `RegScope` 自动给寄存器名称增加层级前缀，并检查所有子组、保留区和 alias
/// 是否落在本 aperture 内部。用户只需要写相对地址。
pub struct RegScope<'a, Ctx> {
    map: &'a mut RegisterMap<Ctx>,
    base: u32,
    size: u32,
    prefix: String,
    claims: Vec<LocalClaim>,
    default_reset_scope: ResetScope,
}

impl<'a, Ctx> RegScope<'a, Ctx> {
    fn new(map: &'a mut RegisterMap<Ctx>, base: u32, size: u32, prefix: String) -> Self {
        Self {
            map,
            base,
            size,
            prefix,
            claims: Vec::new(),
            default_reset_scope: ResetScope::Global,
        }
    }

    pub fn region(&self) -> RegRegion {
        RegRegion::new(self.base, self.size, self.prefix.clone())
    }

    pub const fn base(&self) -> u32 {
        self.base
    }

    pub const fn size(&self) -> u32 {
        self.size
    }

    /// 设置当前 scope 内后续创建寄存器的默认 reset scope。
    ///
    /// 该 scope 下随后创建的寄存器会继承此 reset scope；嵌套 group 也会继承。
    pub fn set_default_reset_scope(&mut self, scope: ResetScope) -> &mut Self {
        self.default_reset_scope = scope;
        self
    }

    /// 返回当前作用域默认的 reset scope。
    pub const fn default_reset_scope(&self) -> ResetScope {
        self.default_reset_scope
    }

    fn claim(
        &mut self,
        relative_base: u32,
        size: u32,
        name: String,
    ) -> Result<(), LayoutError> {
        if self.map.finalized {
            return Err(RegisterMapError::Finalized.into());
        }
        if size == 0 || relative_base % 4 != 0 || size % 4 != 0 {
            return Err(LayoutError::InvalidRegion {
                base: relative_base,
                size,
            });
        }
        if relative_base as u64 + size as u64 > self.size as u64 {
            return Err(LayoutError::RegionOutsideParent {
                parent: self.prefix.clone(),
                relative_base,
                size,
                parent_size: self.size,
            });
        }
        if let Some(existing) = self
            .claims
            .iter()
            .find(|claim| claim.overlaps(relative_base, size))
        {
            return Err(LayoutError::RegionOverlap {
                first: name,
                second: existing.name.clone(),
            });
        }
        self.claims
            .push(LocalClaim::contiguous(relative_base, size, name));
        Ok(())
    }

    /// 声明一组离散占用区间。
    ///
    /// 主要用于 multistride 数组。与连续 `claim()` 不同，本方法只把每个真实
    /// 寄存器元素占用的 4/8 字节登记为已使用，stride 形成的地址洞仍可由其他
    /// 寄存器数组交织使用。
    fn claim_sparse(
        &mut self,
        ranges: Vec<(u32, u32)>,
        name: String,
    ) -> Result<(), LayoutError> {
        if self.map.finalized {
            return Err(RegisterMapError::Finalized.into());
        }
        if ranges.is_empty() {
            return Err(LayoutError::InvalidRegion { base: 0, size: 0 });
        }

        // 先验证每个离散元素均在当前 scope 内，并检测数组自身地址重复。
        for (index, &(base, size)) in ranges.iter().enumerate() {
            if size == 0 || base % 4 != 0 || size % 4 != 0 {
                return Err(LayoutError::InvalidRegion { base, size });
            }
            if base as u64 + size as u64 > self.size as u64 {
                return Err(LayoutError::RegionOutsideParent {
                    parent: self.prefix.clone(),
                    relative_base: base,
                    size,
                    parent_size: self.size,
                });
            }

            if let Some(&(other_base, other_size)) = ranges[..index]
                .iter()
                .find(|&&(other_base, other_size)| {
                    ranges_overlap(base, size, other_base, other_size)
                })
            {
                return Err(LayoutError::RegionOverlap {
                    first: format!("{name}@{base:#x}"),
                    second: format!("{name}@{other_base:#x}+{other_size:#x}"),
                });
            }

            if let Some(existing) = self
                .claims
                .iter()
                .find(|claim| claim.overlaps(base, size))
            {
                return Err(LayoutError::RegionOverlap {
                    first: format!("{name}@{base:#x}"),
                    second: existing.name.clone(),
                });
            }
        }

        self.claims.push(LocalClaim::sparse(ranges, name));
        Ok(())
    }

/// 在当前组中创建一个标量寄存器。
    pub fn reg<T: RegisterValue>(
        &mut self,
        relative_offset: u32,
        name: impl AsRef<str>,
    ) -> Result<TypedReg<T, Ctx>, LayoutError> {
        let value_size = validate_register_value_type::<T>();
        let occupied = if value_size == 8 { 8 } else { 4 };
        let full_name = join_name(&self.prefix, name.as_ref());
        self.claim(relative_offset, occupied, full_name.clone())?;
        let absolute = self
            .base
            .checked_add(relative_offset)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        Ok(self.map.try_create_reg::<T>(absolute, &full_name)?)
    }

    /// 在当前组中创建多维、非连续 stride 寄存器数组。
    ///
    /// 精确地址冲突由底层稀疏表检查；本方法还会验证数组最大地址不越过当前 aperture。
    pub fn reg_multistride<T: RegisterValue>(
        &mut self,
        relative_offset: u32,
        dims: Vec<usize>,
        strides: Vec<u32>,
        name: impl AsRef<str>,
    ) -> Result<TypedReg<T, Ctx, DynamicIndex>, LayoutError> {
        let value_size = validate_register_value_type::<T>();
        let occupied = if value_size == 8 { 8 } else { 4 };
        let (absolute, full_name) =
            self.claim_multistride(relative_offset, &dims, &strides, occupied, name.as_ref())?;
        Ok(self.map.try_create_reg_multistride::<T>(absolute, dims, strides, &full_name)?)
    }

    fn claim_multistride(
        &mut self,
        relative_offset: u32,
        dims: &[usize],
        strides: &[u32],
        occupied: u32,
        name: &str,
    ) -> Result<(u32, String), LayoutError> {
        if dims.len() != strides.len() {
            return Err(RegisterMapError::DimensionStrideMismatch {
                dims: dims.len(),
                strides: strides.len(),
            }
            .into());
        }
        if dims.iter().any(|&dim| dim == 0) {
            return Err(RegisterMapError::ZeroDimension.into());
        }
        if relative_offset % 4 != 0 {
            return Err(RegisterMapError::UnalignedBase(
                self.base
                    .checked_add(relative_offset)
                    .ok_or(LayoutError::ArithmeticOverflow)?,
            )
            .into());
        }
        if let Some(&stride) = strides.iter().find(|&&stride| stride % 4 != 0) {
            return Err(RegisterMapError::UnalignedStride(stride).into());
        }
        let mut max_delta = 0u64;
        for (&dim, &stride) in dims.iter().zip(strides) {
            max_delta = max_delta
                .checked_add(
                    ((dim - 1) as u64)
                        .checked_mul(stride as u64)
                        .ok_or(LayoutError::ArithmeticOverflow)?,
                )
                .ok_or(LayoutError::ArithmeticOverflow)?;
        }
        let end = relative_offset as u64 + max_delta + u64::from(occupied);
        if end > self.size as u64 {
            return Err(LayoutError::RegionOutsideParent {
                parent: self.prefix.clone(),
                relative_base: relative_offset,
                size: end.saturating_sub(relative_offset as u64) as u32,
                parent_size: self.size,
            });
        }

        // 按每个数组元素的真实地址登记离散 claim，不能把首尾之间的空洞
        // 当作整段占用。否则下面这种合法交织布局会被误判为重叠：
        // MAP[n]    = 0x8200 + n * 0x40
        // WEIGHT[n] = 0x8204 + n * 0x40
        // MODE[n]   = 0x8208 + n * 0x40
        let total = checked_dims_product(dims)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        let mut occupied_ranges = Vec::with_capacity(total);

        for linear in 0..total {
            let mut remaining = linear;
            let mut delta = 0u64;
            for dim_index in (0..dims.len()).rev() {
                let coord = remaining % dims[dim_index];
                remaining /= dims[dim_index];
                delta = delta
                    .checked_add(
                        (coord as u64)
                            .checked_mul(strides[dim_index] as u64)
                            .ok_or(LayoutError::ArithmeticOverflow)?,
                    )
                    .ok_or(LayoutError::ArithmeticOverflow)?;
            }

            let element_base = (relative_offset as u64)
                .checked_add(delta)
                .ok_or(LayoutError::ArithmeticOverflow)?;
            if element_base > u32::MAX as u64 {
                return Err(LayoutError::ArithmeticOverflow);
            }
            occupied_ranges.push((element_base as u32, occupied));
        }

        let full_name = join_name(&self.prefix, name);
        self.claim_sparse(occupied_ranges, full_name.clone())?;
        let absolute = self
            .base
            .checked_add(relative_offset)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        Ok((absolute, full_name))
    }

    /// 在当前作用域中放置一个嵌套寄存器组。
    pub fn group_at<T, F>(
        &mut self,
        relative_base: u32,
        size: u32,
        name: impl AsRef<str>,
        build: F,
    ) -> Result<Placed<T>, LayoutError>
    where
        F: FnOnce(&mut RegScope<'_, Ctx>) -> Result<T, LayoutError>,
    {
        let full_name = join_name(&self.prefix, name.as_ref());
        self.claim(relative_base, size, full_name.clone())?;
        let absolute = self
            .base
            .checked_add(relative_base)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        let mut child = RegScope::new(self.map, absolute, size, full_name.clone());
        child.default_reset_scope = self.default_reset_scope;
        let value = build(&mut child)?;
        Ok(Placed::new(value, RegRegion::new(absolute, size, full_name)))
    }

    /// 在当前作用域中按固定 stride 重复放置嵌套组。
    pub fn repeat_group_at<T, F>(
        &mut self,
        relative_base: u32,
        count: usize,
        stride: u32,
        aperture_size: u32,
        name: impl AsRef<str>,
        mut build: F,
    ) -> Result<Vec<Placed<T>>, LayoutError>
    where
        F: FnMut(&mut RegScope<'_, Ctx>, usize) -> Result<T, LayoutError>,
    {
        if stride < aperture_size {
            return Err(LayoutError::StrideTooSmall {
                stride,
                aperture_size,
            });
        }
        let name = name.as_ref().to_string();
        let mut result = Vec::with_capacity(count);
        for index in 0..count {
            if index > u32::MAX as usize {
                return Err(LayoutError::ArithmeticOverflow);
            }
            let instance_rel = relative_base
                .checked_add(
                    (index as u32)
                        .checked_mul(stride)
                        .ok_or(LayoutError::ArithmeticOverflow)?,
                )
                .ok_or(LayoutError::ArithmeticOverflow)?;
            let full_name = join_name(&self.prefix, &format!("{name}[{index}]"));
            self.claim(instance_rel, aperture_size, full_name.clone())?;
            let absolute = self
                .base
                .checked_add(instance_rel)
                .ok_or(LayoutError::ArithmeticOverflow)?;
            let mut child = RegScope::new(self.map, absolute, aperture_size, full_name.clone());
            child.default_reset_scope = self.default_reset_scope;
            let value = build(&mut child, index)?;
            drop(child);
            self.map.tag_source_instance_in_range(
                absolute,
                aperture_size,
                index as u32,
            );
            result.push(Placed::new(
                value,
                RegRegion::new(absolute, aperture_size, full_name),
            ));
        }
        Ok(result)
    }

    pub fn reserve(
        &mut self,
        relative_base: u32,
        size: u32,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        let full_name = join_name(&self.prefix, name.as_ref());
        self.claim(relative_base, size, full_name.clone())?;
        let absolute = self
            .base
            .checked_add(relative_base)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        Ok(self.map.reserve_region(absolute, size, full_name)?)
    }

    pub fn alias(
        &mut self,
        relative_base: u32,
        target: &RegRegion,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.alias_with_policy(
            relative_base,
            target,
            AliasAccessPolicy::READ_WRITE,
            name,
        )
    }

    pub fn alias_with_policy(
        &mut self,
        relative_base: u32,
        target: &RegRegion,
        access_policy: AliasAccessPolicy,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.routed_alias_with_policy(
            relative_base,
            target,
            AccessRoute::ALIAS,
            access_policy,
            name,
        )
    }

    pub fn routed_alias(
        &mut self,
        relative_base: u32,
        target: &RegRegion,
        route: AccessRoute,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.routed_alias_with_policy(
            relative_base,
            target,
            route,
            AliasAccessPolicy::READ_WRITE,
            name,
        )
    }

    pub fn routed_alias_with_policy(
        &mut self,
        relative_base: u32,
        target: &RegRegion,
        route: AccessRoute,
        access_policy: AliasAccessPolicy,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        let full_name = join_name(&self.prefix, name.as_ref());
        self.claim(relative_base, target.size(), full_name.clone())?;
        let absolute = self
            .base
            .checked_add(relative_base)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        Ok(self.map.map_routed_alias_window_with_policy(
            absolute,
            target.base(),
            target.size(),
            route,
            access_policy,
            full_name,
        )?)
    }
}

// [PART 6] 强类型寄存器表单 DSL (Typed Register Table DSL)

/// 返回闭区间 `[start, end]` 对应的 64 位寄存器掩码。
///
/// # Panics
///
/// 当 `start > end` 或 `end >= 64` 时 panic。表单通常在设备初始化阶段构造，
/// 因此非法 bit 范围会以 fail-fast 方式尽早暴露。
#[inline]
pub fn register_bit_range_mask(start: u32, end: u32) -> RegData {
    assert!(start <= end, "invalid register bit range: {start}..={end}");
    assert!(end < 64, "register bit index {end} exceeds RegData width");
    if start == 0 && end == 63 {
        RegData::MAX
    } else {
        let width = end - start + 1;
        (((1u128 << width) - 1) << start) as RegData
    }
}

/// 寄存器表单中可声明的访问行为。
///
/// `RegisterAccess` 与底层 [`FieldBehavior`] 分开保存，主要目的是：
///
/// - 表单元数据可以保留行为名称；
/// - mixed field 可以递归描述每一段 bit 的行为；
/// - 创建寄存器时再生成真正的闭包行为。
#[derive(Clone)]
pub enum RegisterAccess {
    Rw,
    Ro,
    Wc,
    W1c,
    W1s,
    W0c,
    W0s,
    Rc,
    WriteOnly,
    W1Pulse,
    Rwsc,
    RwscImmediate,
    IntWc,
    Mixed(Vec<RegisterAccessRule>),
    Custom {
        name: String,
        behavior: FieldBehavior,
    },
}

impl RegisterAccess {
    /// 创建带名称的自定义访问行为。
    pub fn custom(name: impl Into<String>, behavior: FieldBehavior) -> Self {
        Self::Custom {
            name: name.into(),
            behavior,
        }
    }

    /// 将表单行为转换成底层读写闭包。
    pub fn behavior(&self) -> FieldBehavior {
        match self {
            RegisterAccess::Rw => behaviors::rw(),
            RegisterAccess::Ro => behaviors::ro(),
            RegisterAccess::Wc => behaviors::wc(),
            RegisterAccess::W1c => behaviors::w1c(),
            RegisterAccess::W1s => behaviors::w1s(),
            RegisterAccess::W0c => behaviors::w0c(),
            RegisterAccess::W0s => behaviors::w0s(),
            RegisterAccess::Rc => behaviors::rc(),
            RegisterAccess::WriteOnly => behaviors::write_only(),
            RegisterAccess::W1Pulse => behaviors::w1_pulse(),
            RegisterAccess::Rwsc => behaviors::rwsc(),
            RegisterAccess::RwscImmediate => behaviors::rwsc_immediate(),
            RegisterAccess::IntWc => behaviors::int_wc(),
            RegisterAccess::Mixed(rules) => behaviors::mixed(
                rules
                    .iter()
                    .map(|rule| behaviors::Rule {
                        mask: rule.mask,
                        behavior: rule.access.behavior(),
                    })
                    .collect(),
            ),
            RegisterAccess::Custom { behavior, .. } => behavior.clone(),
        }
    }

    /// 返回适合日志、文档和自动生成报告使用的行为描述。
    pub fn describe(&self) -> String {
        match self {
            RegisterAccess::Rw => "rw".to_string(),
            RegisterAccess::Ro => "ro".to_string(),
            RegisterAccess::Wc => "wc".to_string(),
            RegisterAccess::W1c => "w1c".to_string(),
            RegisterAccess::W1s => "w1s".to_string(),
            RegisterAccess::W0c => "w0c".to_string(),
            RegisterAccess::W0s => "w0s".to_string(),
            RegisterAccess::Rc => "rc".to_string(),
            RegisterAccess::WriteOnly => "write_only".to_string(),
            RegisterAccess::W1Pulse => "w1_pulse".to_string(),
            RegisterAccess::Rwsc => "rwsc".to_string(),
            RegisterAccess::RwscImmediate => "rwsc_immediate".to_string(),
            RegisterAccess::IntWc => "int_wc".to_string(),
            RegisterAccess::Custom { name, .. } => format!("custom({name})"),
            RegisterAccess::Mixed(rules) => {
                let mut text = String::from("mixed{");
                for (index, rule) in rules.iter().enumerate() {
                    if index != 0 {
                        text.push_str(", ");
                    }
                    text.push_str(&format!("{:#018x}:{}", rule.mask, rule.access.describe()));
                }
                text.push('}');
                text
            }
        }
    }
}

impl fmt::Debug for RegisterAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

/// mixed register 中一段 bit mask 的行为描述。
#[derive(Clone, Debug)]
pub struct RegisterAccessRule {
    pub mask: RegData,
    pub access: RegisterAccess,
}

impl RegisterAccessRule {
    pub fn new(mask: RegData, access: RegisterAccess) -> Self {
        assert!(mask != 0, "RegisterAccessRule mask must not be zero");
        Self { mask, access }
    }
}

/// 一行寄存器表单的静态配置。
///
/// `RegisterSpec` 不携带 `T`。具体的强类型由 [`register_bundle!`] 每个字段的
/// `field: Type` 声明提供，所以不同位域类型仍然保留完整编译期类型检查。
#[derive(Clone)]
pub struct RegisterSpec {
    offset: u32,
    reset_value: RegData,
    writable_mask: RegData,
    access: RegisterAccess,
    dims: Option<Vec<usize>>,
    strides: Option<Vec<u32>>,
    log_policy: LogPolicy,
    snapshot_kind: SnapshotKind,
    snapshot_stable_id: Option<String>,
    snapshot_order: Option<u32>,
    apply_reset_immediately: bool,
    reset_domains: ResetDomains,
    reset_scope: Option<ResetScope>,
    access_width_policy: RegisterAccessWidthPolicy,
    split64_policy: Split64Policy,
}

impl fmt::Debug for RegisterSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisterSpec")
            .field("offset", &format_args!("{:#x}", self.offset))
            .field("reset_value", &format_args!("{:#x}", self.reset_value))
            .field("writable_mask", &format_args!("{:#x}", self.writable_mask))
            .field("access", &self.access)
            .field("dims", &self.dims)
            .field("strides", &self.strides)
            .field("log_policy", &self.log_policy)
            .field("snapshot_kind", &self.snapshot_kind)
            .field("snapshot_stable_id", &self.snapshot_stable_id)
            .field("snapshot_order", &self.snapshot_order)
            .field("apply_reset_immediately", &self.apply_reset_immediately)
            .field("reset_domains", &self.reset_domains)
            .field("reset_scope", &self.reset_scope)
            .field("access_width_policy", &self.access_width_policy)
            .field("split64_policy", &self.split64_policy)
            .finish()
    }
}

impl RegisterSpec {
    /// 创建一个标量寄存器表项。
    ///
    /// 默认值为：reset=0、全宽可写、RW、Normal log、Migratable snapshot。
    pub fn new(offset: u32) -> Self {
        Self {
            offset,
            reset_value: 0,
            writable_mask: RegData::MAX,
            access: RegisterAccess::Rw,
            dims: None,
            strides: None,
            log_policy: LogPolicy::Normal,
            snapshot_kind: SnapshotKind::Migratable,
            snapshot_stable_id: None,
            snapshot_order: None,
            apply_reset_immediately: true,
            reset_domains: ResetDomains::STANDARD,
            reset_scope: None,
            access_width_policy: RegisterAccessWidthPolicy::LEGACY,
            split64_policy: Split64Policy::INDEPENDENT,
        }
    }

    pub const fn offset_value(&self) -> u32 {
        self.offset
    }

    pub const fn reset_value(&self) -> RegData {
        self.reset_value
    }

    pub const fn writable_mask(&self) -> RegData {
        self.writable_mask
    }

    pub fn access_value(&self) -> &RegisterAccess {
        &self.access
    }

    pub fn dimensions(&self) -> Option<&[usize]> {
        self.dims.as_deref()
    }

    pub fn strides(&self) -> Option<&[u32]> {
        self.strides.as_deref()
    }

    pub fn reset(mut self, value: RegData) -> Self {
        self.reset_value = value;
        self
    }

    pub fn mask(mut self, mask: RegData) -> Self {
        self.writable_mask = mask;
        self
    }

    pub fn access(mut self, access: RegisterAccess) -> Self {
        self.access = access;
        self
    }

    /// 声明多维寄存器数组。
    ///
    /// `dims` 与 `strides` 的长度必须相同。stride 单位是字节。
    pub fn multistride(mut self, dims: &[usize], strides: &[u32]) -> Self {
        assert_eq!(
            dims.len(),
            strides.len(),
            "RegisterSpec dimensions/strides length mismatch"
        );
        assert!(!dims.is_empty(), "multistride dimensions must not be empty");
        assert!(
            dims.iter().all(|&dim| dim != 0),
            "multistride dimensions must not contain zero"
        );
        self.dims = Some(dims.to_vec());
        self.strides = Some(strides.to_vec());
        self
    }
pub fn log(mut self, policy: LogPolicy) -> Self {
        self.log_policy = policy;
        self
    }

    pub fn snapshot(mut self, kind: SnapshotKind) -> Self {
        self.snapshot_kind = kind;
        self
    }

    pub fn snapshot_stable_id(mut self, stable_id: impl Into<String>) -> Self {
        self.snapshot_stable_id = Some(stable_id.into());
        self
    }

    pub fn snapshot_order(mut self, order: u32) -> Self {
        self.snapshot_order = Some(order);
        self
    }

    /// 默认构建 Bundle 时会立即把 `reset_value` 写入节点数据。
    /// 调用此方法后，只设置后续 reset 值，当前数据保持创建时的 0。
    pub fn defer_initial_reset(mut self) -> Self {
        self.apply_reset_immediately = false;
        self
    }


    pub fn reset_domains(mut self, domains: ResetDomains) -> Self {
        self.reset_domains = domains;
        self
    }

    /// 显式覆盖布局 scope 提供的默认 reset scope。
    pub fn reset_scope(mut self, scope: ResetScope) -> Self {
        self.reset_scope = Some(scope);
        self
    }

    pub fn access_widths(mut self, policy: RegisterAccessWidthPolicy) -> Self {
        self.access_width_policy = policy;
        self
    }

    pub fn split64(mut self, policy: Split64Policy) -> Self {
        self.split64_policy = policy;
        self
    }

    /// 根据本表项创建一个强类型寄存器句柄。
    pub fn instantiate<T: RegisterValue, Ctx, R>(
        &self,
        registrar: &mut R,
        name: &str,
    ) -> Result<TypedReg<T, Ctx, DynamicIndex>, LayoutError>
    where
        R: RegRegistrar<Ctx> + ?Sized,
    {
        let value_mask = mask_for_bytes(validate_register_value_type::<T>());
        let mut reg = registrar.create_from_spec::<T>(self, name)?;
        reg = reg.with_mask(self.writable_mask & value_mask);
        reg = if self.apply_reset_immediately {
            reg.with_reset_and_apply(self.reset_value & value_mask)
        } else {
            reg.with_reset(self.reset_value & value_mask)
        };
        reg = reg.with_behavior(self.access.behavior());
        reg = reg.with_reset_domains(self.reset_domains);
        if let Some(scope) = self.reset_scope {
            reg = reg.with_reset_scope(scope);
        }
        reg = reg.with_access_width_policy(self.access_width_policy);
        if validate_register_value_type::<T>() == 8 {
            reg = reg.with_split64_policy(self.split64_policy);
        } else {
            assert_eq!(
                self.split64_policy,
                Split64Policy::INDEPENDENT,
                "split64 policy requires an 8-byte register type"
            );
        }
        reg = match self.log_policy {
            LogPolicy::Normal => reg,
            LogPolicy::Trace => reg.log_on_trace(),
            LogPolicy::Hidden => reg.no_log(),
        };
        reg = match self.snapshot_kind {
            SnapshotKind::Migratable => reg.snapshot_migratable(),
            SnapshotKind::Derived => reg.snapshot_derived(),
            SnapshotKind::Transient => reg.snapshot_transient(),
        };
        if let Some(stable_id) = &self.snapshot_stable_id {
            reg = reg.with_snapshot_stable_id(stable_id.clone());
        }
        if let Some(order) = self.snapshot_order {
            reg = reg.with_snapshot_order(order);
        }
        Ok(reg)
    }

    /// 按编译期 index shape 构建强类型寄存器句柄。
    ///
    /// 新属性式 `register_bundle!` 使用该入口，把 `array.dimensions` 的维数编码进
    /// `TypedReg<T, Ctx, I>`。维数不一致属于布局定义错误，在初始化阶段直接失败。
    pub fn instantiate_indexed<T, Ctx, R, I>(
        &self,
        registrar: &mut R,
        name: &str,
    ) -> Result<TypedReg<T, Ctx, I>, LayoutError>
    where
        T: RegisterValue,
        R: RegRegistrar<Ctx> + ?Sized,
        I: RegIndexShape,
    {
        let actual_rank = self.dims.as_ref().map_or(1, |dims| dims.len());
        if let Some(expected_rank) = I::RANK {
            if actual_rank != expected_rank {
                return Err(LayoutError::IndexRankMismatch {
                    register: name.to_string(),
                    expected: expected_rank,
                    actual: actual_rank,
                });
            }
        }

        Ok(self
            .instantiate::<T, Ctx, R>(registrar, name)?
            .retype_index::<I>())
    }

    pub fn metadata<T: RegisterValue>(&self, name: &str) -> RegisterMetadata {
        RegisterMetadata {
            name: name.to_string(),
            rust_type: type_name::<T>().to_string(),
            offset: self.offset,
            width_bytes: T::BYTES,
            reset_value: self.reset_value,
            writable_mask: self.writable_mask,
            access: self.access.describe(),
            dims: self.dims.clone().unwrap_or_else(|| vec![1]),
            strides: self.strides.clone().unwrap_or_else(|| vec![0]),
            log_policy: self.log_policy,
            snapshot_kind: self.snapshot_kind,
            snapshot_stable_id: self.snapshot_stable_id.clone(),
            snapshot_order: self.snapshot_order,
            reset_domains: self.reset_domains,
            reset_scope: self.reset_scope,
            access_width_policy: self.access_width_policy,
            split64_policy: self.split64_policy,
        }
    }
}

/// 宏生成的、可用于文档与调试的寄存器元数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisterMetadata {
    pub name: String,
    pub rust_type: String,
    pub offset: u32,
    pub width_bytes: usize,
    pub reset_value: RegData,
    pub writable_mask: RegData,
    pub access: String,
    pub dims: Vec<usize>,
    pub strides: Vec<u32>,
    pub log_policy: LogPolicy,
    pub snapshot_kind: SnapshotKind,
    pub snapshot_stable_id: Option<String>,
    pub snapshot_order: Option<u32>,
    pub reset_domains: ResetDomains,
    pub reset_scope: Option<ResetScope>,
    pub access_width_policy: RegisterAccessWidthPolicy,
    pub split64_policy: Split64Policy,
}

impl RegisterMetadata {
    /// 把子 Bundle 元数据平移到父 Bundle，并给名称增加前缀。
    pub fn rebased(mut self, base: u32, prefix: &str) -> Result<Self, LayoutError> {
        self.offset = base
            .checked_add(self.offset)
            .ok_or(LayoutError::ArithmeticOverflow)?;
        self.name = join_name(prefix, &self.name);
        Ok(self)
    }
}

/// `RegisterMap` 与 `RegScope` 的统一寄存器创建接口。
///
/// 旧初始化函数也可以把参数改成 `R: RegRegistrar<Ctx>`，从而同时兼容直接 map
/// 和新布局 scope，而函数内部原有的逐字段代码无需改变。
pub trait RegRegistrar<Ctx> {
    fn create_from_spec<T: RegisterValue>(
        &mut self,
        spec: &RegisterSpec,
        name: &str,
    ) -> Result<TypedReg<T, Ctx, DynamicIndex>, LayoutError>;

    fn create_reg<T: RegisterValue>(&mut self, offset: u32, name: &str) -> TypedReg<T, Ctx> {
        RegisterSpec::new(offset)
            .instantiate::<T, Ctx, Self>(self, name)
            .unwrap_or_else(|error| panic!("RegRegistrar::create_reg failed: {error}"))
            .retype_index::<Index1D>()
    }

    fn create_reg_multistride<T: RegisterValue>(
        &mut self,
        offset: u32,
        dims: Vec<usize>,
        strides: Vec<u32>,
        name: &str,
    ) -> TypedReg<T, Ctx, DynamicIndex> {
        RegisterSpec::new(offset)
            .multistride(&dims, &strides)
            .instantiate::<T, Ctx, Self>(self, name)
            .unwrap_or_else(|error| {
                panic!("RegRegistrar::create_reg_multistride failed: {error}")
            })
    }
}

impl<Ctx> RegRegistrar<Ctx> for RegisterMap<Ctx> {
    fn create_from_spec<T: RegisterValue>(
        &mut self,
        spec: &RegisterSpec,
        name: &str,
    ) -> Result<TypedReg<T, Ctx, DynamicIndex>, LayoutError> {
        match (&spec.dims, &spec.strides) {
            (None, None) => Ok(self.try_create_reg::<T>(spec.offset, name)?.retype_index::<DynamicIndex>()),
            (Some(dims), Some(strides)) => Ok(self.try_create_reg_multistride::<T>(
                spec.offset,
                dims.clone(),
                strides.clone(),
                name,
            )?),
            _ => unreachable!("RegisterSpec dims and strides must be configured together"),
        }
    }
}

impl<Ctx> RegRegistrar<Ctx> for RegScope<'_, Ctx> {
    fn create_from_spec<T: RegisterValue>(
        &mut self,
        spec: &RegisterSpec,
        name: &str,
    ) -> Result<TypedReg<T, Ctx, DynamicIndex>, LayoutError> {
        let reg = match (&spec.dims, &spec.strides) {
            (None, None) => self.reg::<T>(spec.offset, name)?.retype_index::<DynamicIndex>(),
            (Some(dims), Some(strides)) => self.reg_multistride::<T>(
                spec.offset,
                dims.clone(),
                strides.clone(),
                name,
            )?,
            _ => unreachable!("RegisterSpec dims and strides must be configured together"),
        };
        Ok(reg.with_reset_scope(self.default_reset_scope))
    }
}

/// 一次 Bundle 构建的结果。
///
/// `value` 是业务层最终保存的纯强类型寄存器 struct；`exports` 只在布局初始化期间
/// 用于建立 alias。调用 [`BuiltBundle::into_inner`] 后，业务层不会携带布局元数据。
#[derive(Clone, Debug)]
pub struct BuiltBundle<T> {
    value: T,
    region: RegRegion,
    exports: HashMap<String, RegRegion>,
}

impl<T> BuiltBundle<T> {
    pub fn new(
        value: T,
        region: RegRegion,
        exports: HashMap<String, RegRegion>,
    ) -> Self {
        Self {
            value,
            region,
            exports,
        }
    }

    pub fn region(&self) -> &RegRegion {
        &self.region
    }

    pub fn export(&self, name: &str) -> Result<&RegRegion, LayoutError> {
        self.exports
            .get(name)
            .ok_or_else(|| LayoutError::UnknownExport {
                bundle: self.region.name().to_string(),
                export: name.to_string(),
            })
    }

    pub fn exports(&self) -> &HashMap<String, RegRegion> {
        &self.exports
    }

    pub fn value(&self) -> &T {
        &self.value
    }

    pub fn value_mut(&mut self) -> &mut T {
        &mut self.value
    }

    pub fn into_inner(self) -> T {
        self.value
    }

    pub fn into_parts(self) -> (T, RegRegion, HashMap<String, RegRegion>) {
        (self.value, self.region, self.exports)
    }
}

/// 将动态实例列表转换成固定长度数组，并在数量错误时返回布局错误。
pub fn vec_to_array<T, const N: usize>(values: Vec<T>) -> Result<[T; N], LayoutError> {
    let actual = values.len();
    values
        .try_into()
        .map_err(|_: Vec<T>| LayoutError::InstanceCountMismatch {
            expected: N,
            actual,
        })
}

/// 取出重复 aperture 中的纯 Bundle 值，并转换为固定长度数组。
pub fn placed_bundles_into_array<T, const N: usize>(
    values: Vec<Placed<BuiltBundle<T>>>,
) -> Result<[T; N], LayoutError> {
    vec_to_array(
        values
            .into_iter()
            .map(|placed| placed.into_inner().into_inner())
            .collect(),
    )
}

impl<T> std::ops::Deref for BuiltBundle<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T> std::ops::DerefMut for BuiltBundle<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

/// 所有表单 Bundle 的统一构建接口。
pub trait RegisterBundle<Ctx>: Sized {
    fn build(scope: &mut RegScope<'_, Ctx>) -> Result<BuiltBundle<Self>, LayoutError>;

    fn metadata() -> Result<Vec<RegisterMetadata>, LayoutError>;
}

impl<'a, Ctx> RegScope<'a, Ctx> {
    /// 返回当前 aperture 中的一段只读区域视图，不会新增 claim 或真实映射。
    ///
    /// 用于 Bundle 的 `exports`，例如导出 VF 的 BUSINESS 子区域供 PF alias 使用。
    pub fn view_region(
        &self,
        relative_base: u32,
        size: u32,
        name: impl AsRef<str>,
    ) -> Result<RegRegion, LayoutError> {
        self.region().subregion(
            relative_base,
            size,
            join_name(&self.prefix, name.as_ref()),
        )
    }
}

/// 生成寄存器 bit mask。
///
/// ```rust,ignore
/// let one = reg_bits!(3);
/// let range = reg_bits!(8..=15);
/// let raw = reg_bits!(mask 0xff00_0000);
/// ```
#[macro_export]
macro_rules! reg_bits {
    ($bit:literal) => {
        $crate::reg_map::register_bit_range_mask($bit, $bit)
    };
    ($start:literal ..= $end:literal) => {
        $crate::reg_map::register_bit_range_mask($start, $end)
    };
    (mask $mask:expr) => {
        ($mask) as $crate::reg_map::RegData
    };
}

/// 生成 [`RegisterAccess`]。
///
/// ```rust,ignore
/// reg_access!(rw)
/// reg_access!(mixed {
///     reg_bits!(0..=7) => w1c,
///     reg_bits!(8..=15) => ro,
/// })
/// reg_access!(custom("dynamic", my_behavior()))
/// ```
#[macro_export]
macro_rules! reg_access {
    (rw) => { $crate::reg_map::RegisterAccess::Rw };
    (ro) => { $crate::reg_map::RegisterAccess::Ro };
    (wc) => { $crate::reg_map::RegisterAccess::Wc };
    (w1c) => { $crate::reg_map::RegisterAccess::W1c };
    (w1s) => { $crate::reg_map::RegisterAccess::W1s };
    (w0c) => { $crate::reg_map::RegisterAccess::W0c };
    (w0s) => { $crate::reg_map::RegisterAccess::W0s };
    (rc) => { $crate::reg_map::RegisterAccess::Rc };
    (write_only) => { $crate::reg_map::RegisterAccess::WriteOnly };
    (w1_pulse) => { $crate::reg_map::RegisterAccess::W1Pulse };
    (rwsc) => { $crate::reg_map::RegisterAccess::Rwsc };
    (rwsc_immediate) => { $crate::reg_map::RegisterAccess::RwscImmediate };
    (int_wc) => { $crate::reg_map::RegisterAccess::IntWc };
    (custom($name:expr, $behavior:expr)) => {
        $crate::reg_map::RegisterAccess::custom($name, $behavior)
    };
    (mixed { $( $mask:expr => $access:ident ),+ $(,)? }) => {
        $crate::reg_map::RegisterAccess::Mixed(vec![
            $(
                $crate::reg_map::RegisterAccessRule::new(
                    ($mask) as $crate::reg_map::RegData,
                    $crate::reg_access!($access),
                )
            ),+
        ])
    };
}


/// 声明 `RegAccessInfo` 中使用的强类型访问字段标记。
///
/// 标记类型是零大小类型，值类型通常使用 `u32`：
///
/// ```rust,ignore
/// register_access_fields! {
///     pub VlPool: u32;
///     pub LPool: u32;
/// }
/// ```

/// 编译期物理寄存器描述符。
///
/// 该类型只描述 `register_bundle!` 内寄存器相对于 bundle 起点的静态地址：
/// `offset + Σ(index[n] * stride[n])`。它不参与 alias、identity remap 或 access-group
/// 语义派生，因此可以安全用于物理视图地址的 const 计算。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicalRegisterAddress {
    offset: u32,
    dimensions: &'static [usize],
    strides: &'static [u32],
}

impl PhysicalRegisterAddress {
    pub const fn scalar(offset: u32) -> Self {
        Self {
            offset,
            dimensions: &[],
            strides: &[],
        }
    }

    pub const fn array(
        offset: u32,
        dimensions: &'static [usize],
        strides: &'static [u32],
    ) -> Self {
        if dimensions.len() == 0 {
            panic!("physical register array must have at least one dimension");
        }
        if dimensions.len() != strides.len() {
            panic!("physical register dimensions/strides length mismatch");
        }
        if dimensions.len() > MAX_REG_DIMS {
            panic!("physical register rank exceeds MAX_REG_DIMS");
        }
        Self {
            offset,
            dimensions,
            strides,
        }
    }

    pub const fn base_offset(self) -> u32 {
        self.offset
    }

    pub const fn rank(self) -> usize {
        self.dimensions.len()
    }

    pub const fn dimension(self, dimension: usize) -> usize {
        if dimension >= self.dimensions.len() {
            panic!("physical register dimension index out of range");
        }
        self.dimensions[dimension]
    }

    pub const fn stride(self, dimension: usize) -> u32 {
        if dimension >= self.strides.len() {
            panic!("physical register stride index out of range");
        }
        self.strides[dimension]
    }

    /// 返回寄存器元素相对于 bundle 起点的物理 offset。
    pub const fn offset_at(self, indices: &[usize]) -> u32 {
        if indices.len() != self.dimensions.len() {
            panic!("physical register index rank mismatch");
        }

        let mut value = self.offset as u64;
        let mut dimension = 0usize;
        while dimension < indices.len() {
            let index = indices[dimension];
            let count = self.dimensions[dimension];
            if index >= count {
                panic!("physical register index out of range");
            }

            value += (index as u64) * (self.strides[dimension] as u64);
            if value > u32::MAX as u64 {
                panic!("physical register offset overflow");
            }
            dimension += 1;
        }
        value as u32
    }

    pub const fn offset0(self) -> u32 {
        self.offset_at(&[])
    }

    pub const fn offset1(self, index0: usize) -> u32 {
        self.offset_at(&[index0])
    }

    pub const fn offset2(self, index0: usize, index1: usize) -> u32 {
        self.offset_at(&[index0, index1])
    }

    pub const fn offset3(self, index0: usize, index1: usize, index2: usize) -> u32 {
        self.offset_at(&[index0, index1, index2])
    }

    pub const fn offset4(
        self,
        index0: usize,
        index1: usize,
        index2: usize,
        index3: usize,
    ) -> u32 {
        self.offset_at(&[index0, index1, index2, index3])
    }
}

/// 单个物理 aperture 的编译期地址视图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicalAddressWindow {
    base: u32,
    size: u32,
}

impl PhysicalAddressWindow {
    pub const fn new(base: u32, size: u32) -> Self {
        Self { base, size }
    }

    pub const fn base(self) -> u32 {
        self.base
    }

    pub const fn size(self) -> u32 {
        self.size
    }

    /// 把复合 bundle 内的子窗口 rebasing 到当前物理窗口。
    pub const fn child(self, child: PhysicalAddressWindow) -> PhysicalAddressWindow {
        let child_end = (child.base as u64) + (child.size as u64);
        if child_end > self.size as u64 {
            panic!("physical child window exceeds parent aperture");
        }
        let base = (self.base as u64) + (child.base as u64);
        if base > u32::MAX as u64 {
            panic!("physical child window base overflow");
        }
        PhysicalAddressWindow::new(base as u32, child.size)
    }

    pub const fn addr_offset(self, offset: u32) -> u32 {
        if offset >= self.size {
            panic!("physical register offset exceeds aperture size");
        }
        let value = (self.base as u64) + (offset as u64);
        if value > u32::MAX as u64 {
            panic!("physical address overflow");
        }
        value as u32
    }

    pub const fn addr(self, reg: PhysicalRegisterAddress, indices: &[usize]) -> u32 {
        self.addr_offset(reg.offset_at(indices))
    }

    pub const fn addr0(self, reg: PhysicalRegisterAddress) -> u32 {
        self.addr_offset(reg.offset0())
    }

    pub const fn addr1(self, reg: PhysicalRegisterAddress, index0: usize) -> u32 {
        self.addr_offset(reg.offset1(index0))
    }

    pub const fn addr2(
        self,
        reg: PhysicalRegisterAddress,
        index0: usize,
        index1: usize,
    ) -> u32 {
        self.addr_offset(reg.offset2(index0, index1))
    }

    pub const fn addr3(
        self,
        reg: PhysicalRegisterAddress,
        index0: usize,
        index1: usize,
        index2: usize,
    ) -> u32 {
        self.addr_offset(reg.offset3(index0, index1, index2))
    }

    pub const fn addr4(
        self,
        reg: PhysicalRegisterAddress,
        index0: usize,
        index1: usize,
        index2: usize,
        index3: usize,
    ) -> u32 {
        self.addr_offset(reg.offset4(index0, index1, index2, index3))
    }
}

/// repeat aperture 的编译期物理地址视图，例如 VF[n]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicalRepeatAddressWindow {
    base: u32,
    count: usize,
    stride: u32,
    size: u32,
}

impl PhysicalRepeatAddressWindow {
    pub const fn new(base: u32, count: usize, stride: u32, size: u32) -> Self {
        Self {
            base,
            count,
            stride,
            size,
        }
    }

    pub const fn base(self) -> u32 {
        self.base
    }

    pub const fn count(self) -> usize {
        self.count
    }

    pub const fn stride(self) -> u32 {
        self.stride
    }

    pub const fn size(self) -> u32 {
        self.size
    }

    pub const fn instance(self, instance: usize) -> PhysicalAddressWindow {
        if instance >= self.count {
            panic!("physical repeat instance out of range");
        }
        let value = (self.base as u64) + (instance as u64) * (self.stride as u64);
        if value > u32::MAX as u64 {
            panic!("physical repeat base overflow");
        }
        PhysicalAddressWindow::new(value as u32, self.size)
    }

    pub const fn addr(
        self,
        instance: usize,
        reg: PhysicalRegisterAddress,
        indices: &[usize],
    ) -> u32 {
        self.instance(instance).addr(reg, indices)
    }

    pub const fn addr0(self, instance: usize, reg: PhysicalRegisterAddress) -> u32 {
        self.instance(instance).addr0(reg)
    }

    pub const fn addr1(
        self,
        instance: usize,
        reg: PhysicalRegisterAddress,
        index0: usize,
    ) -> u32 {
        self.instance(instance).addr1(reg, index0)
    }

    pub const fn addr2(
        self,
        instance: usize,
        reg: PhysicalRegisterAddress,
        index0: usize,
        index1: usize,
    ) -> u32 {
        self.instance(instance).addr2(reg, index0, index1)
    }

    pub const fn addr3(
        self,
        instance: usize,
        reg: PhysicalRegisterAddress,
        index0: usize,
        index1: usize,
        index2: usize,
    ) -> u32 {
        self.instance(instance).addr3(reg, index0, index1, index2)
    }

    pub const fn addr4(
        self,
        instance: usize,
        reg: PhysicalRegisterAddress,
        index0: usize,
        index1: usize,
        index2: usize,
        index3: usize,
    ) -> u32 {
        self.instance(instance).addr4(reg, index0, index1, index2, index3)
    }
}

/// 从属性式 register DSL 提取纯静态物理地址信息。
///
/// 这里刻意不构造 `RegisterSpec`，从而确保布局地址可以参与 const-eval。
#[doc(hidden)]
#[macro_export]
macro_rules! __register_physical_address {
    ({ $($body:tt)* }) => {
        $crate::__register_physical_address! { $($body)* }
    };
    (address: $address:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan (($address) as u32); $($rest)*)
    };
    (offset: $offset:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan (($offset) as u32); $($rest)*)
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __register_physical_address_scan {
    (@scan $address:expr;) => {
        $crate::reg_map::PhysicalRegisterAddress::scalar($address)
    };

    (@scan $address:expr; reset: $value:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; mask: $value:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; access: mixed { $( $mask:expr => $access:ident ),+ $(,)? }; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; access: custom($name:expr, $behavior:expr); $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; access: $access:ident; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (
        @scan $address:expr;
        array: {
            dimensions: [ $( $dimension:expr ),+ $(,)? ];
            strides: [ $( $stride:expr ),+ $(,)? ];
        };
        $($rest:tt)*
    ) => {
        $crate::reg_map::PhysicalRegisterAddress::array(
            $address,
            &[ $( ($dimension) as usize ),+ ],
            &[ $( ($stride) as u32 ),+ ],
        )
    };
    (@scan $address:expr; log: $policy:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; snapshot: $kind:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; snapshot_stable_id: $stable_id:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; snapshot_order: $order:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; defer_initial_reset; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; reset_domains: $domains:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; reset_scope: $scope:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; access_widths: $policy:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
    (@scan $address:expr; split64: $policy:expr; $($rest:tt)*) => {
        $crate::__register_physical_address_scan!(@scan $address; $($rest)*)
    };
}

#[macro_export]
macro_rules! register_access_fields {
    (
        $(
            $(#[$meta:meta])*
            $vis:vis $name:ident : $value:ty ;
        )+
    ) => {
        $(
            $(#[$meta])*
            #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
            $vis struct $name;

            impl $crate::reg_map::RegAccessField for $name {
                type Value = $value;
                const NAME: &'static str = stringify!($name);
            }
        )+
    };
}

/// 属性式 `RegisterSpec` DSL。
///
/// 宏只负责把易读表单展开成现有 [`RegisterSpec`] builder，底层 IR 和创建流程不变。
#[macro_export]
macro_rules! register_spec {
    ({ $($body:tt)* }) => {
        $crate::register_spec! { $($body)* }
    };
    (address: $address:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(
            $crate::reg_map::RegisterSpec::new(($address) as u32);
            $($rest)*
        )
    };
    (offset: $offset:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(
            $crate::reg_map::RegisterSpec::new(($offset) as u32);
            $($rest)*
        )
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __register_spec_apply {
    ($spec:expr;) => { $spec };

    ($spec:expr; reset: $value:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).reset(($value) as $crate::reg_map::RegData); $($rest)*)
    };
    ($spec:expr; mask: $value:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).mask(($value) as $crate::reg_map::RegData); $($rest)*)
    };
    ($spec:expr; access: mixed { $( $mask:expr => $access:ident ),+ $(,)? }; $($rest:tt)*) => {
        $crate::__register_spec_apply!(
            ($spec).access($crate::reg_access!(mixed {
                $( $mask => $access ),+
            }));
            $($rest)*
        )
    };
    ($spec:expr; access: custom($name:expr, $behavior:expr); $($rest:tt)*) => {
        $crate::__register_spec_apply!(
            ($spec).access($crate::reg_access!(custom($name, $behavior)));
            $($rest)*
        )
    };
    ($spec:expr; access: $access:ident; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).access($crate::reg_access!($access)); $($rest)*)
    };
    (
        $spec:expr;
        array: {
            dimensions: [ $( $dimension:expr ),+ $(,)? ];
            strides: [ $( $stride:expr ),+ $(,)? ];
        };
        $($rest:tt)*
    ) => {
        $crate::__register_spec_apply!(
            ($spec).multistride(
                &[ $( ($dimension) as usize ),+ ],
                &[ $( ($stride) as u32 ),+ ],
            );
            $($rest)*
        )
    };
    ($spec:expr; log: $policy:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).log($policy); $($rest)*)
    };
    ($spec:expr; snapshot: $kind:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).snapshot($kind); $($rest)*)
    };
    ($spec:expr; snapshot_stable_id: $stable_id:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).snapshot_stable_id($stable_id); $($rest)*)
    };
    ($spec:expr; snapshot_order: $order:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).snapshot_order(($order) as u32); $($rest)*)
    };
    ($spec:expr; defer_initial_reset; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).defer_initial_reset(); $($rest)*)
    };
    ($spec:expr; reset_domains: $domains:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).reset_domains($domains); $($rest)*)
    };
    ($spec:expr; reset_scope: $scope:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).reset_scope($scope); $($rest)*)
    };
    ($spec:expr; access_widths: $policy:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).access_widths($policy); $($rest)*)
    };
    ($spec:expr; split64: $policy:expr; $($rest:tt)*) => {
        $crate::__register_spec_apply!(($spec).split64($policy); $($rest)*)
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __reg_access_condition {
    ($info:expr, identity_domain($domain:expr)) => {
        ($info).is_identity_domain(($domain) as u32)
    };
    ($info:expr, predicate($predicate:expr)) => {
        ($predicate)(&*($info))
    };
    ($info:expr, always) => { true };
}

/// 执行一个 access group 中的全部派生规则。
///
/// `context_method(Trait, method)` 使用完全限定调用
/// `<Ctx as Trait>::method(ctx, info)`，避免把设备专用 resolver 错误推断为
/// `fn(&mut ConcreteState, ...)`。`function(path)` 用于真正对任意 `Ctx` 都成立的
/// 泛型自由函数。裸 `using: path;` 仅为兼容 v8.0～v8.2 保留。
#[doc(hidden)]
#[macro_export]
macro_rules! __register_access_group_apply_derivations {
    (
        @apply
        ctx_ty = $ctx_ty:ident,
        ctx = $ctx:ident,
        info = $info:ident,
        rule = $rule:ident,
        derive = {},
    ) => {};

    (
        @apply
        ctx_ty = $ctx_ty:ident,
        ctx = $ctx:ident,
        info = $info:ident,
        rule = $rule:ident,
        derive = {
            $output:ty {
                when: $when_kind:ident $(($when_arg:expr))?;
                using: context_method($context_trait:path, $method:ident);
                otherwise: passthrough($fallback:ty);
            }
            $($rest:tt)*
        },
    ) => {
        if $crate::__reg_access_condition!(
            $info,
            $when_kind $(($when_arg))?
        ) {
            let __derived_result: $crate::reg_map::RegAccessDeriveResult<
                <$output as $crate::reg_map::RegAccessField>::Value,
            > = <$ctx_ty as $context_trait>::$method($ctx, &*($info));
            let __derived_value = __derived_result?;
            $info.set_mapped_field_from_coordinate::<$output, $fallback>(__derived_value)?;
        } else {
            let __fallback_value =
                $info.index_as::<$fallback>()?;
            let __fallback_raw: $crate::reg_map::RegData =
                <<$fallback as $crate::reg_map::RegAccessField>::Value
                    as $crate::reg_map::RegisterRaw>::into_reg_data(__fallback_value);
            let __derived_value =
                <<$output as $crate::reg_map::RegAccessField>::Value
                    as $crate::reg_map::RegisterRaw>::from_reg_data(__fallback_raw);
            $info.set_mapped_field_from_coordinate::<$output, $fallback>(__derived_value)?;
        }

        $crate::__register_access_group_apply_derivations!(
            @apply
            ctx_ty = $ctx_ty,
            ctx = $ctx,
            info = $info,
            rule = $rule,
            derive = { $($rest)* },
        );
    };

    (
        @apply
        ctx_ty = $ctx_ty:ident,
        ctx = $ctx:ident,
        info = $info:ident,
        rule = $rule:ident,
        derive = {
            $output:ty {
                when: $when_kind:ident $(($when_arg:expr))?;
                using: function($resolver:path);
                otherwise: passthrough($fallback:ty);
            }
            $($rest:tt)*
        },
    ) => {
        if $crate::__reg_access_condition!(
            $info,
            $when_kind $(($when_arg))?
        ) {
            let __derived_result: $crate::reg_map::RegAccessDeriveResult<
                <$output as $crate::reg_map::RegAccessField>::Value,
            > = ($resolver)($ctx, &*($info));
            let __derived_value = __derived_result?;
            $info.set_mapped_field_from_coordinate::<$output, $fallback>(__derived_value)?;
        } else {
            let __fallback_value =
                $info.index_as::<$fallback>()?;
            let __fallback_raw: $crate::reg_map::RegData =
                <<$fallback as $crate::reg_map::RegAccessField>::Value
                    as $crate::reg_map::RegisterRaw>::into_reg_data(__fallback_value);
            let __derived_value =
                <<$output as $crate::reg_map::RegAccessField>::Value
                    as $crate::reg_map::RegisterRaw>::from_reg_data(__fallback_raw);
            $info.set_mapped_field_from_coordinate::<$output, $fallback>(__derived_value)?;
        }

        $crate::__register_access_group_apply_derivations!(
            @apply
            ctx_ty = $ctx_ty,
            ctx = $ctx,
            info = $info,
            rule = $rule,
            derive = { $($rest)* },
        );
    };

    // v8.0～v8.2 兼容：只适用于签名本身就是 `fn(&mut Ctx, ...)` 的 resolver，
    // 或可以从当前 `Ctx` 约束正确推断的 trait UFCS 路径。
    (
        @apply
        ctx_ty = $ctx_ty:ident,
        ctx = $ctx:ident,
        info = $info:ident,
        rule = $rule:ident,
        derive = {
            $output:ty {
                when: $when_kind:ident $(($when_arg:expr))?;
                using: $resolver:path;
                otherwise: passthrough($fallback:ty);
            }
            $($rest:tt)*
        },
    ) => {
        if $crate::__reg_access_condition!(
            $info,
            $when_kind $(($when_arg))?
        ) {
            let __derived_value:
                <$output as $crate::reg_map::RegAccessField>::Value =
                ($resolver)($ctx, &*($info))?;
            $info.set_mapped_field_from_coordinate::<$output, $fallback>(__derived_value)?;
        } else {
            let __fallback_value =
                $info.index_as::<$fallback>()?;
            let __fallback_raw: $crate::reg_map::RegData =
                <<$fallback as $crate::reg_map::RegAccessField>::Value
                    as $crate::reg_map::RegisterRaw>::into_reg_data(__fallback_value);
            let __derived_value =
                <<$output as $crate::reg_map::RegAccessField>::Value
                    as $crate::reg_map::RegisterRaw>::from_reg_data(__fallback_raw);
            $info.set_mapped_field_from_coordinate::<$output, $fallback>(__derived_value)?;
        }

        $crate::__register_access_group_apply_derivations!(
            @apply
            ctx_ty = $ctx_ty,
            ctx = $ctx,
            info = $info,
            rule = $rule,
            derive = { $($rest)* },
        );
    };
}

/// 把一个 access group 的同一套 coordinate/derive 规则安装到多个成员寄存器。
///
/// `members`、`coordinates` 和 `derive` 的数量互相独立。成员列表通过递归逐个
/// 消费，而整块 derive token 交给 `__register_access_group_apply_derivations!`
/// 解析，避免 macro_rules 重复层级互相绑定。
#[doc(hidden)]
#[macro_export]
macro_rules! __register_access_group_install_members {
    (
        @install
        ctx = $ctx:ident,
        bundle = $bundle:ident,
        bundle_value = $bundle_value:ident,
        group = $group:ident,
        members = [],
        coordinates = {
            $( $coordinate:ty = index[$dimension:expr]; )*
        },
        derive = { $($derive:tt)* },
    ) => {};

    (
        @install
        ctx = $ctx:ident,
        bundle = $bundle:ident,
        bundle_value = $bundle_value:ident,
        group = $group:ident,
        members = [ $member:ident $(, $rest:ident)* $(,)? ],
        coordinates = {
            $( $coordinate:ty = index[$dimension:expr]; )*
        },
        derive = { $($derive:tt)* },
    ) => {
        {
            let __rule_name: &'static str = concat!(
                stringify!($bundle),
                "::",
                stringify!($group),
            );

            let __access_derivation_box: Box<
                dyn Fn(
                        &mut $ctx,
                        &mut $crate::reg_map::RegAccessInfo,
                    ) -> $crate::reg_map::RegAccessDeriveResult<()>
                    + Send
                    + Sync,
            > = Box::new(
                move |ctx: &mut $ctx,
                 info: &mut $crate::reg_map::RegAccessInfo|
                 -> $crate::reg_map::RegAccessDeriveResult<()> {
                    $(
                        let __coordinate_raw: u32 = info
                            .index
                            .dimension(($dimension) as usize)
                            .ok_or_else(|| {
                                $crate::reg_map::RegAccessDeriveError::device_error(
                                    format!(
                                        "rule {} requires index dimension {}, but register rank is {}",
                                        __rule_name,
                                        ($dimension) as usize,
                                        info.index.rank(),
                                    ),
                                )
                            })?;
                        let __coordinate_value:
                            <$coordinate as $crate::reg_map::RegAccessField>::Value =
                            <<$coordinate as $crate::reg_map::RegAccessField>::Value
                                as $crate::reg_map::RegisterRaw>::from_reg_data(
                                    __coordinate_raw as $crate::reg_map::RegData,
                                );
                        info.set_index_field_at_dimension::<$coordinate>(
                            __coordinate_value,
                            ($dimension) as usize,
                        )?;
                    )*

                    $crate::__register_access_group_apply_derivations!(
                        @apply
                        ctx_ty = $ctx,
                        ctx = ctx,
                        info = info,
                        rule = __rule_name,
                        derive = { $($derive)* },
                    );

                    Ok(())
                },
            );

            let __access_derivation_callback:
                $crate::reg_map::AccessDerivationCallback<$ctx> =
                std::sync::Arc::from(__access_derivation_box);

            let __registration_result:
                Result<(), $crate::reg_map::RegCallbackRegistrationError> =
                $crate::reg_map::try_add_access_derivation_to_node::<$ctx>(
                    &$bundle_value.$member.node,
                    __rule_name,
                    __access_derivation_callback,
                );

            if let Err(error) = __registration_result {
                return Err($crate::reg_map::LayoutError::AccessGroupRegistration {
                    bundle: stringify!($bundle).to_string(),
                    group: stringify!($group).to_string(),
                    register: stringify!($member).to_string(),
                    reason: error.to_string(),
                });
            }
        }

        $crate::__register_access_group_install_members!(
            @install
            ctx = $ctx,
            bundle = $bundle,
            bundle_value = $bundle_value,
            group = $group,
            members = [ $( $rest ),* ],
            coordinates = {
                $( $coordinate = index[$dimension]; )*
            },
            derive = { $($derive)* },
        );
    };
}

/// 根据属性式寄存器声明自动选择 callback index 的编译期 shape。
/// 标量寄存器以及一维数组都是 `Index1D`；最多支持 `MAX_REG_DIMS == 8`。
#[doc(hidden)]
#[macro_export]
macro_rules! __register_index_shape_from_dimensions {
    ($a:expr $(,)?) => { $crate::reg_map::Index1D };
    ($a:expr, $b:expr $(,)?) => { $crate::reg_map::Index2D };
    ($a:expr, $b:expr, $c:expr $(,)?) => { $crate::reg_map::Index3D };
    ($a:expr, $b:expr, $c:expr, $d:expr $(,)?) => { $crate::reg_map::Index4D };
    ($a:expr, $b:expr, $c:expr, $d:expr, $e:expr $(,)?) => { $crate::reg_map::Index5D };
    ($a:expr, $b:expr, $c:expr, $d:expr, $e:expr, $f:expr $(,)?) => { $crate::reg_map::Index6D };
    ($a:expr, $b:expr, $c:expr, $d:expr, $e:expr, $f:expr, $g:expr $(,)?) => { $crate::reg_map::Index7D };
    ($a:expr, $b:expr, $c:expr, $d:expr, $e:expr, $f:expr, $g:expr, $h:expr $(,)?) => { $crate::reg_map::Index8D };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __register_index_shape_from_spec {
    ({ $($body:tt)* }) => {
        $crate::__register_index_shape_from_spec! { $($body)* }
    };
    (address: $address:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (offset: $offset:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __register_index_shape_scan {
    (@scan;) => { $crate::reg_map::Index1D };
    (@scan; reset: $value:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; mask: $value:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; access: mixed { $( $mask:expr => $access:ident ),+ $(,)? }; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; access: custom($name:expr, $behavior:expr); $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; access: $access:ident; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (
        @scan;
        array: {
            dimensions: [ $( $dimension:expr ),+ $(,)? ];
            strides: [ $( $stride:expr ),+ $(,)? ];
        };
        $($rest:tt)*
    ) => {
        $crate::__register_index_shape_from_dimensions!( $( $dimension ),+ )
    };
    (@scan; log: $policy:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; snapshot: $kind:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; snapshot_stable_id: $stable_id:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; snapshot_order: $order:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; defer_initial_reset; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; reset_domains: $domains:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; reset_scope: $scope:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; access_widths: $policy:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
    (@scan; split64: $policy:expr; $($rest:tt)*) => {
        $crate::__register_index_shape_scan!(@scan; $($rest)*)
    };
}

/// 从一张表同时生成强类型寄存器 struct、构建代码和元数据。
///
/// # 表单语法
///
/// ```rust,ignore
/// register_bundle! {
///     pub struct PFRegs<Ctx> {
///         registers {
///         pub CONTROL: Control = RegisterSpec::new(0x0000)
///             .reset(1)
///             .access(reg_access!(rw));
///
///         pub IRQ: Irq = RegisterSpec::new(0x0100)
///             .access(reg_access!(mixed {
///                 reg_bits!(0..=7) => w1c,
///                 reg_bits!(8..=15) => ro,
///             }));
///         }
///
///         exports {
///             BUSINESS: { offset: 0x0000, size: 0x2000, name: "BUSINESS", };
///         }
///     }
/// }
/// ```
#[macro_export]
macro_rules! register_bundle {
    // 新属性式 DSL。旧 `field: Type = RegisterSpec::new(...);` 形式由后续 arm 保留。
    (
        $(#[$struct_meta:meta])*
        $vis:vis struct $name:ident<$ctx:ident>
        $(where $where_ctx:ident : $where_bound:path $(,)?)?
        {
            registers {
                $(
                    $(#[$field_meta:meta])*
                    $field_vis:vis $field:ident : $ty:ty {
                        $($spec_body:tt)*
                    }
                )*
            }
            $(wide_registers {
                $($(#[$wide_meta:meta])* $wide_vis:vis $wide:ident : $bits:literal = $wide_spec:expr ;)*
            })?
            $(
                access_groups {
                    $(
                        $group:ident {
                            members: [ $( $member:ident ),+ $(,)? ];
                            coordinates $coordinates:tt
                            derive $derivations:tt
                        }
                    )*
                }
            )?
            $(
                exports {
                    $(
                        $export:ident : {
                            offset: $export_offset:expr,
                            size: $export_size:expr,
                            name: $export_name:expr $(,)?
                        } ;
                    )*
                }
            )?
        }
    ) => {
        $(#[$struct_meta])*
        $vis struct $name<$ctx> {
            $(
                $(#[$field_meta])*
                $field_vis $field: $crate::reg_map::TypedReg<$ty, $ctx, $crate::__register_index_shape_from_spec! { $($spec_body)* }>,
            )*
            $($($(#[$wide_meta])* $wide_vis $wide: $crate::reg_map::WideReg<$bits, $ctx>,)*)?
        }

        // 纯静态物理地址描述符不依赖设备 Ctx，也不要求 context capability trait。
        impl<$ctx> $name<$ctx> {
            $(
                #[allow(non_upper_case_globals)]
                $field_vis const $field: $crate::reg_map::PhysicalRegisterAddress =
                    $crate::__register_physical_address! { $($spec_body)* };
            )*
        }

        impl<$ctx> $name<$ctx>
        $(where $where_ctx: $where_bound)?
        {
            pub fn build(
                scope: &mut $crate::reg_map::RegScope<'_, $ctx>,
            ) -> Result<$crate::reg_map::BuiltBundle<Self>, $crate::reg_map::LayoutError> {
                <Self as $crate::reg_map::RegisterBundle<$ctx>>::build(scope)
            }

            pub fn metadata(
            ) -> Result<Vec<$crate::reg_map::RegisterMetadata>, $crate::reg_map::LayoutError> {
                <Self as $crate::reg_map::RegisterBundle<$ctx>>::metadata()
            }

            /// 复位当前 DSL bundle 中声明的全部寄存器。
            ///
            /// bundle 本身就是 reset 范围；新增/删除寄存器字段时 reset 范围会随 DSL
            /// 自动更新。返回实际复位的物理寄存器节点数量。
            pub fn reset(&self) -> usize {
                let mut reset_count = 0usize;
                $(
                    reset_count += self.$field.reset();
                )*
                $($(reset_count += self.$wide.reset();)*)?
                reset_count
            }
        }

        impl<$ctx> $crate::reg_map::RegisterBundle<$ctx> for $name<$ctx>
        $(where $where_ctx: $where_bound)?
        {
            fn build(
                scope: &mut $crate::reg_map::RegScope<'_, $ctx>,
            ) -> Result<$crate::reg_map::BuiltBundle<Self>, $crate::reg_map::LayoutError> {
                $(
                    let $field: $crate::reg_map::TypedReg<
                        $ty,
                        $ctx,
                        $crate::__register_index_shape_from_spec! { $($spec_body)* },
                    > = {
                        let spec: $crate::reg_map::RegisterSpec =
                            $crate::register_spec! { $($spec_body)* };
                        spec.instantiate_indexed::<
                            $ty,
                            $ctx,
                            $crate::reg_map::RegScope<'_, $ctx>,
                            _,
                        >(scope, stringify!($field))?
                    };
                )*

                $($(
                    let $wide = {
                        let spec: $crate::reg_map::WideRegisterSpec<$bits> = $wide_spec;
                        spec.instantiate(scope, stringify!($wide))?
                    };
                )*)?
                // 先构造 bundle，再通过字段访问安装 access-group 规则。
                // 不再让嵌套 helper 宏按裸局部变量名查找成员，避免宏卫生导致
                // `cannot find value MEMBER in this scope`。
                let __bundle_value = Self { $( $field, )* $($( $wide, )*)? };

                $(
                    $(
                        $crate::__register_access_group_install_members!(
                            @install
                            ctx = $ctx,
                            bundle = $name,
                            bundle_value = __bundle_value,
                            group = $group,
                            members = [ $( $member ),+ ],
                            coordinates = $coordinates,
                            derive = $derivations,
                        );
                    )*
                )?

                let mut exports = std::collections::HashMap::new();
                $(
                    $(
                        let export_region = scope.view_region(
                            ($export_offset) as u32,
                            ($export_size) as u32,
                            $export_name,
                        )?;
                        if exports.insert(stringify!($export).to_string(), export_region).is_some() {
                            return Err($crate::reg_map::LayoutError::DuplicateExport {
                                bundle: stringify!($name).to_string(),
                                export: stringify!($export).to_string(),
                            });
                        }
                    )*
                )?

                Ok($crate::reg_map::BuiltBundle::new(
                    __bundle_value,
                    scope.region(),
                    exports,
                ))
            }

            fn metadata(
            ) -> Result<Vec<$crate::reg_map::RegisterMetadata>, $crate::reg_map::LayoutError> {
                let mut metadata = Vec::new();
                $(
                    {
                        let spec: $crate::reg_map::RegisterSpec =
                            $crate::register_spec! { $($spec_body)* };
                        metadata.push(spec.metadata::<$ty>(stringify!($field)));
                    }
                )*
                $($(
                    let spec: $crate::reg_map::WideRegisterSpec<$bits> = $wide_spec;
                    metadata.push(spec.metadata(stringify!($wide)));
                )*)?
                Ok(metadata)
            }
        }
    };

(
        $(#[$struct_meta:meta])*
        $vis:vis struct $name:ident<$ctx:ident>
        $(where $where_ctx:ident : $where_bound:path $(,)?)?
        {
            registers {
                $(
                    $(#[$field_meta:meta])*
                    $field_vis:vis $field:ident : $ty:ty = $spec:expr ;
                )*
            }
            $(wide_registers {
                $($(#[$wide_meta:meta])* $wide_vis:vis $wide:ident : $bits:literal = $wide_spec:expr ;)*
            })?
            $(
                exports {
                    $(
                        $export:ident : {
                            offset: $export_offset:expr,
                            size: $export_size:expr,
                            name: $export_name:expr $(,)?
                        } ;
                    )*
                }
            )?
        }
    ) => {
        $(#[$struct_meta])*
        $vis struct $name<$ctx> {
            $(
                $(#[$field_meta])*
                $field_vis $field: $crate::reg_map::TypedReg<$ty, $ctx, $crate::reg_map::DynamicIndex>,
            )*
            $($($(#[$wide_meta])* $wide_vis $wide: $crate::reg_map::WideReg<$bits, $ctx>,)*)?
        }

        impl<$ctx> $name<$ctx>
        $(where $where_ctx: $where_bound)?
        {
            pub fn build(
                scope: &mut $crate::reg_map::RegScope<'_, $ctx>,
            ) -> Result<$crate::reg_map::BuiltBundle<Self>, $crate::reg_map::LayoutError> {
                <Self as $crate::reg_map::RegisterBundle<$ctx>>::build(scope)
            }

            pub fn metadata(
            ) -> Result<Vec<$crate::reg_map::RegisterMetadata>, $crate::reg_map::LayoutError> {
                <Self as $crate::reg_map::RegisterBundle<$ctx>>::metadata()
            }

            /// 复位当前 DSL bundle 中声明的全部寄存器。
            ///
            /// bundle 本身就是 reset 范围；新增/删除寄存器字段时 reset 范围会随 DSL
            /// 自动更新。返回实际复位的物理寄存器节点数量。
            pub fn reset(&self) -> usize {
                let mut reset_count = 0usize;
                $(
                    reset_count += self.$field.reset();
                )*
                $($(reset_count += self.$wide.reset();)*)?
                reset_count
            }
        }

        impl<$ctx> $crate::reg_map::RegisterBundle<$ctx> for $name<$ctx>
        $(where $where_ctx: $where_bound)?
        {
            fn build(
                scope: &mut $crate::reg_map::RegScope<'_, $ctx>,
            ) -> Result<$crate::reg_map::BuiltBundle<Self>, $crate::reg_map::LayoutError> {
                $(
                    let $field: $crate::reg_map::TypedReg<$ty, $ctx, $crate::reg_map::DynamicIndex> = {
                        let spec: $crate::reg_map::RegisterSpec = $spec;
                        spec.instantiate::<
                            $ty,
                            $ctx,
                            $crate::reg_map::RegScope<'_, $ctx>,
                        >(scope, stringify!($field))?
                    };
                )*
                $($(
                    let $wide = {
                        let spec: $crate::reg_map::WideRegisterSpec<$bits> = $wide_spec;
                        spec.instantiate(scope, stringify!($wide))?
                    };
                )*)?

                let mut exports = std::collections::HashMap::new();
                $(
                    $(
                        let export_region = scope.view_region(
                            ($export_offset) as u32,
                            ($export_size) as u32,
                            $export_name,
                        )?;
                        if exports.insert(stringify!($export).to_string(), export_region).is_some() {
                            return Err($crate::reg_map::LayoutError::DuplicateExport {
                                bundle: stringify!($name).to_string(),
                                export: stringify!($export).to_string(),
                            });
                        }
                    )*
                )?

                Ok($crate::reg_map::BuiltBundle::new(
                    Self { $( $field, )* $($( $wide, )*)? },
                    scope.region(),
                    exports,
                ))
            }

            fn metadata(
            ) -> Result<Vec<$crate::reg_map::RegisterMetadata>, $crate::reg_map::LayoutError> {
                let mut metadata = Vec::new();
                $(
                    {
                        let spec: $crate::reg_map::RegisterSpec = $spec;
                        metadata.push(spec.metadata::<$ty>(stringify!($field)));
                    }
                )*
                $($(
                    let spec: $crate::reg_map::WideRegisterSpec<$bits> = $wide_spec;
                    metadata.push(spec.metadata(stringify!($wide)));
                )*)?
                Ok(metadata)
            }
        }
    };
}

/// 把多个已经定义好的 Bundle 组合成更大的强类型 Bundle。
///
/// 子 Bundle 的地址相对于当前复合 Bundle。`reserve` 只声明不可访问洞；`exports`
/// 可跨越多个子 Bundle，用于把整个业务区域导出为 alias 目标。
#[macro_export]
macro_rules! register_composite_bundle {
    (
        $(#[$struct_meta:meta])*
        $vis:vis struct $name:ident<$ctx:ident>
        $(where $where_ctx:ident : $where_bound:path $(,)?)?
        {
            groups {
                $(
                    $(#[$field_meta:meta])*
                    $field_vis:vis $field:ident : $child_ty:ty = {
                        offset: $child_offset:expr,
                        size: $child_size:expr,
                        name: $child_name:expr $(,)?
                    } ;
                )*
            }
            $(
                reserves {
                    $(
                        $reserve:ident : {
                            offset: $reserve_offset:expr,
                            size: $reserve_size:expr,
                            name: $reserve_name:expr $(,)?
                        } ;
                    )*
                }
            )?
            $(
                exports {
                    $(
                        $export:ident : {
                            offset: $export_offset:expr,
                            size: $export_size:expr,
                            name: $export_name:expr $(,)?
                        } ;
                    )*
                }
            )?
        }
    ) => {
        $(#[$struct_meta])*
        $vis struct $name<$ctx> {
            $(
                $(#[$field_meta])*
                $field_vis $field: $child_ty,
            )*
        }

        // 复合 bundle 的子窗口同样属于纯静态物理视图。
        impl<$ctx> $name<$ctx> {
            $(
                #[allow(non_upper_case_globals)]
                $field_vis const $field: $crate::reg_map::PhysicalAddressWindow =
                    $crate::reg_map::PhysicalAddressWindow::new(
                        ($child_offset) as u32,
                        ($child_size) as u32,
                    );
            )*
        }

        impl<$ctx> $name<$ctx>
        $(where $where_ctx: $where_bound)?
        {
            pub fn build(
                scope: &mut $crate::reg_map::RegScope<'_, $ctx>,
            ) -> Result<$crate::reg_map::BuiltBundle<Self>, $crate::reg_map::LayoutError> {
                <Self as $crate::reg_map::RegisterBundle<$ctx>>::build(scope)
            }

            pub fn metadata(
            ) -> Result<Vec<$crate::reg_map::RegisterMetadata>, $crate::reg_map::LayoutError> {
                <Self as $crate::reg_map::RegisterBundle<$ctx>>::metadata()
            }

            /// 复位当前 DSL bundle 中声明的全部寄存器。
            ///
            /// bundle 本身就是 reset 范围；新增/删除寄存器字段时 reset 范围会随 DSL
            /// 自动更新。返回实际复位的物理寄存器节点数量。
            pub fn reset(&self) -> usize {
                let mut reset_count = 0usize;
                $(
                    reset_count += self.$field.reset();
                )*
                reset_count
            }
        }

impl<$ctx> $crate::reg_map::RegisterBundle<$ctx> for $name<$ctx>
        $(where $where_ctx: $where_bound)?
        {
            fn build(
                scope: &mut $crate::reg_map::RegScope<'_, $ctx>,
            ) -> Result<$crate::reg_map::BuiltBundle<Self>, $crate::reg_map::LayoutError> {
                $(
                    let $field = {
                        let placed = scope.group_at(
                            ($child_offset) as u32,
                            ($child_size) as u32,
                            $child_name,
                            |child_scope| {
                                <$child_ty as $crate::reg_map::RegisterBundle<$ctx>>::build(child_scope)
                            },
                        )?;
                        placed.into_inner().into_inner()
                    };
                )*

                $(
                    $(
                        let _ = scope.reserve(
                            ($reserve_offset) as u32,
                            ($reserve_size) as u32,
                            $reserve_name,
                        )?;
                    )*
                )?

                let mut exports = std::collections::HashMap::new();
                $(
                    $(
                        let export_region = scope.view_region(
                            ($export_offset) as u32,
                            ($export_size) as u32,
                            $export_name,
                        )?;
                        if exports.insert(stringify!($export).to_string(), export_region).is_some() {
                            return Err($crate::reg_map::LayoutError::DuplicateExport {
                                bundle: stringify!($name).to_string(),
                                export: stringify!($export).to_string(),
                            });
                        }
                    )*
                )?

                Ok($crate::reg_map::BuiltBundle::new(
                    Self { $( $field, )* },
                    scope.region(),
                    exports,
                ))
            }

            fn metadata(
            ) -> Result<Vec<$crate::reg_map::RegisterMetadata>, $crate::reg_map::LayoutError> {
                let mut metadata = Vec::new();
                $(
                    for child in <$child_ty as $crate::reg_map::RegisterBundle<$ctx>>::metadata()? {
                        metadata.push(child.rebased(
                            ($child_offset) as u32,
                            stringify!($field),
                        )?);
                    }
                )*
                Ok(metadata)
            }
        }
    };
}

/// 声明式设备布局宏内部使用的 alias 展开器。
///
/// 用户不应直接调用本宏。它支持四种 source/target 组合：
///
/// - repeat -> single：每个 VF 的局部窗口映射到 PF export；
/// - single -> repeat：PF 中的多个 slot 分别映射到各 VF export；
/// - repeat -> repeat：一一对应的重复 aperture 镜像；
/// - single -> single：固定窗口镜像。
#[doc(hidden)]
#[macro_export]
macro_rules! __register_device_layout_alias {
    (
        layout: $layout:ident,
        name: $alias_name:ident,
        source: repeat $source:ident [ $index:ident ] + $source_offset:expr ;
        target: single $target:ident :: $target_export:ident ;
        access: $access_policy:expr ;
        route: $route:expr ;
    ) => {{
        for __layout_index in 0..$source.len() {
            let $index = __layout_index;
            let __source_base = $source[__layout_index]
                .region()
                .base()
                .checked_add(($source_offset) as u32)
                .ok_or($crate::reg_map::LayoutError::ArithmeticOverflow)?;
            let __target_region = $target.export(stringify!($target_export))?;
            $layout.routed_alias_in_aperture_with_policy(
                __source_base,
                __target_region,
                $route,
                $access_policy,
                format!("{}[{}]", stringify!($alias_name), $index),
            )?;
        }
    }};

    (
        layout: $layout:ident,
        name: $alias_name:ident,
        source: single $source:ident + $source_offset:expr ;
        target: repeat $target:ident [ $index:ident ] :: $target_export:ident ;
        access: $access_policy:expr ;
        route: $route:expr ;
    ) => {{
        for __layout_index in 0..$target.len() {
            let $index = __layout_index;
            let __source_base = $source
                .region()
                .base()
                .checked_add(($source_offset) as u32)
                .ok_or($crate::reg_map::LayoutError::ArithmeticOverflow)?;
            let __target_region = $target[__layout_index]
                .export(stringify!($target_export))?;
            $layout.routed_alias_in_aperture_with_policy(
                __source_base,
                __target_region,
                $route,
                $access_policy,
                format!("{}[{}]", stringify!($alias_name), $index),
            )?;
        }
    }};

    (
        layout: $layout:ident,
        name: $alias_name:ident,
        source: repeat $source:ident [ $source_index:ident ] + $source_offset:expr ;
        target: repeat $target:ident [ $target_index:ident ] :: $target_export:ident ;
        access: $access_policy:expr ;
        route: $route:expr ;
    ) => {{
        if $source.len() != $target.len() {
            return Err($crate::reg_map::LayoutError::InstanceCountMismatch {
                expected: $source.len(),
                actual: $target.len(),
            });
        }
        for __layout_index in 0..$source.len() {
            let $source_index = __layout_index;
            let $target_index = __layout_index;
            let __source_base = $source[__layout_index]
                .region()
                .base()
                .checked_add(($source_offset) as u32)
                .ok_or($crate::reg_map::LayoutError::ArithmeticOverflow)?;
            let __target_region = $target[__layout_index]
                .export(stringify!($target_export))?;
            $layout.routed_alias_in_aperture_with_policy(
                __source_base,
                __target_region,
                $route,
                $access_policy,
                format!("{}[{}]", stringify!($alias_name), $source_index),
            )?;
        }
    }};

(
        layout: $layout:ident,
        name: $alias_name:ident,
        source: single $source:ident + $source_offset:expr ;
        target: single $target:ident :: $target_export:ident ;
        access: $access_policy:expr ;
        route: $route:expr ;
    ) => {{
        let __source_base = $source
            .region()
            .base()
            .checked_add(($source_offset) as u32)
            .ok_or($crate::reg_map::LayoutError::ArithmeticOverflow)?;
        let __target_region = $target.export(stringify!($target_export))?;
        $layout.routed_alias_in_aperture_with_policy(
            __source_base,
            __target_region,
            $route,
            $access_policy,
            stringify!($alias_name),
        )?;
    }};

    (
        layout: $layout:ident,
        name: $alias_name:ident,
        source: repeat $source:ident [ $index:ident ] + $source_offset:expr ;
        target: single $target:ident :: $target_export:ident ;
        route: $route:expr ;
    ) => {{
        for __layout_index in 0..$source.len() {
            let $index = __layout_index;
            let __source_base = $source[__layout_index]
                .region()
                .base()
                .checked_add(($source_offset) as u32)
                .ok_or($crate::reg_map::LayoutError::ArithmeticOverflow)?;
            let __target_region = $target.export(stringify!($target_export))?;
            $layout.routed_alias_in_aperture(
                __source_base,
                __target_region,
                $route,
                format!("{}[{}]", stringify!($alias_name), $index),
            )?;
        }
    }};

    (
        layout: $layout:ident,
        name: $alias_name:ident,
        source: single $source:ident + $source_offset:expr ;
        target: repeat $target:ident [ $index:ident ] :: $target_export:ident ;
        route: $route:expr ;
    ) => {{
        for __layout_index in 0..$target.len() {
            let $index = __layout_index;
            let __source_base = $source
                .region()
                .base()
                .checked_add(($source_offset) as u32)
                .ok_or($crate::reg_map::LayoutError::ArithmeticOverflow)?;
            let __target_region = $target[__layout_index]
                .export(stringify!($target_export))?;
            $layout.routed_alias_in_aperture(
                __source_base,
                __target_region,
                $route,
                format!("{}[{}]", stringify!($alias_name), $index),
            )?;
        }
    }};

    (
        layout: $layout:ident,
        name: $alias_name:ident,
        source: repeat $source:ident [ $source_index:ident ] + $source_offset:expr ;
        target: repeat $target:ident [ $target_index:ident ] :: $target_export:ident ;
        route: $route:expr ;
    ) => {{
        if $source.len() != $target.len() {
            return Err($crate::reg_map::LayoutError::InstanceCountMismatch {
                expected: $source.len(),
                actual: $target.len(),
            });
        }
        for __layout_index in 0..$source.len() {
            let $source_index = __layout_index;
            let $target_index = __layout_index;
            let __source_base = $source[__layout_index]
                .region()
                .base()
                .checked_add(($source_offset) as u32)
                .ok_or($crate::reg_map::LayoutError::ArithmeticOverflow)?;
            let __target_region = $target[__layout_index]
                .export(stringify!($target_export))?;
            $layout.routed_alias_in_aperture(
                __source_base,
                __target_region,
                $route,
                format!("{}[{}]", stringify!($alias_name), $source_index),
            )?;
        }
    }};

    (
        layout: $layout:ident,
        name: $alias_name:ident,
        source: single $source:ident + $source_offset:expr ;
        target: single $target:ident :: $target_export:ident ;
        route: $route:expr ;
    ) => {{
        let __source_base = $source
            .region()
            .base()
            .checked_add(($source_offset) as u32)
            .ok_or($crate::reg_map::LayoutError::ArithmeticOverflow)?;
        let __target_region = $target.export(stringify!($target_export))?;
        $layout.routed_alias_in_aperture(
            __source_base,
            __target_region,
            $route,
            stringify!($alias_name),
        )?;
    }};
}

/// 对声明式 `repeats` 生成的固定数组批量注册同一逻辑回调。
///
/// `instance_id` 是数组中的静态实例编号，在注册回调时捕获，不参与每次 MMIO
/// 的地址重算。设备自己的 VF -> OTT、port -> engine 等 ID 转换应在业务层完成。
///
/// ```rust,ignore
/// use crate::reg_map::RepeatRegisterExt;
///
/// regs.vf_regs.on_each_write(
///     |vf| &vf.CPU_WADDR,
///     |ctx, old_value, info| {
///         let vf_id = info.source_instance.expect("repeat instance missing") as usize;
///         let ott_id = ctx.vf_to_ott(vf_id);
///         let new_value = ctx.regs.vf_regs[vf_id]
///             .CPU_WADDR
///             .at_element(info.index)
///             .read();
///         ctx.handle_cpu_waddr(ott_id, old_value, new_value);
///         Ok(())
///     },
/// );
/// ```
pub trait RepeatRegisterExt<B, const N: usize> {
    /// 尝试为 repeat 组的同名寄存器批量注册写回调。
    fn try_on_each_write<T, Ctx, I, Select, Callback>(
        &self,
        select: Select,
        callback: Callback,
    ) -> Result<&Self, RegCallbackRegistrationError>
    where
        T: RegisterValue,
        Ctx: 'static,
        I: RegIndexShape,
        Select: for<'a> Fn(&'a B) -> &'a TypedReg<T, Ctx, I>,
        Callback: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<(), RegCallbackError>
            + Send
            + Sync
            + 'static;

    /// 为 repeat 组的同名寄存器批量注册写回调。重复注册直接 panic。
    fn on_each_write<T, Ctx, I, Select, Callback>(
        &self,
        select: Select,
        callback: Callback,
    ) -> &Self
    where
        T: RegisterValue,
        Ctx: 'static,
        I: RegIndexShape,
        Select: for<'a> Fn(&'a B) -> &'a TypedReg<T, Ctx, I>,
        Callback: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<(), RegCallbackError>
            + Send
            + Sync
            + 'static;

    /// 尝试为 repeat 组的同名寄存器批量注册读回调。
    fn try_on_each_read<T, Ctx, I, Select, Callback>(
        &self,
        select: Select,
        callback: Callback,
    ) -> Result<&Self, RegCallbackRegistrationError>
    where
        T: RegisterValue,
        Ctx: 'static,
        I: RegIndexShape,
        Select: for<'a> Fn(&'a B) -> &'a TypedReg<T, Ctx, I>,
        Callback: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<T, RegCallbackError>
            + Send
            + Sync
            + 'static;

    /// 为 repeat 组的同名寄存器批量注册读回调。重复注册直接 panic。
    fn on_each_read<T, Ctx, I, Select, Callback>(
        &self,
        select: Select,
        callback: Callback,
    ) -> &Self
    where
        T: RegisterValue,
        Ctx: 'static,
        I: RegIndexShape,
        Select: for<'a> Fn(&'a B) -> &'a TypedReg<T, Ctx, I>,
        Callback: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<T, RegCallbackError>
            + Send
            + Sync
            + 'static;
}

impl<B, const N: usize> RepeatRegisterExt<B, N> for [B; N] {
    fn try_on_each_write<T, Ctx, I, Select, Callback>(
        &self,
        select: Select,
        callback: Callback,
    ) -> Result<&Self, RegCallbackRegistrationError>
    where
        T: RegisterValue,
        Ctx: 'static,
        I: RegIndexShape,
        Select: for<'a> Fn(&'a B) -> &'a TypedReg<T, Ctx, I>,
        Callback: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<(), RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        let mut selected_nodes = HashSet::new();
        for instance in self.iter() {
            let reg = select(instance);
            let node_ptr = Arc::as_ptr(&reg.node) as usize;
            if !selected_nodes.insert(node_ptr) {
                return Err(RegCallbackRegistrationError::new(
                    "repeat selector returned the same physical RegNode for multiple instances",
                ));
            }
            let node = borrow_node(&reg.node);
            if node.write_callback.is_some() {
                return Err(RegCallbackRegistrationError::already_registered(
                    &node.raw_name,
                    "on_write",
                ));
            }
        }

        let callback = Arc::new(callback);
        for (instance_id, instance) in self.iter().enumerate() {
            let shared = Arc::clone(&callback);
            select(instance).try_on_write(move |ctx, value, info| {
                let mut raw_info = *info.raw();
                if raw_info.source_instance.is_none() {
                    raw_info.source_instance = Some(instance_id as u32);
                }
                let typed_info = TypedRegAccessInfo::<I>::new(&raw_info);
                shared(ctx, value, &typed_info)
            })?;
        }
        Ok(self)
    }

    fn on_each_write<T, Ctx, I, Select, Callback>(
        &self,
        select: Select,
        callback: Callback,
    ) -> &Self
    where
        T: RegisterValue,
        Ctx: 'static,
        I: RegIndexShape,
        Select: for<'a> Fn(&'a B) -> &'a TypedReg<T, Ctx, I>,
        Callback: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<(), RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        self.try_on_each_write(select, callback)
            .unwrap_or_else(|error| panic!("failed to register repeat on_write: {error}"))
    }

    fn try_on_each_read<T, Ctx, I, Select, Callback>(
        &self,
        select: Select,
        callback: Callback,
    ) -> Result<&Self, RegCallbackRegistrationError>
    where
        T: RegisterValue,
        Ctx: 'static,
        I: RegIndexShape,
        Select: for<'a> Fn(&'a B) -> &'a TypedReg<T, Ctx, I>,
        Callback: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<T, RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        let mut selected_nodes = HashSet::new();
        for instance in self.iter() {
            let reg = select(instance);
            let node_ptr = Arc::as_ptr(&reg.node) as usize;
            if !selected_nodes.insert(node_ptr) {
                return Err(RegCallbackRegistrationError::new(
                    "repeat selector returned the same physical RegNode for multiple instances",
                ));
            }
            let node = borrow_node(&reg.node);
            if node.read_callback.is_some() {
                return Err(RegCallbackRegistrationError::already_registered(
                    &node.raw_name,
                    "on_read",
                ));
            }
        }

        let callback = Arc::new(callback);
        for (instance_id, instance) in self.iter().enumerate() {
            let shared = Arc::clone(&callback);
            select(instance).try_on_read(move |ctx, value, info| {
                let mut raw_info = *info.raw();
                if raw_info.source_instance.is_none() {
                    raw_info.source_instance = Some(instance_id as u32);
                }
                let typed_info = TypedRegAccessInfo::<I>::new(&raw_info);
                shared(ctx, value, &typed_info)
            })?;
        }
        Ok(self)
    }

    fn on_each_read<T, Ctx, I, Select, Callback>(
        &self,
        select: Select,
        callback: Callback,
    ) -> &Self
    where
        T: RegisterValue,
        Ctx: 'static,
        I: RegIndexShape,
        Select: for<'a> Fn(&'a B) -> &'a TypedReg<T, Ctx, I>,
        Callback: for<'info> Fn(
                &mut Ctx,
                T,
                &TypedRegAccessInfo<'info, I>,
            ) -> Result<T, RegCallbackError>
            + Send
            + Sync
            + 'static,
    {
        self.try_on_each_read(select, callback)
            .unwrap_or_else(|error| panic!("failed to register repeat on_read: {error}"))
    }
}

/// 生成最终设备地址布局类型。
///
/// 推荐使用声明式 `singles / repeats / aliases` 语法。宏会自动完成：
///
/// - 创建所有 aperture；
/// - 调用 [`RegisterBundle::build`]；
/// - 把重复实例的 `Vec<Placed<BuiltBundle<T>>>` 转换为 `[T; N]`；
/// - `[T; N]` 可通过 [`RepeatRegisterExt`] 一次性注册整组回调；
/// - 解包 `Placed` / `BuiltBundle`；
/// - 创建 routed alias；
/// - 调用 [`RegLayout::finish`]；
/// - 生成最终强类型输出 struct。
///
///
/// `aliases` 支持 single/repeat 之间的普通或 routed alias；repeat source 的静态
/// instance 会在 finalize 时写入 alias lookup，因此回调直接读取
/// `info.source_instance`，无需重新从地址除 stride。
///
/// 条件化或非常规布局仍可使用 `build |layout| { ... }` 高级模式。
#[macro_export]
macro_rules! register_device_layout {
    (
        $(#[$meta:meta])*
        $vis:vis layout $name:ident<$ctx:ident>
        $(where $where_ctx:ident : $where_bound:path $(,)?)?
        {
            map_size: $map_size:expr ;

            output $output:ident {
                singles {
                    $(
                        $(#[$single_meta:meta])*
                        $single_vis:vis $single_field:ident : $single_ty:ty = {
                            base: $single_base:expr,
                            size: $single_size:expr,
                            name: $single_name:expr,
                            $(reset_scope: $single_reset_scope:expr,)?
                        } ;
                    )*
                }

                repeats {
                    $(
                        $(#[$repeat_meta:meta])*
                        $repeat_vis:vis $repeat_field:ident : $repeat_ty:ty = {
                            count: $repeat_count:expr,
                            base: $repeat_base:expr,
                            stride: $repeat_stride:expr,
                            size: $repeat_size:expr,
                            name: $repeat_name:expr,
                            $(reset_scope: $repeat_reset_scope:expr,)?
                            $(
                                identity: {
                                    domain: $identity_domain:expr,
                                    offset: $identity_offset:expr,
                                    size: $identity_size:expr,
                                    mode: $identity_mode:expr,
                                    name: $identity_name:expr,
                                    $(
                                        trace: {
                                            request: $identity_trace_request:expr,
                                            resolved: $identity_trace_resolved:expr,
                                        },
                                    )?
                                },
                            )?
                        } ;
                    )*
                }
            }

            $(
                aliases {
                    $(
                        each $alias_name:ident {
                            $($alias_body:tt)*
                        }
                    )*
                }
            )?
        }
    ) => {
        $(#[$meta])*
        $vis struct $output<$ctx> {
            $(
                $(#[$single_meta])*
                $single_vis $single_field: $single_ty,
            )*
            $(
                $(#[$repeat_meta])*
                $repeat_vis $repeat_field: [$repeat_ty; $repeat_count],
            )*
        }

        impl<$ctx> $output<$ctx>
        $(where $where_ctx: $where_bound)?
        {
            /// 复位当前 device-layout output 持有的全部寄存器组。
            ///
            /// singles 和 repeats 都由 DSL 自动展开，因此新增寄存器组后无需维护
            /// 手工 reset 列表。返回实际复位的物理寄存器节点数量。
            pub fn reset(&self) -> usize {
                let mut reset_count = 0usize;
                $(
                    reset_count += self.$single_field.reset();
                )*
                $(
                    for group in &self.$repeat_field {
                        reset_count += group.reset();
                    }
                )*
                reset_count
            }
        }

        $(#[$meta])*
        $vis struct $name<$ctx>(std::marker::PhantomData<$ctx>);

        // 地址视图不依赖 Ctx bound，因此独立生成无约束 impl。
        impl<$ctx> $name<$ctx> {
            $(
                #[allow(non_upper_case_globals)]
                $single_vis const $single_field: $crate::reg_map::PhysicalAddressWindow =
                    $crate::reg_map::PhysicalAddressWindow::new(
                        ($single_base) as u32,
                        ($single_size) as u32,
                    );
            )*
            $(
                #[allow(non_upper_case_globals)]
                $repeat_vis const $repeat_field: $crate::reg_map::PhysicalRepeatAddressWindow =
                    $crate::reg_map::PhysicalRepeatAddressWindow::new(
                        ($repeat_base) as u32,
                        ($repeat_count) as usize,
                        ($repeat_stride) as u32,
                        ($repeat_size) as u32,
                    );
            )*
        }

        impl<$ctx> $name<$ctx>
        $(where $where_ctx: $where_bound)?
        {
            pub const MAP_SIZE: usize = ($map_size) as usize;

            pub fn build(
                map: &mut $crate::reg_map::RegisterMap<$ctx>,
            ) -> Result<$output<$ctx>, $crate::reg_map::LayoutError> {
                let mut __register_layout = map.layout(stringify!($name));

                $(
                    let $single_field = __register_layout.aperture_at(
                        ($single_base) as u32,
                        ($single_size) as u32,
                        $single_name,
                        |scope| {
                            $(scope.set_default_reset_scope($single_reset_scope);)?
                            <$single_ty as $crate::reg_map::RegisterBundle<$ctx>>::build(scope)
                        },
                    )?;
                )*

                $(
                    let $repeat_field = __register_layout.repeat_aperture_at(
                        ($repeat_base) as u32,
                        ($repeat_count) as usize,
                        ($repeat_stride) as u32,
                        ($repeat_size) as u32,
                        $repeat_name,
                        |scope, _instance_index| {
                            let index = _instance_index;
                            $(scope.set_default_reset_scope($repeat_reset_scope);)?
                            <$repeat_ty as $crate::reg_map::RegisterBundle<$ctx>>::build(scope)
                        },
                    )?;
                    $(
                        let __identity_trace_labels = None;
                        $(
                            let __identity_trace_labels = Some(
                                $crate::reg_map::IdentityTraceLabels::new(
                                    $identity_trace_request,
                                    $identity_trace_resolved,
                                ),
                            );
                        )?
                        __register_layout.identity_repeat_window_with_trace(
                            ($repeat_base) as u32,
                            ($repeat_count) as usize,
                            ($repeat_stride) as u32,
                            ($repeat_size) as u32,
                            ($identity_offset) as u32,
                            ($identity_size) as u32,
                            ($identity_domain) as u32,
                            $identity_mode,
                            __identity_trace_labels,
                            $identity_name,
                        )?;
                    )?
                )*

                $(
                    $(
                        $crate::__register_device_layout_alias! {
                            layout: __register_layout,
                            name: $alias_name,
                            $($alias_body)*
                        }
                    )*
                )?

                let __output = $output {
                    $(
                        $single_field: $single_field.into_inner().into_inner(),
                    )*
                    $(
                        $repeat_field: $crate::reg_map::placed_bundles_into_array::<
                            $repeat_ty,
                            { $repeat_count }
                        >($repeat_field)?,
                    )*
                };

                __register_layout.finish()?;
                Ok(__output)
            }

            pub fn create(
                map_name: &str,
                logger: Option<$crate::reg_map::SharedLogger>,
            ) -> Result<(
                $crate::reg_map::RegisterMap<$ctx>,
                $output<$ctx>,
            ), $crate::reg_map::LayoutError> {
                let mut map = $crate::reg_map::RegisterMap::<$ctx>::new(
                    Self::MAP_SIZE,
                    map_name,
                    logger,
                );
                let output = Self::build(&mut map)?;
                Ok((map, output))
            }
        }
    };

// -----------------------------------------------------------------
    // 兼容旧版高级模式。
    // -----------------------------------------------------------------
    (
        $(#[$meta:meta])*
        $vis:vis layout $name:ident<$ctx:ident>
        $(where $where_ctx:ident : $where_bound:path $(,)?)?
        {
            map_size: $map_size:expr ;
            output: $output:ty ;
            build |$layout:ident| $body:block
        }
    ) => {
        $(#[$meta])*
        $vis struct $name<$ctx>(std::marker::PhantomData<$ctx>);

        impl<$ctx> $name<$ctx>
        $(where $where_ctx: $where_bound)?
        {
            pub const MAP_SIZE: usize = ($map_size) as usize;

            pub fn build(
                map: &mut $crate::reg_map::RegisterMap<$ctx>,
            ) -> Result<$output, $crate::reg_map::LayoutError> {
                let mut __register_layout = map.layout(stringify!($name));
                let __result: $output = {
                    let $layout = &mut __register_layout;
                    $body
                }?;
                __register_layout.finish()?;
                Ok(__result)
            }

            pub fn create(
                map_name: &str,
                logger: Option<$crate::reg_map::SharedLogger>,
            ) -> Result<(
                $crate::reg_map::RegisterMap<$ctx>,
                $output,
            ), $crate::reg_map::LayoutError> {
                let mut map = $crate::reg_map::RegisterMap::<$ctx>::new(
                    Self::MAP_SIZE,
                    map_name,
                    logger,
                );
                let output = Self::build(&mut map)?;
                Ok((map, output))
            }
        }
    };
}
