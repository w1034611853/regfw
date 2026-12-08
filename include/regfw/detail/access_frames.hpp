#pragma once
// Internal access frames and callback adapter helpers used by RegView/RegisterMap.
#include "../types.hpp"
#include <array>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <string_view>
#include <type_traits>
#include <utility>

namespace reg::detail {
struct ScalarAccessSite {
    std::uint64_t target{};
    AccessRoute route;
    AliasAccessPolicy policy;
    std::optional<std::uint32_t> instance;
    std::string_view view_name;
    bool used{};
};
struct ScalarAccessFrame;
struct MappedIndexSite {
    const void* source{};
    const void* output{};
    std::string_view source_name, output_name;
    unsigned dimension{};
};
struct MappedAccessFrame {
    std::uint64_t source_address{}, target_address{};
    std::string_view view_name;
    const MappedIndexSite* mapping{};
    const AccessIdentity* identity{};
    const RegElementIndex* request{};
    RegData mapped{}, logical{};
    std::uint32_t linear{};
    bool has_mapped{}, index_valid{};
    std::string_view group;
    AccessRoute route;
    AliasAccessPolicy policy;
    std::optional<std::uint32_t> instance;
    bool used{};
    std::array<StoredField, MAX_REG_ACCESS_FIELDS>* index_scratch{};
    std::array<StoredField, MAX_REG_ACCESS_FIELDS>* mapped_scratch{};
    void fill(RegAccessInfo&,
              const ScalarAccessFrame&,
              StoredField* logical = nullptr,
              StoredField* physical = nullptr) const;
};
// Keep cleanup visible to the optimizer so unused info fields can disappear.
// Limit forced inlining to destruction, without flattening device callbacks or
// changing RegAccessInfo's aggregate/copy/move semantics.
struct FrameAccessInfo final : RegAccessInfo {
#if defined(__GNUC__) || defined(__clang__)
    __attribute__((always_inline, flatten))
#endif
    ~FrameAccessInfo() = default;
};
struct ScalarAccessFrame {
    const ScalarAccessSite* site;
    std::uint64_t address;
    RegData raw, before, after;
    RegTransactionKind kind;
    const MappedAccessFrame* mapped{};
    // Scalar plans borrow immutable mount metadata. Only address/index vary.
    const RegElementIndex* prepared_index{};
    std::uint64_t prepared_target{};
    template <class F>
    REGFW_DETAIL_ALWAYS_INLINE decltype(auto) with_mapped_info(F&& callback) const {
        FrameAccessInfo info;
        StoredField logical, physical;
        mapped->fill(info, *this, &logical, &physical);
        return std::forward<F>(callback)(info);
    }
    template <class F>
    REGFW_DETAIL_ALWAYS_INLINE decltype(auto) with_info(F&& callback) const {
        // Separate lifetimes let the compiler discard unused scalar fields.
        if (mapped)
            return with_mapped_info(std::forward<F>(callback));
        FrameAccessInfo info;
        fill_scalar(info);
        return std::forward<F>(callback)(info);
    }
    REGFW_DETAIL_ALWAYS_INLINE void fill(RegAccessInfo& i) const {
        if (mapped)
            mapped->fill(i, *this);
        else
            fill_scalar(i);
    }
    REGFW_DETAIL_ALWAYS_INLINE void fill_scalar(RegAccessInfo& i) const {
        i.kind = kind;
        i.address = address;
        i.alias_resolved_address = i.resolved_address = prepared_target;
        i.size = 4;
        i.register_width_bits = 32;
        i.bus_mask = 0xffffffff;
        i.request_index = i.index = *prepared_index;
        i.raw_data = i.bus_data = raw;
        i.stored_before = before;
        i.stored_after = after;
        i.route = site->route;
        i.alias_access_policy = site->policy;
        i.source_instance = site->instance;
        i.view_path = site->view_name;
        i.is_alias = site->used;
    }
};

REGFW_DETAIL_ALWAYS_INLINE inline void MappedAccessFrame::fill(RegAccessInfo& i,
                                                               const ScalarAccessFrame& f,
                                                               StoredField* logical,
                                                               StoredField* physical) const {
    i.kind = f.kind;
    i.address = f.address;
    i.alias_resolved_address = source_address;
    i.resolved_address = target_address;
    i.size = 4;
    i.internal_byte_offset = 0;
    i.register_width_bits = 32;
    i.wide_values = nullptr;
    i.bus_mask = 0xffffffff;
    i.request_index = *request;
    i.index.linear_value = mapping && has_mapped && index_valid ? linear : request->linear_value;
    i.index.rank_value = request->rank_value;
    [&]<std::size_t... D>(std::index_sequence<D...>) {
        ((i.index.values[D] = mapping && has_mapped && index_valid && mapping->dimension == D
                                  ? static_cast<std::uint32_t>(mapped)
                                  : request->values[D]),
         ...);
    }(std::make_index_sequence<MAX_REG_DIMS>{});
    i.raw_data = i.bus_data = f.raw;
    i.stored_before = f.before;
    i.stored_after = f.after;
    i.route = route;
    i.alias_access_policy = policy;
    i.source_instance = instance;
    i.view_path = view_name;
    i.is_alias = used;
    i.access_group = group;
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
    i.index_fields.entries.owned.reset();
    i.mapped_fields.entries.owned.reset();
    i.index_fields.entries.values = logical ? logical : index_scratch->data();
    i.mapped_fields.entries.values = physical ? physical : mapped_scratch->data();
    i.index_fields.size = i.mapped_fields.size = 0;
    if (mapping) {
        i.index_fields.entries[0] = {
            mapping->source, mapping->source_name, this->logical, mapping->dimension};
        i.index_fields.size = 1;
        if (has_mapped) {
            i.mapped_fields.entries[0] = {
                mapping->output, mapping->output_name, mapped, mapping->dimension};
            i.mapped_fields.size = 1;
        }
    }
}

class EventCallback final : public CallbackStorage {
  public:
    using Invoke = void (*)(void*, const void*, const RegAccessInfo&);
    using FrameInvoke = void (*)(void*, RegData, const ScalarAccessFrame&);

