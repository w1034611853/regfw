#include "internal/runtime_impl.hpp"

namespace reg {
namespace {
std::uint32_t
store_scalar_word(std::byte* data, std::uint32_t before, std::uint32_t value, std::uint32_t mask) {
    const auto after = (before & ~mask) | (value & mask);
    std::memcpy(data, &after, sizeof(after));
    return after;
}
} // namespace

// The caller selects the register and samples storage at the point required
// by its resolver and hook pipeline.
template <bool Writing, class Log>
REGFW_DETAIL_ALWAYS_INLINE inline RegMmioReadResult
RegisterMap::execute_scalar(Node& n, std::byte* p, detail::ScalarAccessFrame& frame, Log&& log) {
    if constexpr (Writing) {
        frame.after = store_scalar_word(p, frame.before, frame.raw, n.writable_mask);
        log(frame.after);
        if (auto* fn = n.write_callback.get())
            try {
                fn->from_frame(frame.before, frame);
            } catch (...) {
                log_error("on_write", n.name, frame);
            }
        return {};
    } else {
        RegData returned = frame.before;
        bool source_ok = true;
        if (auto* fn = n.read_callback.get())
            try {
                returned = fn->from_frame(returned, frame) & 0xffffffff;
            } catch (...) {
                log_error("on_read", n.name, frame);
                returned = REG_READ_CALLBACK_ERROR_MAGIC & 0xffffffff;
                source_ok = false;
            }
        log(returned);
        if (source_ok)
            if (auto* fn = n.read_complete_callback.get())
                try {
                    fn->from_frame(returned, frame);
                } catch (...) {
                    log_error("on_read_complete", n.name, frame);
                }
        return {returned};
    }
}

// Scalar and mapped fast paths (preserve the same callback/transaction semantics).
template <bool Writing>
REGFW_DETAIL_ALWAYS_INLINE inline std::optional<RegMmioReadResult>
RegisterMap::fast_scalar(std::uint64_t address,
                         RegData value,
                         Node& n,
                         std::uint32_t linear,
                         const detail::ScalarAccessSite& site,
                         const detail::RegViewLayout* layout,
                         std::uint64_t target) {
    constexpr bool writing = Writing;
    if (access_log_level(n) != HLOG_LEVEL_OFF)
        return {};
    auto* p = n.scalar_data + std::size_t(linear) * n.scalar_stride;
    std::uint32_t stored;
    std::memcpy(&stored, p, 4);
    if (writing && !n.write_callback) {
        store_scalar_word(p, stored, value, n.writable_mask);
        return RegMmioReadResult{};
    }
    if (!writing && !n.read_callback && !n.read_complete_callback)
        return RegMmioReadResult{stored};

    detail::ScalarAccessFrame frame{&site,
                                    address,
                                    writing ? std::uint32_t(value) : 0,
                                    stored,
                                    stored,
                                    writing ? RegTransactionKind::Write : RegTransactionKind::Read,
                                    nullptr,
                                    &layout->indices[linear],
                                    target};
    return execute_scalar<Writing>(n, p, frame, [&](RegData returned) {
        if constexpr (!Writing)
            if (const auto level = access_log_level(n); level != HLOG_LEVEL_OFF)
                log_frame(level, "Read", layout->names[linear], frame, returned);
    });
}

template <class MakeError>
REGFW_DETAIL_NOINLINE RegMmioReadResult
RegisterMap::scalar_request_failure(RegTransactionKind kind,
                                    std::uint64_t address,
                                    RegData value,
                                    MakeError make_error) const noexcept {
    return {kind == RegTransactionKind::Write ? 0 : INVALID_READ_VALUE & 0xffffffff,
            request_error(kind, address, value, 4, make_error())};
}

template <bool Writing, class Selection>
RegMmioReadResult
RegisterMap::mapped_scalar(std::uint64_t address, RegData value, const Selection& source) {
    constexpr bool writing = Writing;
    constexpr auto kind = Writing ? RegTransactionKind::Write : RegTransactionKind::Read;
    const auto& origin = *source.context;
    const auto source_address = source.canonical(address);
    auto target = source;
    auto target_address = source_address;
    auto route = origin.route;
    auto policy = origin.policy;
    auto instance = origin.instance;
    bool used = origin.used;
    std::optional<AccessIdentity> identity;
    if (origin.identity_index != detail::STATIC_NONE) {
        const auto& w = identities_[origin.identity_index];
        const auto request = origin.request_id;
        const auto inner = origin.mount_inner + (address - origin.mount->base);
        AccessIdentity resolved;
        IdentityCheck status;
        try {
            status = resolve_identity(w,
                                      {w.domain,
                                       request,
                                       address,
                                       source_address,
                                       inner,
                                       4,
                                       route,
                                       IdentityAddressSource::Bus},
                                      resolved);
        } catch (const Error& error) {
            return scalar_request_failure(kind, address, value, [&] {
                return detail::callback_failure(error);
            });
        } catch (...) {
            return scalar_request_failure(kind, address, value, [] {
                return detail::callback_failure("identity resolver failed");
            });
        }
        if (status != IdentityCheck::Ok) [[unlikely]]
            return scalar_request_failure(kind, address, value, [&] {
                return identity_failure(status, std::source_location::current());
            });
        identity = resolved;
        if (w.mode == IdentityRemapMode::RedirectBank) {
            const auto id = identity->resolved_id;
            const auto bus = w.base + std::uint64_t(id) * w.stride + inner;
            target = source.redirected(id);
            target_address = target.canonical(bus);
            if (route.is_direct())
                route = target.context->route;
            policy = policy.intersect(target.context->policy);
            if (!instance)
                instance = request;
            used |= target.context->used;
        }
    }
    const auto& bound = *target.context;
    auto linear = bound.binding->linear + target.access->linear;
    auto& n = *bound.node;
    auto data_at = [&](std::uint32_t index) {
        return n.scalar_data + std::size_t(index) * n.scalar_stride;
    };
    auto word_at = [&](std::uint32_t index) {
        std::uint32_t word;
        std::memcpy(&word, data_at(index), sizeof(word));
        return word;
    };
    const auto* plan = n.single_index.get();
    const auto* resolver = plan ? plan->resolver->callback.get() : nullptr;
    const bool allowed = writing ? policy.allow_write : policy.allow_read;
    const bool hooks = pre_access_ || bound.pre_access_chain;
    const bool callbacks =
        writing ? bool(n.write_callback) : n.read_callback || n.read_complete_callback;
    const bool unobserved = !hooks && !callbacks;
    const auto plain = [&](std::uint32_t index, std::uint32_t before) {
        if constexpr (Writing) {
            store_scalar_word(data_at(index), before, value, n.writable_mask);
            return RegMmioReadResult{0};
        } else {
            return RegMmioReadResult{before};
        }
    };
    const auto logical_before = word_at(linear);
    if (!plan && allowed && unobserved && access_log_level(n) == HLOG_LEVEL_OFF)
        return plain(linear, logical_before);

    const auto& coordinate = bound.node_layout->indices[linear];
    const auto logical = plan ? coordinate.values[plan->dimension] : 0;
    detail::MappedAccessFrame mapped;
    detail::ScalarAccessFrame frame{&bound,
                                    address,
                                    writing ? std::uint32_t(value) : 0,
                                    logical_before,
                                    logical_before,
                                    writing ? RegTransactionKind::Write : RegTransactionKind::Read,
                                    &mapped};
    // A rich resolver, register hook or denied access always needs this
    // frame. Only the unobserved coordinate-only case defers assembly.
    const bool deferred = unobserved && allowed && resolver && resolver->coordinate_only();
    auto populate = [&] {
        mapped.source_address = source_address;
        mapped.target_address = target_address;
        mapped.view_name = bound.view_name;
        mapped.identity = identity ? &*identity : nullptr;
        mapped.request = &coordinate;
        mapped.linear = linear;
        mapped.route = route;
        mapped.policy = policy;
        mapped.instance = instance ? instance : bound.instance;
        mapped.used = used;
        mapped.index_scratch = &access_scratch_->index;
        mapped.mapped_scratch = &access_scratch_->mapped;
        if (allowed && plan) {
            mapped.mapping = plan;
            mapped.group = n.derivations.front().name;
            mapped.logical = logical;
        }
    };
    if (!deferred)
        populate();
    const auto invalid = INVALID_READ_VALUE & 0xffffffff;
    if (!allowed) {
        if (log_enabled(HLOG_LEVEL_WARN))
            log_frame(HLOG_LEVEL_WARN,
                      writing ? "alias write denied" : "alias read denied",
                      n.name,
                      frame,
                      writing ? value : 0);
        const auto action = writing ? policy.denied_write : policy.denied_read;
        return RegMmioReadResult{writing ? 0 : invalid,
                                 action == DeniedAccessAction::Ignore
                                     ? RegMemTxResult::Ignored
                                     : RegMemTxResult::AccessError};
    }
    if (plan) {
        auto failed = [&](RegMemTxResult result,
                          const char* message = nullptr,
                          std::string_view subject = {},
                          std::source_location at = std::source_location::current()) {
            if (log_enabled(HLOG_LEVEL_ERROR)) {
                if (deferred)
                    populate();
                if (message)
                    log_index_failure(n.name, frame, message, subject, at);
                else
                    log_error("access mapping/validation", n.name, frame);
            }
            return RegMmioReadResult{writing ? 0 : invalid, result};
        };
        if (!resolver) [[unlikely]]
            return failed(RegMemTxResult::DeviceError,
                          "access resolver is not bound: ",
                          plan->resolver->name);
        detail::CheckedIndex index;
        try {
            if (resolver->coordinate_only()) {
                const auto id = identity ? identity->resolved_id
                                         : instance.value_or(bound.instance.value_or(0));
                index = resolver->from_coordinates(id, logical);
            } else {
                index = resolver->from_frame(frame);
            }
        } catch (const Error& error) {
            return failed(error.result);
        } catch (...) {
            return failed(RegMemTxResult::DeviceError);
        }
        mapped.mapped = index.value;
        mapped.has_mapped = true;
        if (index.value >= plan->extent) [[unlikely]] {
            if (index.error) {
                mapped.has_mapped = false;
                return failed(detail::access_status(index.error->kind), index.error->message);
            }
            return failed(RegMemTxResult::AccessError, "mapped element out of range");
        }
        mapped.index_valid = true;
        if (mapped.mapped != logical)
            linear = linear - logical * plan->coefficient +
                     static_cast<std::uint32_t>(mapped.mapped) * plan->coefficient;
        if (unobserved && access_log_level(n) == HLOG_LEVEL_OFF)
            return plain(linear, word_at(linear));
        if (deferred)
            populate();
        mapped.linear = linear;
    }
    if (hooks) {
        if (plan && mapped.mapped != logical)
            frame.before = frame.after = word_at(linear);
        if (!pre(n, bound.pre_access_chain, frame))
            return RegMmioReadResult{writing ? 0 : REG_READ_CALLBACK_ERROR_MAGIC & 0xffffffff,
                                     writing ? RegMemTxResult::Ignored : RegMemTxResult::Ok};
    }
    auto* p = data_at(linear);
    const auto before = plan || hooks ? word_at(linear) : logical_before;
    frame.before = frame.after = before;
    auto log = [&](RegData returned) {
        if (const auto level = access_log_level(n); level != HLOG_LEVEL_OFF)
            log_frame(level,
                      writing ? "Write" : "Read",
                      bound.node_layout->names[linear],
                      frame,
                      returned);
    };
    return execute_scalar<Writing>(n, p, frame, log);
}

template <bool Writing>
REGFW_DETAIL_ALWAYS_INLINE inline std::optional<RegMmioReadResult> RegisterMap::try_fast_mmio(
    std::uint64_t address, RegData value, unsigned size, const AliasEntry*& selected) {
    if (!finalized_ || size != 4)
        return {};

    constexpr auto kind = Writing ? RegTransactionKind::Write : RegTransactionKind::Read;
    constexpr auto invalid = Writing ? 0 : INVALID_READ_VALUE & 0xffffffff;
    if (address & 3) [[unlikely]] {
        if (!logger_)
            return RegMmioReadResult{invalid, RegMemTxResult::Unsupported};
        return scalar_request_failure(kind, address, value, [] {
            return detail::AccessFailure{ErrorKind::Unsupported, "invalid/unaligned access"};
        });
    }

    detail::FormulaDecoder::PreparedHit hit;
    if (!formula_->find_prepared(address, hit)) [[unlikely]] {
        if (!logger_)
            return RegMmioReadResult{invalid, RegMemTxResult::DecodeError};
        return scalar_request_failure(kind, address, value, [&] {
            return detail::AccessFailure{ErrorKind::Decode,
                                         address < size_ ? "unmapped entity view address"
                                                         : "address outside map"};
        });
    }
    const auto& context = *hit.context;
    using Path = detail::FormulaDecoder::Path;
    const auto path = Writing ? context.write_path : context.read_path;
    if (path == Path::Mapped)
        return mapped_scalar<Writing>(address, value, hit);
    if (path == Path::Scalar)
        if (auto result = fast_scalar<Writing>(address,
                                               value,
                                               *context.node,
                                               context.binding->linear + hit.access->linear,
                                               context,
                                               context.node_layout,
                                               hit.canonical(address)))
            return result;
    // A generic access (including enabled logging) reuses the initial hit.
    auto& entry = access_scratch_->decoded[0];
    formula_->fill_prepared(hit, address, entry);
    selected = &entry;
    return {};
}

// Public MMIO entry points and QEMU adapters.
RegMmioWriteResult
RegisterMap::try_mmio_write_sized(std::uint64_t address, RegData value, unsigned size) {
    if (logger_ && size < sizeof(value) && (value >> (size * 8)) &&
        RegisterAccessWidthPolicy::size_bit(size))
        warn_truncated_write(address, value, size);
    const AliasEntry* selected = nullptr;
    if (auto fast = try_fast_mmio<true>(address, value, size, selected))
        return {fast->result};
    return write_mmio_fallback(address, value, size, selected);
}

// Generic writes construct full failure and access contexts. Keep those
// temporaries out of the entry frame used by scalar and mapped writes.
REGFW_DETAIL_NOINLINE RegMmioWriteResult RegisterMap::write_mmio_fallback(
    std::uint64_t address, RegData value, unsigned size, const AliasEntry* selected) {
    if (auto error = resolve(address, size, RegTransactionKind::Write, value, selected))
        return {request_error(RegTransactionKind::Write, address, value, size, error)};
    auto& r = access_scratch_->resolution;
    auto& n = *r.entry.node;
    auto& i = r.info;
    if (!r.alias.policy.allow_write) {
        emit_log({HLOG_LEVEL_WARN, "alias write denied", n.name, &i, value, {}, {}, nullptr});
        return {r.alias.policy.denied_write == DeniedAccessAction::Ignore
                    ? RegMemTxResult::Ignored
                    : RegMemTxResult::AccessError};
    }
    if (!n.custom_behavior && n.builtin == Access::Ro) {
        if (auto error = validate_access(r))
            return {request_error(i.kind, address, value, size, error)};
        access_log(r, i.raw_data, "ignored-read-only");
        return {RegMemTxResult::Ignored};
    }
    if (n.transaction_policy.write != SplitWriteMode::Independent)
        return write_transaction(r, value);
    if (n.is_wide())
        return write_wide(r, value);
    if (auto error = prepare(r))
        return {*error};
    if (!pre(r))
        return {RegMemTxResult::Ignored};
    auto index = r.entry.linear;
    RegData old{};
    if (auto error = detail::invoke_access_user([&] {
            old = n.read_scalar(index);
            const auto mask = i.bus_mask & n.writable_mask;
            const auto result = n.apply_write(old, (old & ~i.bus_mask) | i.bus_data, mask);
            n.write_scalar(index, ((old & ~mask) | (result & mask)) & n.value_mask());
            i.stored_before = old;
            i.stored_after = n.read_scalar(index);
        }))
        return {request_error(i.kind, address, value, size, error)};
    access_log(r, i.stored_after);
    const auto* fn = n.write_callback.get();
    if (fn)
        try {
            (*fn)(old, i);
        } catch (...) {
            log_error("on_write", n.name, &i);
        }
    return {};
}

RegMmioReadResult RegisterMap::try_mmio_read_sized(std::uint64_t address, unsigned size) {
    const auto invalid = RegisterAccessWidthPolicy::size_bit(size)
                             ? INVALID_READ_VALUE & detail::low_mask(size * 8)
                             : 0;
    const AliasEntry* selected = nullptr;
    if (auto fast = try_fast_mmio<false>(address, 0, size, selected))
        return *fast;
    if (auto error = resolve(address, size, RegTransactionKind::Read, 0, selected))
        return {invalid, request_error(RegTransactionKind::Read, address, 0, size, error)};
    auto& r = access_scratch_->resolution;
    auto& n = *r.entry.node;
    auto& i = r.info;
    if (!r.alias.policy.allow_read) {
        emit_log({HLOG_LEVEL_WARN, "alias read denied", n.name, &i, 0, {}, {}, nullptr});
        return {invalid,
                r.alias.policy.denied_read == DeniedAccessAction::Ignore
                    ? RegMemTxResult::Ignored
                    : RegMemTxResult::AccessError};
    }
    if (n.transaction_policy.read != SplitReadMode::Independent)
        return read_transaction(r);
    if (n.is_wide())
        return read_wide(r);
    if (auto error = prepare(r))
        return {invalid, *error};
    if (!pre(r))
        return {REG_READ_CALLBACK_ERROR_MAGIC & detail::low_mask(size * 8), RegMemTxResult::Ok};
    auto index = r.entry.linear;
    auto shift = i.internal_byte_offset * 8;
    RegData returned{};
    if (auto error = detail::invoke_access_user([&] {
            auto before = n.read_scalar(index), after = before;
            returned = n.apply_read(after, i.bus_mask) & n.value_mask();
            if (!n.scalar_data || n.custom_behavior || after != before)
                n.write_scalar(index, after & n.value_mask());
            i.stored_before = before;
            i.stored_after = n.scalar_data ? (after & n.value_mask()) : n.read_scalar(index);
        }))
        return {invalid, request_error(i.kind, address, 0, size, error)};
    const auto* fn = n.read_callback.get();
    bool source_ok = true;
    if (fn)
        try {
            returned = (*fn)(returned, i) & n.value_mask();
        } catch (...) {
            log_error("on_read", n.name, &i);
            source_ok = false;
            returned = REG_READ_CALLBACK_ERROR_MAGIC & n.value_mask();
        }
    auto lane = (returned >> shift) & detail::low_mask(size * 8);
    access_log(r, lane);
    if (n.read_complete_callback)
        complete_read_event(r, WideRegData(returned), source_ok);
    return {lane};
}

RegData RegisterMap::mmio_read_sized(std::uint64_t a, unsigned s) {
    return try_mmio_read_sized(a, s).value;
}

RegData RegisterMap::mmio_read(std::uint64_t a) {
    return mmio_read_sized(a, 4);
}

std::uint32_t RegisterMap::qemu_mmio_write_sized(std::uint64_t a, RegData v, unsigned s) noexcept {
    try {
        return try_mmio_write_sized(a, v, s).qemu_bits();
    } catch (...) {
        return 1;
    }
}

std::uint32_t
RegisterMap::qemu_mmio_read_sized(std::uint64_t a, RegData* data, unsigned s) noexcept {
    if (!data)
        return 1;
    try {
        auto r = try_mmio_read_sized(a, s);
        *data = r.value;
        return r.qemu_bits();
    } catch (...) {
        *data = 0;
        return 1;
    }
}

} // namespace reg
