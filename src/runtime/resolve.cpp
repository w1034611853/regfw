#include "internal/runtime_impl.hpp"

namespace reg {
// Address helpers and alias/identity resolution.
std::uint64_t RegisterMap::checked_map_size(std::uint64_t size) {
    if (!size || size % 4)
        throw Error("invalid map size", ErrorKind::Configuration);
    return size;
}

void RegisterMap::require_initialized() const {
    if (!size_)
        throw Error("register map has not been initialized", ErrorKind::Configuration);
}

void RegisterMap::mutable_layout() const {
    require_initialized();
    if (finalized_)
        throw Error("register layout is finalized", ErrorKind::Configuration);
}

void RegisterMap::mutable_bindings() const {
    require_initialized();
    if (finalized_)
        throw Error("callback/resolver bindings are frozen after finish", ErrorKind::Configuration);
}

void RegisterMap::region_check(std::uint64_t base, std::uint64_t n) const {
    if (!n || base % 4 || n % 4 || base > size_ || n > size_ - base)
        throw Error("invalid/out-of-range 4-byte-aligned region", ErrorKind::Configuration);
}

RegisterMap::AliasEntry RegisterMap::resolve_static(std::uint64_t address, unsigned size) const {
    if (formula_) {
        AliasEntry out;
        if (formula_->decode(address, out)) {
            const auto lane = address & 3;
            if (lane >= out.available || size > out.available - lane)
                throw Error("access crosses selected view target", ErrorKind::Decode);
            out.target += lane;
            out.available -= lane;
            return out;
        }
    }
    AliasEntry hole;
    hole.target = address;
    return hole;
}

detail::AccessFailure RegisterMap::identity_failure(IdentityCheck status, std::source_location at) {
    switch (status) {
        case IdentityCheck::Unbound:
            return {ErrorKind::Configuration, "identity resolver is not configured", {}, at};
        case IdentityCheck::InvalidId:
            return {
                ErrorKind::Identity, "identity resolver returned an invalid unsigned ID", {}, at};
        case IdentityCheck::OutOfRange:
            return {ErrorKind::Identity, "resolved identity out of range", {}, at};
        case IdentityCheck::Ok:
            return {};
    }
    return {};
}

detail::AccessFailure RegisterMap::resolve_identity_checked(const detail::IdentityWindow& window,
                                                            const IdentityResolveRequest& request,
                                                            AccessIdentity& identity,
                                                            std::source_location at) const {
    IdentityCheck status{};
    if (auto error = detail::invoke_access_user(
            [&] {
                status = resolve_identity(window, request, identity);
            },
            "identity resolver failed"))
        return error;
    return identity_failure(status, at);
}

std::tuple<std::uint64_t, AccessRoute, std::optional<AccessIdentity>>
RegisterMap::resolve_address_with_identity(std::uint64_t address, unsigned size) {
    if (!RegisterAccessWidthPolicy::size_bit(size) || (address & (size - 1)))
        throw Error("invalid/unaligned access", ErrorKind::Unsupported);
    if (address >= size_ || size > size_ - address) {
        require_initialized();
        throw Error("address outside map", ErrorKind::Decode);
    }
    const auto source = resolve_static(address, size);
    if (source.identity_index) {
        const auto& w = identities_[*source.identity_index];
        if (auto match = w.match(address, size, source.instance)) {
            AccessIdentity identity;
            if (auto error = resolve_identity_checked(w,
                                                      {w.domain,
                                                       match->first,
                                                       address,
                                                       source.target,
                                                       match->second,
                                                       static_cast<std::uint8_t>(size),
                                                       source.route,
                                                       IdentityAddressSource::Bus},
                                                      identity)) {
                if (error.cause && !error.message)
                    std::rethrow_exception(error.cause); // public throwing query
                throw Error(error.message, error.kind, error.location, error.cause);
            }
            if (w.mode == IdentityRemapMode::RedirectBank) {
                const auto bus =
                    w.base + std::uint64_t(identity.resolved_id) * w.stride + match->second;
                const auto target = resolve_static(bus, size);
                return {target.target,
                        source.route.is_direct() ? target.route : source.route,
                        identity};
            }
            return {source.target, source.route, identity};
        }
    }
    return {source.target, source.route, std::nullopt};
}

detail::AccessFailure RegisterMap::resolve(std::uint64_t address,
                                           unsigned size,
                                           RegTransactionKind kind,
                                           RegData value,
                                           const AliasEntry* selected) {
    if (!RegisterAccessWidthPolicy::size_bit(size) || (address & (size - 1)))
        return {ErrorKind::Unsupported, "invalid/unaligned access"};
    if (address >= size_ || size > size_ - address) {
        return size_ ? detail::AccessFailure{ErrorKind::Decode, "address outside map"}
                     : detail::AccessFailure{ErrorKind::Configuration,
                                             "register map has not been initialized"};
    }
    if (!selected && formula_)
        selected = formula_->decode(address, access_scratch_->decoded[0]);
    if (!selected)
        return {ErrorKind::Decode, "unmapped entity view address"};
    return resolve_plan(address, size, kind, value, *selected);
}

detail::AccessFailure RegisterMap::resolve_plan(std::uint64_t address,
                                                unsigned size,
                                                RegTransactionKind kind,
                                                RegData value,
                                                const AliasEntry& source) {
    auto& out = access_scratch_->resolution;
    auto& alias = out.alias;
    auto& identity = out.identity;
    identity.reset();
    auto lane = address & 3;
    if (lane >= source.available || size > source.available - lane)
        return {ErrorKind::Decode, "access crosses selected view target"};
    const auto alias_address = source.target + lane;
    const auto* target = &source;
    alias = {alias_address, source.route, source.policy, source.pre_access_chain};
    auto instance = source.instance;
    bool used = source.used;
    if (source.identity_index) {
        const auto& w = identities_[*source.identity_index];
        if (auto match = w.match(address, size, instance)) {
            AccessIdentity resolved;
            if (auto error = resolve_identity_checked(w,
                                                      {w.domain,
                                                       match->first,
                                                       address,
                                                       alias.target,
                                                       match->second,
                                                       static_cast<std::uint8_t>(size),
                                                       alias.route,
                                                       IdentityAddressSource::Bus},
                                                      resolved))
                return error;
            identity = resolved;
            if (w.mode == IdentityRemapMode::RedirectBank) {
                const auto bus =
                    w.base + std::uint64_t(identity->resolved_id) * w.stride + match->second;
                target = formula_->decode(bus, access_scratch_->decoded[1]);
                if (!target)
                    return {ErrorKind::Decode, "unmapped entity view address"};
                lane = bus & 3;
                if (lane >= target->available || size > target->available - lane)
                    return {ErrorKind::Decode, "access crosses selected view target"};
                if (alias.route.is_direct())
                    alias.route = target->route;
                alias.policy = alias.policy.intersect(target->policy);
                if (!instance)
                    instance = match->first;
                used |= target->used;
                alias.target = target->target + lane;
                alias.pre_access_chain = target->pre_access_chain;
            }
        }
    }
    auto e = target->target_entry;
    auto& n = *e.node;
    if (size == 8) {
        if (alias.target % 8 || e.byte_offset + 8 > n.value_size)
            return {ErrorKind::Unsupported, "invalid 64-bit access pair"};
    } else {
        const auto target_lane = unsigned(alias.target & 3);
        if (target_lane + size > 4)
            return {ErrorKind::Unsupported, "access crosses lookup word"};
        e.byte_offset += target_lane;
    }
    out.entry = e;
    auto& i = out.info;
    i.index_fields.size = i.mapped_fields.size = 0;
    i.access_group = {};
    i.wide_values = nullptr;
    i.kind = kind;
    i.view_path = target->view_name;
    i.address = address;
    i.alias_resolved_address = alias_address;
    i.resolved_address = alias.target;
    i.size = static_cast<std::uint8_t>(size);
    i.internal_byte_offset = static_cast<std::uint8_t>(e.byte_offset);
    detail::copy_index(i.request_index, e.view->indices[e.linear]);
    detail::copy_index(i.index, i.request_index);
    i.raw_data = kind == RegTransactionKind::Write ? value & detail::low_mask(size * 8) : 0;
    i.register_width_bits = n.value_size * 8;
    i.bus_data = e.byte_offset < 8 ? i.raw_data << (e.byte_offset * 8) : 0;
    i.bus_mask = e.byte_offset < 8 ? detail::low_mask(size * 8) << (e.byte_offset * 8) : 0;
    if (auto error = detail::invoke_access_user([&] {
            i.stored_before = i.stored_after = n.read_scalar(e.linear);
        }))
        return error;
    i.route = alias.route;
    i.alias_access_policy = alias.policy;
    i.source_instance = instance ? instance : target->instance;
    i.is_alias = used;
    if (identity) {
        i.request_identity = identity->request_id;
        i.resolved_identity = identity->resolved_id;
        i.identity_domain = identity->domain;
        i.identity_mode = identity->mode;
        i.identity_source = identity->source;
    } else {
        i.request_identity.reset();
        i.resolved_identity.reset();
        i.identity_domain.reset();
        i.identity_mode.reset();
        i.identity_source.reset();
    }
    return {};
}

detail::AccessFailure RegisterMap::validate_access(const Resolution& r) const {
    auto& n = *r.entry.node;
    auto& i = r.info;
    if (!n.widths.allows(i.size) || unsigned(i.internal_byte_offset) + i.size > n.value_size ||
        (n.widths.alignment == RegisterAlignment::RegisterBase && i.internal_byte_offset))
        return {ErrorKind::Unsupported, "register width/alignment denied"};
    return {};
}

detail::AccessFailure RegisterMap::derive(Resolution& r) {
    auto& n = *r.entry.node;
    if (n.derivations.empty())
        return {};
    auto& i = r.info;
    if (const auto* plan = n.single_index.get()) {
        i.access_group = n.derivations.front().name;
        const auto original = i.request_index.values[plan->dimension];
        i.index_fields.entries.activate();
        i.mapped_fields.entries.activate();
        i.index_fields.entries[0] = {plan->source, plan->source_name, original, plan->dimension};
        i.index_fields.size = 1;
        RegData value;
        if (auto error = plan->resolver->resolve(i, original, value))
            return error;
        i.mapped_fields.entries[0] = {plan->output,
                                      plan->output_name,
                                      value,
                                      plan->metadata_only ? std::nullopt
                                                          : std::optional(plan->dimension)};
        i.mapped_fields.size = 1;
        if (!plan->metadata_only) {
            if (value >= plan->extent)
                return {ErrorKind::Access, "mapped element out of range"};
            if (value != original) {
                const auto linear = r.entry.linear - original * plan->coefficient +
                                    static_cast<std::uint32_t>(value) * plan->coefficient;
                r.entry.linear = linear;
                i.index.linear_value = linear;
                i.index.values[plan->dimension] = static_cast<std::uint32_t>(value);
                return detail::invoke_access_user([&] {
                    i.stored_before = i.stored_after = n.read_scalar(linear);
                });
            }
        }
        return {};
    }
    for (const auto& d : n.derivations) {
        i.access_group = d.name;
        if (auto error = d.callback(i))
            return error;
    }
    auto coords = i.request_index.values;
    std::array<std::optional<std::uint32_t>, MAX_REG_DIMS> chosen{};
    bool changed = false;
    for (std::size_t j = 0; j < i.mapped_fields.size; ++j) {
        auto& f = i.mapped_fields.entries[j];
        if (!f.dimension)
            continue;
        auto d = *f.dimension;
        if (d >= n.dims.size())
            return {ErrorKind::Device, "mapped dimension outside rank"};
        if (f.value > UINT32_MAX || f.value >= n.dims[d])
            return {ErrorKind::Access, "mapped element out of range"};
        if (chosen[d] && *chosen[d] != f.value)
            return {ErrorKind::Device, "conflicting physical dimension mappings"};
        chosen[d] = static_cast<std::uint32_t>(f.value);
        changed |= coords[d] != f.value;
        coords[d] = static_cast<std::uint32_t>(f.value);
    }
    if (changed) {
        std::size_t linear = 0;
        for (std::size_t d = 0; d < n.dims.size(); ++d)
            linear = linear * n.dims[d] + coords[d];
        r.entry.linear = static_cast<std::uint32_t>(linear);
        detail::copy_index(i.index, r.entry.view->indices[linear]);
        // Match Rust: access-group remap changes element/index; resolved_address
        // remains the bus/alias/identity address (not a re-encoded element address).
        return detail::invoke_access_user([&] {
            i.stored_before = i.stored_after = n.read_scalar(linear);
        });
    }
    return {};
}

std::optional<RegMemTxResult> RegisterMap::prepare(Resolution& r) {
    auto error = validate_access(r);
    if (!error)
        error = derive(r);
    if (!error)
        return {};
    log_error("access mapping/validation", r.entry.node->name, &r.info, &error);
    return error.result;
}

bool RegisterMap::pre(Resolution& r) {
    return pre(*r.entry.node, r.alias.pre_access_chain, r.info);
}

void RegisterMap::access_log(const Resolution& r,
                             RegData value,
                             std::string_view action) const noexcept {
    const auto level = access_log_level(*r.entry.node);
    if (level == HLOG_LEVEL_OFF)
        return;
    emit_log({level,
              r.info.is_read() ? "Read" : "Write",
              r.entry.view->names[r.entry.linear],
              &r.info,
              value,
              action,
              {},
              r.identity ? &*r.identity : nullptr});
}
} // namespace reg