    EventCallback(std::size_t bytes, std::size_t alignment, Invoke invoke, FrameInvoke frame)
        : CallbackStorage(bytes, alignment), invoke_(invoke), frame_invoke_(frame) {
    }
    void from_frame(RegData value, const ScalarAccessFrame& frame) const {
        if (frame_invoke_) {
            frame_invoke_(target(), value, frame);
            return;
        }
        RegAccessInfo i;
        frame.fill(i);
        invoke_(target(), &value, i);
    }
    void operator()(RegData value, const RegAccessInfo& info) const {
        invoke_(target(), &value, info);
    }
    void operator()(const WideRegData& value, const RegAccessInfo& info) const {
        invoke_(target(), &value, info);
    }

  private:
    Invoke invoke_;
    FrameInvoke frame_invoke_;
};
// Inspect only a non-generic callable's exact signature. Probing a generic
// lambda with raw info can make its typed index.get() body ill-formed.
template <class Signature>
struct CommonInfoMethod : std::false_type {};
#define REGFW_DETAIL_COMMON_INFO_METHOD(QUALIFIERS)                                                \
    template <class C, class R>                                                                    \
    struct CommonInfoMethod<R (C::*)(const RegAccessInfo&) QUALIFIERS> : std::true_type {          \
        using Result = R;                                                                          \
    };                                                                                             \
    template <class C, class R>                                                                    \
    struct CommonInfoMethod<R (C::*)(RegAccessInfo) QUALIFIERS> : std::true_type {                 \
        using Result = R;                                                                          \
    }
REGFW_DETAIL_COMMON_INFO_METHOD();
REGFW_DETAIL_COMMON_INFO_METHOD(const);
REGFW_DETAIL_COMMON_INFO_METHOD(noexcept);
REGFW_DETAIL_COMMON_INFO_METHOD(const noexcept);
REGFW_DETAIL_COMMON_INFO_METHOD(&);
REGFW_DETAIL_COMMON_INFO_METHOD(const&);
REGFW_DETAIL_COMMON_INFO_METHOD(& noexcept);
REGFW_DETAIL_COMMON_INFO_METHOD(const& noexcept);
#undef REGFW_DETAIL_COMMON_INFO_METHOD
template <class F, class = void>
struct CommonInfoCallable : std::false_type {};
template <class F>
struct CommonInfoCallable<F, std::void_t<decltype(&F::operator())>>
    : CommonInfoMethod<decltype(&F::operator())> {};
template <class R>
struct CommonInfoCallable<R (*)(const RegAccessInfo&), void> : std::true_type {
    using Result = R;
};
template <class R>
struct CommonInfoCallable<R (*)(RegAccessInfo), void> : std::true_type {
    using Result = R;
};
template <class R>
struct CommonInfoCallable<R (*)(const RegAccessInfo&) noexcept, void> : std::true_type {
    using Result = R;
};
template <class R>
struct CommonInfoCallable<R (*)(RegAccessInfo) noexcept, void> : std::true_type {
    using Result = R;
};
template <class F>
void invoke_common_event(void* target, const void*, const RegAccessInfo& info) {
    (*static_cast<F*>(target))(info);
}
template <class F>
std::shared_ptr<const EventCallback> bind_pre_access(F f) {
    // Full and scalar-frame entry points share one callable, including its
    // mutable state. Materialize only the info fields used by this hook.
    if constexpr (std::is_pointer_v<F> || std::same_as<F, std::nullptr_t>) {
        // Preserve empty/null-target behavior: invocation throws and follows
        // the normal hook-failure path.
        return bind_pre_access(Fn<void(const RegAccessInfo&)>(std::move(f)));
    } else {
        return bind_callback<EventCallback>(
            std::move(f),
            invoke_common_event<F>,
            [](void* target, RegData, const ScalarAccessFrame& frame) {
                frame.with_info([&](const RegAccessInfo& info) {
                    detail::invoke(*static_cast<F*>(target), info);
                });
            });
    }
}
template <class Info, class F>
void invoke_info_event(void* target, const void*, const RegAccessInfo& info) {
    detail::invoke(*static_cast<F*>(target), Info(info));
}
template <class F>
void invoke_empty_event(void* target, const void*, const RegAccessInfo&) {
    detail::invoke(*static_cast<F*>(target));
}
template <class T, class Info, class F>
void invoke_value_event(void* target, const void* value, const RegAccessInfo& info) {
    using Data = std::conditional_t<wide_value_v<T>, WideRegData, RegData>;
    detail::invoke(
        *static_cast<F*>(target), value_from_data<T>(*static_cast<const Data*>(value)), Info(info));
}

struct EntityState;
struct RegViewLayout;
enum class EventKind { ReadComplete, Write };

template <class F>
void invoke_empty_frame_event(void* target, RegData, const ScalarAccessFrame&) {
    detail::invoke(*static_cast<F*>(target));
}
template <class F>
void invoke_common_frame_event(void* target, RegData, const ScalarAccessFrame& frame) {
    frame.with_info([target](const RegAccessInfo& i) {
        (*static_cast<F*>(target))(i);
    });
}
template <class Info, class F>
void invoke_info_frame_event(void* target, RegData, const ScalarAccessFrame& frame) {
    frame.with_info([target](const RegAccessInfo& i) {
        detail::invoke(*static_cast<F*>(target), Info(i, TrustedAccessTag{}));
    });
}
template <class T, class Info, class F>
void invoke_value_frame_event(void* target, RegData value, const ScalarAccessFrame& frame) {
    frame.with_info([target, value](const RegAccessInfo& i) {
        detail::invoke(
            *static_cast<F*>(target), value_from_data<T>(value), Info(i, TrustedAccessTag{}));
    });
}
template <class R>
struct OptionalResult : std::false_type {};
template <class V>
struct OptionalResult<std::optional<V>> : std::true_type {};
template <class DataType, class F, class... A>
DataType invoke_read_result(DataType original, F& call, A&&... args) {
    using R = std::remove_cvref_t<std::invoke_result_t<F&, A...>>;
    if constexpr (std::is_void_v<R> || std::same_as<R, std::nullopt_t>) {
        detail::invoke(call, std::forward<A>(args)...);
        return original;
    } else if constexpr (OptionalResult<R>::value) {
        auto result = detail::invoke(call, std::forward<A>(args)...);
        return result ? DataType(to_bits(*result)) : original;
    } else
        return DataType(to_bits(detail::invoke(call, std::forward<A>(args)...)));
}
template <class F>
RegData invoke_empty_source(void* target, RegData value, const RegAccessInfo&) {
    return invoke_read_result(value, *static_cast<F*>(target));
}
template <class F>
RegData invoke_empty_source_frame(void* target, RegData value, const ScalarAccessFrame&) {
    return invoke_read_result(value, *static_cast<F*>(target));
}

class ScalarReadSource final : public CallbackStorage {
    using Full = RegData (*)(void*, RegData, const RegAccessInfo&);
    using Frame = RegData (*)(void*, RegData, const ScalarAccessFrame&);
    Full full_;
    Frame frame_;

  public:
    ScalarReadSource(std::size_t bytes, std::size_t alignment, Full full, Frame frame)
        : CallbackStorage(bytes, alignment), full_(full), frame_(frame) {
    }
    RegData operator()(RegData value, const RegAccessInfo& info) const {
        return full_(target(), value, info);
    }
    RegData from_frame(RegData value, const ScalarAccessFrame& frame) const {
        return frame_(target(), value, frame);
    }
};
using WideReadSource = Fn<WideRegData(WideRegData, const RegAccessInfo&)>;
} // namespace reg::detail
