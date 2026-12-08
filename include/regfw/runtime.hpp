#pragma once
#include "behaviors.hpp"
#include "storage.hpp"
#include "entity.hpp"
#include "detail/static_plan.hpp"
#include "detail/access_frames.hpp"
#include <hlog.h>
#include <cassert>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <new>
#include <type_traits>
#include <utility>

namespace hlog {
class Logger;
}

namespace reg {
class RegisterMap;
namespace detail {
class ViewCompiler;
struct WindowTarget;
class FormulaInstaller;
class FormulaDecoder;
} // namespace detail
class Groups;
class RegScope;
class Bundle;
template <class T, std::size_t Rank, bool ValueAccess>
class RegView;
namespace detail {
struct Access;
void* checked_value_pointer(
    EntityState* node, std::size_t index, const void* token, std::size_t rank, bool empty = false);
} // namespace detail
namespace detail {
// Non-owning selection. The device keeps its bank alive for every view use.
class HandleState {
  protected:
    EntityState* node_{};
    std::size_t index_{};
    std::size_t count_{};
    std::weak_ptr<void> weak_lifetime() const;
    HandleState(const HandleState& parent, std::size_t index, std::size_t count, TrustedAccessTag)
        : node_(parent.node_), index_(index), count_(count) {
    }
    [[noreturn]] static void unbound_handle();
    [[noreturn]] static void element_out_of_range();
    void check() const {
        if (!node_)
            unbound_handle();
    }
    EntityState* checked_node() const;
    std::size_t checked_element(std::size_t index) const {
        check();
        if (index >= count_)
            element_out_of_range();
        return index_ + index;
    }
    std::size_t checked_element(RegElementIndex index) const;
    std::size_t element_index(std::span<const std::size_t> coordinates) const;
    void ensure_source_available() const;
    void ensure_event_available(EventKind kind) const;
    void set_source(std::shared_ptr<const ScalarReadSource> callback) const;
    void set_source(std::shared_ptr<const WideReadSource> callback) const;
    void set_event(EventKind kind, std::shared_ptr<const EventCallback> callback) const;

  public:
    HandleState();
    HandleState(EntityState* node, std::size_t index, std::size_t count = std::dynamic_extent);
    HandleState(const HandleState&) = default;
    HandleState(HandleState&&) noexcept = default;
    HandleState& operator=(const HandleState&) = default;
    HandleState& operator=(HandleState&&) noexcept = default;
    ~HandleState() = default;
    bool is_alive() const noexcept;
    std::size_t size() const;
    bool empty() const {
        return size() == 0;
    }
    const RegEntity& entity() const;
    std::uint64_t address() const;
    std::uint64_t address_span_bytes() const;
    void reset() const;
    std::string diagnostic_name() const;
    RegisterMetadata metadata() const;
    bool has_on_write() const;
    bool has_on_read() const;
    bool has_on_read_complete() const;
};
} // namespace detail
template <class T, std::size_t Rank = 1, bool ValueAccess = true>
class RegView final
    : public std::conditional_t<ValueAccess, detail::DirectValueMembers<T>, detail::ArrayRoot>,
      public detail::HandleState {
    using Members =
        std::conditional_t<ValueAccess, detail::DirectValueMembers<T>, detail::ArrayRoot>;
    template <class, std::size_t, bool>
    friend class RegView;

    static_assert(Rank >= 1 && Rank <= MAX_REG_DIMS, "register rank must be 1..MAX_REG_DIMS");
    friend struct detail::Access;
    friend class RegisterMap;
    friend class RegScope;
    T* value_{};
    using DataType = std::conditional_t<detail::wide_value_v<T>, WideRegData, RegData>;
    using InfoType = std::conditional_t<detail::wide_value_v<T>,
                                        WideTypedRegAccessInfo<Rank>,
                                        TypedRegAccessInfo<Rank>>;
    template <class F>
    static decltype(auto) invoke_user(F& callback, T value, const InfoType& info) {
        if constexpr (std::is_invocable_v<F&, T, const InfoType&>)
            return detail::invoke(callback, value, info);
        else if constexpr (std::is_invocable_v<F&, const InfoType&>)
            return detail::invoke(callback, info);
        else if constexpr (std::is_invocable_v<F&>)
            return detail::invoke(callback);
        else
            static_assert(sizeof(F) == 0, "callback must accept (value,info), (info), or ()");
    }

    template <class R>
    using OptionalResult = detail::OptionalResult<R>;
    template <class F, class... A>
    static DataType read_result(DataType original, F& call, A&&... args) {
        return detail::invoke_read_result(original, call, std::forward<A>(args)...);
    }
    template <bool Trusted, class F>
    static DataType source_call(F& f, DataType value, const RegAccessInfo& info) {
        if constexpr (detail::CommonInfoCallable<F>::value)
            return read_result(value, f, info);
        else if constexpr (std::is_invocable_v<F&, T, const InfoType&>) {
            if constexpr (Trusted)
                return read_result(value,
                                   f,
                                   detail::value_from_data<T>(value),
                                   InfoType(info, detail::TrustedAccessTag{}));
            else
                return read_result(value, f, detail::value_from_data<T>(value), InfoType(info));
        } else if constexpr (std::is_invocable_v<F&, const InfoType&>) {
            if constexpr (Trusted)
                return read_result(value, f, InfoType(info, detail::TrustedAccessTag{}));
            else
                return read_result(value, f, InfoType(info));
        } else if constexpr (std::is_invocable_v<F&>)
            return read_result(value, f);
        else
            static_assert(sizeof(F) == 0, "callback must accept (value,info), (info), or ()");
    }
    template <class F>
    static auto source_adapter(F f) {
        if constexpr (detail::wide_value_v<T>) {
            using Fn = detail::WideReadSource;
            return std::make_shared<const Fn>(
                [f = std::move(f)](DataType value, const RegAccessInfo& info) mutable {
                    return source_call<false>(f, value, info);
                });
        } else if constexpr (!detail::CommonInfoCallable<F>::value &&
                             !std::is_invocable_v<F&, T, const InfoType&> &&
                             !std::is_invocable_v<F&, const InfoType&> && std::is_invocable_v<F&>) {
            return detail::bind_callback<detail::ScalarReadSource>(
                std::move(f),
                &detail::invoke_empty_source<F>,
                &detail::invoke_empty_source_frame<F>);
        } else {
            return detail::bind_callback<detail::ScalarReadSource>(
                std::move(f),
                [](void* target, RegData value, const RegAccessInfo& info) {
                    return source_call<false>(*static_cast<F*>(target), value, info);
                },
                [](void* target, RegData value, const detail::ScalarAccessFrame& frame) {
                    return frame.with_info([&](const RegAccessInfo& i) {
                        return source_call<true>(*static_cast<F*>(target), value, i);
                    });
                });
        }
    }
    template <class F>
    static std::shared_ptr<const detail::EventCallback> event_adapter(F f) {
        detail::EventCallback::Invoke invoke{};
        detail::EventCallback::FrameInvoke frame{};
        if constexpr (detail::CommonInfoCallable<F>::value) {
            invoke = &detail::invoke_common_event<F>;
            if constexpr (!detail::wide_value_v<T>)
                frame = &detail::invoke_common_frame_event<F>;
        } else if constexpr (std::is_invocable_v<F&, T, const InfoType&>) {
            invoke = &detail::invoke_value_event<T, InfoType, F>;
            if constexpr (!detail::wide_value_v<T>)
                frame = &detail::invoke_value_frame_event<T, InfoType, F>;
        } else if constexpr (std::is_invocable_v<F&, const InfoType&>) {
            invoke = &detail::invoke_info_event<InfoType, F>;
            if constexpr (!detail::wide_value_v<T>)
                frame = &detail::invoke_info_frame_event<InfoType, F>;
        } else if constexpr (std::is_invocable_v<F&>) {
            invoke = &detail::invoke_empty_event<F>;
            if constexpr (!detail::wide_value_v<T>)
                frame = &detail::invoke_empty_frame_event<F>;
        } else {
            static_assert(sizeof(F) == 0, "callback must accept (value,info), (info), or ()");
        }
        return detail::bind_callback<detail::EventCallback>(std::move(f), invoke, frame);
    }

  public:
    using Value = T;
    using Data = DataType;
    using Raw = detail::raw_type_t<T>;

    using AccessInfo = InfoType;
    static constexpr std::size_t rank = Rank;
    RegView()
        requires(!ValueAccess || detail::direct_member_mask<T> == 0)
    = default;
    REGFW_DETAIL_ALWAYS_INLINE RegView(const RegView&) = default;
    REGFW_DETAIL_ALWAYS_INLINE RegView(RegView&&) noexcept = default;
    REGFW_DETAIL_ALWAYS_INLINE ~RegView() = default;
    RegView& operator=(const RegView& other) noexcept {
        if (this != &other) {
            if constexpr (!ValueAccess || detail::direct_member_mask<T> == 0) {
                detail::HandleState::operator=(other);
                value_ = other.value_;
            } else {
                std::destroy_at(this);
                return *std::construct_at(this, other);
            }
        }
        return *this;
    }
    RegView& operator=(RegView&& other) noexcept {
        if (this != &other) {
            if constexpr (!ValueAccess || detail::direct_member_mask<T> == 0) {
                detail::HandleState::operator=(std::move(other));
                value_ = other.value_;
            } else {
                std::destroy_at(this);
                return *std::construct_at(this, std::move(other));
            }
        }
        return *this;
    }
    RegView& operator=(T value)
        requires(ValueAccess)
    {
        ref() = value;
        return *this;
    }
    T& ref() const
        requires(ValueAccess)
    {
        check();
        return *value_;
    }
    operator T&() const
        requires(ValueAccess)
    {
        return ref();
    }
    T* operator->() const
        requires(ValueAccess)
    {
        return &ref();
    }
    T& operator*() const
        requires(ValueAccess)
    {
        return ref();
    }

  private:
    REGFW_DETAIL_ALWAYS_INLINE
    RegView(detail::EntityState* node, std::size_t index, std::size_t count = std::dynamic_extent)
        : RegView(
              node,
              index,
              count,
              static_cast<T*>(detail::checked_value_pointer(
                  node, index, &detail::value_type_token<T>, Rank, !ValueAccess && count == 0))) {
    }
    RegView(detail::EntityState* node, std::size_t index, std::size_t count, T* value)
        : Members(value), detail::HandleState(node, index, count), value_(value) {
    }
    RegView(const detail::HandleState& parent, std::size_t index, T* value, std::size_t count)
        : Members(value), detail::HandleState(parent, index, count, detail::TrustedAccessTag{}),
          value_(value) {
    }
    auto element_view(std::size_t index) const {
        return RegView<T, Rank, true>(*this, index, value_ + (index - index_), 1);
    }
    detail::EntityState* node() const {
        check();
        return node_;
    }

  public:
    auto at_element(std::size_t i) const {
        return element_view(checked_element(i));
    }
    auto at_element(TypedRegElementIndex<Rank> i) const {
        return element_view(checked_element(i.raw()));
    }
    template <class... I>
    auto at(I... indices) const
        requires((std::integral<I> && ...) && (sizeof...(I) == Rank))
    {
        std::array<std::size_t, sizeof...(I)> coordinates{static_cast<std::size_t>(indices)...};
        if constexpr (Rank == 1)
            return element_view(checked_element(coordinates[0]));
        else
            return element_view(element_index(coordinates));
    }
    auto subspan(std::size_t offset, std::size_t count = std::dynamic_extent) const
        requires(Rank == 1)
    {
        if (!node_) {
            if (offset || (count != 0 && count != std::dynamic_extent))
                throw Error("register subspan out of range", ErrorKind::Access);
            return RegView<T, 1, false>{};
        }
        check();
        if (offset > count_ || (count != std::dynamic_extent && count > count_ - offset))
            throw Error("register subspan out of range", ErrorKind::Access);
        const auto extent = count == std::dynamic_extent ? count_ - offset : count;
        return RegView<T, 1, false>(
            *this, index_ + offset, extent ? value_ + offset : nullptr, extent);
    }
    T* data() const {
        if (!node_)
            return nullptr;
        check();
        return count_ ? value_ : nullptr;
    }
    std::size_t size_bytes() const {
        return size() * sizeof(T);
    }
    // Callbacks/reset belong to RegEntity, including through a sliced view.

    static constexpr unsigned width_bits() {
        return detail::value_bits<T>;
    }


    template <class F>
    REGFW_DETAIL_INIT_CTOR const RegView& on_read(F f) const {
        ensure_source_available();
        set_source(source_adapter(std::move(f)));
        return *this;
    }
    template <class F>
    REGFW_DETAIL_INIT_CTOR const RegView& on_read_complete(F f) const {
        ensure_event_available(detail::EventKind::ReadComplete);
        if constexpr (detail::CommonInfoCallable<F>::value)
            static_assert(std::is_void_v<typename detail::CommonInfoCallable<F>::Result>,
                          "on_read_complete must return void; use on_read to return data");
        else
            static_assert(
                std::is_void_v<decltype(invoke_user(
                    std::declval<F&>(), std::declval<T>(), std::declval<const InfoType&>()))>,
                "on_read_complete must return void; use on_read to return data");
        set_event(detail::EventKind::ReadComplete, event_adapter(std::move(f)));
        return *this;
    }
    template <class F>
    REGFW_DETAIL_INIT_CTOR const RegView& on_write(F f) const {
        ensure_event_available(detail::EventKind::Write);
        set_event(detail::EventKind::Write, event_adapter(std::move(f)));
        return *this;
    }
};
namespace detail {
struct Access {
    template <class T, std::size_t R, bool V>
    static EntityState* node(const RegView<T, R, V>& handle) {
        return handle.node();
    }
    template <class T, std::size_t R, bool V>
    static std::weak_ptr<void> lifetime(const RegView<T, R, V>& handle) {
        return handle.weak_lifetime();
    }
    static std::size_t storage_bytes(const EntityState* node);
    static WideRegData read_wide(const EntityState* node, std::size_t index);
    static const RegisterMap* owner(const EntityState* node);
    static const RegisterMap* owner(const Bundle& bundle);
    static std::weak_ptr<void> lifetime(const Bundle& bundle);
    static WindowTarget window_target(const Bundle& bundle);
    static std::span<EntityState* const> entity_nodes(const Bundle& bundle);
    template <class T, std::size_t R, bool V>
    static std::size_t first(const RegView<T, R, V>& handle) {
        return handle.index_;
    }
    template <class T, std::size_t R, bool V>
    static const RegisterMap* owner(const RegView<T, R, V>& handle) {
        return owner(node(handle));
    }
    template <class T, std::size_t R, bool V>
    static std::size_t storage_bytes(const RegView<T, R, V>& handle) {
        return storage_bytes(node(handle));
    }
};
} // namespace detail
template <class Handle>
using access_info_t = typename std::remove_cvref_t<Handle>::AccessInfo;

namespace detail {
struct IdentityWindow;
struct LayoutScope;
// Initialization-only diagnostics; never consulted by MMIO dispatch.
struct CallbackDescription {
    std::string name;
    std::string_view type;
    std::source_location location;
};
template <class F>
constexpr std::string_view callback_type_name() {
#if defined(__clang__) || defined(__GNUC__)
    return __PRETTY_FUNCTION__;
#elif defined(_MSC_VER)
    return __FUNCSIG__;
#else
    return "callable";
#endif
}
template <class F>
CallbackDescription callback_description(std::string_view name, std::source_location at) {
    return {std::string(name), callback_type_name<F>(), at};
}
bool overlaps(std::uint64_t a, std::uint64_t n, std::uint64_t b, std::uint64_t m);
std::string join_name(std::string_view prefix, std::string_view name);
} // namespace detail
namespace detail {
inline constexpr IndexFailure missing_resolved_identity{ErrorKind::Device, "no resolved identity"};
template <class V, class R>
CheckedIndex checked_access_result(R result) {
    if constexpr (std::signed_integral<R>) {
        static constexpr IndexFailure negative{ErrorKind::Access, "negative mapped element"};
        if (result < 0)
            return CheckedIndex::failure(negative);
    }
    if constexpr (std::integral<V>) {
        static constexpr IndexFailure overflow{ErrorKind::Access,
                                               "mapped value exceeds declared field type"};
        if (detail::to_bits(result) > std::numeric_limits<V>::max())
            return CheckedIndex::failure(overflow);
    }
    return {detail::to_bits(detail::value_from_data<V>(detail::to_bits(result)))};
}
template <class F>
AccessFailure invoke_index_resolver(F&& fn, RegData& value) {
    CheckedIndex result;
    if (auto error = invoke_access_user([&] {
            result = fn();
        }))
        return error;
    if (result.error)
        return {result.error->kind, result.error->message};
    value = result.value;
    return {};
}
} // namespace detail
namespace detail {
struct ViewPreAccessChain;
struct PreAccessSlot {
    using Function = EventCallback;
    std::string name;
    std::shared_ptr<const Function> callback;
    CallbackDescription description;
    bool deferred{}, required{};
};
struct AccessResolverSlot {
    class Function final : public CallbackStorage {
        using Full = CheckedIndex (*)(void*, const RegAccessInfo&);
        using Frame = CheckedIndex (*)(void*, const ScalarAccessFrame&);
        using Coordinates = CheckedIndex (*)(void*, std::uint32_t, RegData);
        Full full_{};
        Frame frame_{};
        Coordinates coordinates_{};

      public:
        Function(std::size_t bytes, std::size_t alignment, Full full, Frame frame)
            : CallbackStorage(bytes, alignment), full_(full), frame_(frame) {
        }
        Function(std::size_t bytes, std::size_t alignment, Coordinates coordinates)
            : CallbackStorage(bytes, alignment), coordinates_(coordinates) {
        }
        bool coordinate_only() const noexcept {
            return coordinates_ != nullptr;
        }
        CheckedIndex from_coordinates(std::uint32_t vf, RegData logical) const {
            return coordinates_(target(), vf, logical);
        }
        CheckedIndex from_frame(const ScalarAccessFrame& frame) const {
            return frame_(target(), frame);
        }
        CheckedIndex operator()(const RegAccessInfo& i, RegData logical) const {
            if (full_)
                return full_(target(), i);
            return from_coordinates(i.resolved_identity.value_or(i.source_instance.value_or(0)),
                                    logical);
        }
    };
    std::string name;
    std::shared_ptr<const Function> callback;
    CallbackDescription description;
    bool deferred{};
    bool required{};
    AccessFailure resolve(const RegAccessInfo& info, RegData logical, RegData& out) const {
        const auto* fn = callback.get();
        if (!fn)
            return {ErrorKind::Device, "access resolver is not bound: ", name};
        return invoke_index_resolver(
            [&] {
                return (*fn)(info, logical);
            },
            out);
    }
};
} // namespace detail
class RegisterMap {
    friend class Groups;
    friend class RegScope;
    template <class>
    friend class RegisterBank;
    friend struct detail::EntityState;
    friend class detail::ViewCompiler;

    friend class detail::FormulaInstaller;
    friend class detail::FormulaDecoder;

    using Node = detail::EntityState;
    struct Entry;
    struct AliasEntry;
    struct Resolution;
    struct AccessScratch;
    std::unique_ptr<AccessScratch> access_scratch_;
    std::uint64_t size_{};

    // Formula address decoding backend, the only view dispatcher since
    // the per-word tables were removed. Installed by install_formula_layout
    // and the dynamic AddressSpace compiler alike.
    std::unique_ptr<detail::FormulaDecoder> formula_;
    std::vector<LayoutWarning> mapping_warnings_;
    std::vector<std::unique_ptr<std::string>> compiled_names_;
    std::vector<std::unique_ptr<detail::ViewPreAccessChain>> view_pre_access_chains_;
    std::vector<std::unique_ptr<RegEntity>> entities_;
    std::vector<Node*> nodes_;
    std::vector<std::unique_ptr<detail::RegViewLayout>> primary_views_;
    std::vector<detail::IdentityWindow> identities_;
    std::vector<detail::LayoutScope> layout_scopes_;
    std::shared_ptr<void> life_;
    HLogLogger* logger_{};
    bool log_enabled(HLogLevel level) const noexcept;
    void emit_log(const detail::LogRecord& record) const noexcept;
    bool finalized_{};
    static std::uint64_t checked_map_size(std::uint64_t size);
    void require_initialized() const;
    using IdentityFn = detail::Fn<detail::CheckedIndex(const IdentityResolveRequest&)>;
    using PreFn = detail::PreAccessSlot::Function;
    std::shared_ptr<const IdentityFn> identity_resolver_;
    detail::CallbackDescription identity_description_;
    bool identity_deferred_{};
    IdentityRejectionPolicy identity_rejection_policy_ = IdentityRejectionPolicy::AccessError;
    std::shared_ptr<const PreFn> pre_access_;
    // Slots are sparse, but resolver lookup is outside the ordinary MMIO path.
    struct ResolverRegistry;
    std::unique_ptr<ResolverRegistry> access_resolvers_;
    void bind_identity_resolver(std::shared_ptr<const IdentityFn> callback,
                                detail::CallbackDescription description);
    void bind_identity_window(detail::IdentityWindow& window,
                              const void* key,
                              std::string_view name);
    void bind_window_resolver(const void* key,
                              std::string_view name,
                              std::shared_ptr<const IdentityFn> callback,
                              detail::CallbackDescription description);
    void clear_window_resolver(const void* key);
    bool has_window_resolver(const void* key) const;
    void defer_window_resolver(const void* key, std::string_view name);
    void bind_access_resolver(const void* key,
                              std::string_view name,
                              std::shared_ptr<const detail::AccessResolverSlot::Function> callback,
                              detail::CallbackDescription description);
    std::size_t register_layout_scope(std::uint64_t base,
                                      std::uint64_t size,
                                      std::string name,
                                      ResetScope reset,
                                      std::optional<std::uint32_t> instance,
                                      std::size_t parent,
                                      std::uint64_t repeat_count,
                                      std::uint64_t repeat_stride,
                                      std::uint64_t repeat_index);
    void emit_layout() const noexcept;
    void emit_resolver_update(std::string_view key,
                              const detail::CallbackDescription& description,
                              bool bound) const noexcept;
    void bind_pre_access(std::shared_ptr<const PreFn> callback);
    std::shared_ptr<detail::PreAccessSlot> view_pre_access_slot(const void* key,
                                                                std::string_view name);
    void bind_view_pre_access(const void* key,
                              std::string_view name,
                              std::shared_ptr<const PreFn> callback,
                              detail::CallbackDescription description);
    void clear_view_pre_access(const void* key);
    bool has_view_pre_access(const void* key) const;
    void defer_view_pre_access(const void* key, std::string_view name);
    std::shared_ptr<detail::AccessResolverSlot> access_resolver_slot(const void* id,
                                                                     std::string_view name);
    void clear_access_resolver(const void* id);
    bool has_access_resolver(const void* id) const;
    void mutable_layout() const;
    void mutable_bindings() const;
    void region_check(std::uint64_t base, std::uint64_t n) const;
    AliasEntry resolve_static(std::uint64_t address, unsigned size) const;
    enum class IdentityCheck : std::uint8_t { Ok, Unbound, InvalidId, OutOfRange };
    inline IdentityCheck resolve_identity(const detail::IdentityWindow& window,
                                          const IdentityResolveRequest& request,
                                          AccessIdentity& identity) const;
    static detail::AccessFailure identity_failure(IdentityCheck status, std::source_location at);
    detail::AccessFailure
    resolve_identity_checked(const detail::IdentityWindow& window,
                             const IdentityResolveRequest& request,
                             AccessIdentity& identity,
                             std::source_location at = std::source_location::current()) const;
    void install_default_layout();
    detail::AccessFailure resolve(std::uint64_t address,
                                  unsigned size,
                                  RegTransactionKind kind,
                                  RegData value,
                                  const AliasEntry* selected = nullptr);
    detail::AccessFailure resolve_plan(std::uint64_t address,
                                       unsigned size,
                                       RegTransactionKind kind,
                                       RegData value,
                                       const AliasEntry& selected);
    template <bool Writing>
    std::optional<RegMmioReadResult>
    try_fast_mmio(std::uint64_t address, RegData value, unsigned size, const AliasEntry*& selected);
    RegMmioWriteResult write_mmio_fallback(std::uint64_t address,
                                           RegData value,
                                           unsigned size,
                                           const AliasEntry* selected);
    template <bool Writing>
    std::optional<RegMmioReadResult> fast_scalar(std::uint64_t address,
                                                 RegData value,
                                                 Node& node,
                                                 std::uint32_t linear,
                                                 const detail::ScalarAccessSite& site,
                                                 const detail::RegViewLayout* layout,
                                                 std::uint64_t target);
    template <bool Writing, class Log>
    RegMmioReadResult
    execute_scalar(Node& node, std::byte* data, detail::ScalarAccessFrame& frame, Log&& log);
    template <bool Writing, class Selection>
    RegMmioReadResult mapped_scalar(std::uint64_t address, RegData value, const Selection& source);
    detail::AccessFailure validate_access(const Resolution& r) const;
    detail::AccessFailure derive(Resolution& r);
    std::optional<RegMemTxResult> prepare(Resolution& r);
    bool pre(Resolution& r);
    template <class Context>
    bool pre(const Node& node, const detail::ViewPreAccessChain* chain, const Context& context);
    HLogLevel access_log_level(const Node&) const noexcept;
    void
    access_log(const Resolution& r, RegData value, std::string_view action = {}) const noexcept;
    void log_frame(HLogLevel level,
                   std::string_view phase,
                   std::string_view name,
                   const detail::ScalarAccessFrame& frame,
                   RegData value) const noexcept;
    void log_error(std::string_view phase,
                   std::string_view name,
                   const detail::ScalarAccessFrame& frame,
                   const detail::AccessFailure* failure = nullptr) const noexcept;
    void log_error(std::string_view phase,
                   std::string_view name,
                   const RegAccessInfo* info = nullptr,
                   const detail::AccessFailure* failure = nullptr) const noexcept;
    void log_index_failure(std::string_view name,
                           const detail::ScalarAccessFrame& frame,
                           const char* message,
                           std::string_view subject,
                           std::source_location at) const noexcept;
    RegMemTxResult request_error(RegTransactionKind kind,
                                 std::uint64_t address,
                                 RegData value,
                                 unsigned size,
                                 const detail::AccessFailure& failure) const noexcept;
    template <class MakeError>
    RegMmioReadResult scalar_request_failure(RegTransactionKind kind,
                                             std::uint64_t address,
                                             RegData value,
                                             MakeError make_error) const noexcept;
    void validate_resolver_bindings() const;
    void warn_truncated_write(std::uint64_t address, RegData value, unsigned size) const noexcept;
    void complete_read_event(Resolution& r, WideRegData value, bool source_ok = true);
    detail::AccessFailure refresh_wide(Resolution& r, WideAccessValues& values);
    RegMmioWriteResult write_wide(Resolution& r, RegData request_value);
    RegMmioReadResult read_wide(Resolution& r);
    WideRegData read_storage(const Node& n, std::size_t index) const;
    void write_storage(Node& n, std::size_t index, WideRegData value);
    detail::AccessFailure transaction_values(Resolution& r, WideAccessValues& values);
    RegMmioWriteResult write_transaction(Resolution& r, RegData request_value);
    RegMmioReadResult read_transaction(Resolution& r);

  public:
    std::string name_prefix;
    RegisterMap() noexcept;
    explicit RegisterMap(std::uint64_t size, std::string name = {}, HLogLogger* logger = nullptr);
    template <class L>
        requires std::is_same_v<L, hlog::Logger>
    RegisterMap(std::uint64_t size, std::string name, const L& logger)
        : RegisterMap(size, std::move(name), logger.raw_handle()) {
    }
    // Initialize an empty map once. Failure leaves it empty and retryable.
    void init(std::uint64_t size, std::string name = {}, HLogLogger* logger = nullptr);
    template <class L>
        requires std::is_same_v<L, hlog::Logger>
    void init(std::uint64_t size, std::string name, const L& logger) {
        init(size, std::move(name), logger.raw_handle());
    }
    // Keep the native handle, never a copy of its level or a cached filter.
    void set_logger(HLogLogger* logger) noexcept {
        logger_ = logger;
    }
    template <class L>
        requires std::is_same_v<L, hlog::Logger>
    void set_logger(const L& logger) noexcept {
        set_logger(logger.raw_handle());
    }
    explicit operator bool() const noexcept {
        return size_ != 0;
    }
    ~RegisterMap();
    RegisterMap(const RegisterMap&) = delete;
    RegisterMap& operator=(const RegisterMap&) = delete;
    RegisterMap(RegisterMap&&) = delete;
    RegisterMap& operator=(RegisterMap&&) = delete;
    std::uint64_t size_bytes() const;
    std::size_t entity_count() const noexcept {
        return entities_.size();
    }
    std::size_t mapped_view_count() const noexcept;
    bool is_finalized() const;

  private:
    friend class detail::HandleState;
    std::weak_ptr<void> lifetime() const;
    std::unique_ptr<Node> configure_node(std::string name,
                                         const detail::RegisterConfig& spec,
                                         unsigned value_size,
                                         std::optional<std::uint32_t> instance,
                                         std::optional<ResetScope> default_scope);
    REGFW_DETAIL_NOINLINE Node* install_node(std::uint64_t address,
                                             std::unique_ptr<Node> n,
                                             std::span<const std::uint64_t> strides,
                                             bool storage_only = false);
    Node* create_node(std::uint64_t address,
                      std::string name,
                      const detail::RegisterConfig& spec,
                      const detail::StorageType& type,
                      const void* token,
                      std::optional<std::uint32_t> instance,
                      std::optional<ResetScope> default_scope = {},
                      bool storage_only = false);
    template <bool Wide, std::size_t R, class B, bool A, bool W>
    REGFW_DETAIL_NOINLINE Node* create_spec(std::uint64_t address,
                                            std::string name,
                                            const RegisterSpec<R, B, A, W>& spec,
                                            const detail::StorageType& type,
                                            const void* token,
                                            std::optional<std::uint32_t> instance) {
        return create_node(
            address, std::move(name), detail::register_config<Wide>(spec), type, token, instance);
    }

  public:
    template <class T, std::size_t R, class B, bool A, bool W>
    REGFW_DETAIL_INIT_CTOR auto create_reg(std::uint64_t address,
                                           std::string name,
                                           const RegisterSpec<R, B, A, W>& spec,
                                           std::optional<std::uint32_t> instance = {}) {
        auto* node = create_spec<detail::wide_value_v<T>>(address,
                                                          std::move(name),
                                                          spec,
                                                          detail::storage_type_for<T>(),
                                                          &detail::value_type_token<T>,
                                                          instance);
        return RegView<T, R, !A>(node, 0);
    }
    template <class T>
    auto create_reg(std::uint64_t address,
                    std::string name,
                    std::source_location location = std::source_location::current()) {
        return create_reg<T>(address, std::move(name), at(0, location));
    }

  public:
    template <class F>
    void set_identity_resolver(F f, std::source_location at = std::source_location::current()) {
        set_identity_resolver(std::string_view{}, std::move(f), at);
    }
    template <class F>
    void set_identity_resolver(std::string_view name,
                               F f,
                               std::source_location at = std::source_location::current()) {
        auto make_callback = [&]() -> IdentityFn {
            if constexpr (std::is_null_pointer_v<F>) {
                return {};
            } else {
                if constexpr (std::is_pointer_v<F>)
                    if (!f)
                        return {};
                return [f = std::move(f)](const IdentityResolveRequest& request) mutable {
                    return detail::checked_access_result<std::uint32_t>(
                        detail::invoke(f, request));
                };
            }
        };
        bind_identity_resolver(std::make_shared<const IdentityFn>(make_callback()),
                               detail::callback_description<F>(name, at));
    }
    template <class Tag, class V, class F>
    void set_identity_resolver(FieldKey<Tag, V> key,
                               F f,
                               std::source_location at = std::source_location::current()) {
        set_identity_resolver(key, std::string_view{}, std::move(f), at);
    }
    template <class Tag, class V, class F>
    void set_identity_resolver(FieldKey<Tag, V> key,
                               std::string_view name,
                               F f,
                               std::source_location at = std::source_location::current()) {
        static_assert(std::same_as<V, std::uint32_t>,
                      "window identity resolver key must have uint32_t value type");
        auto callback = [f = std::move(f)](const IdentityResolveRequest& request) mutable {
            return detail::checked_access_result<std::uint32_t>(detail::invoke(f, request));
        };
        bind_window_resolver(key.id(),
                             key.name,
                             std::make_shared<const IdentityFn>(std::move(callback)),
                             detail::callback_description<F>(name, at));
    }
    template <class Tag, class V>
    void clear_identity_resolver(FieldKey<Tag, V> key) {
        clear_window_resolver(key.id());
    }
    template <class Tag, class V>
    bool has_identity_resolver(FieldKey<Tag, V> key) const {
        return has_window_resolver(key.id());
    }
    template <class Tag, class V>
    void defer_identity_resolver(FieldKey<Tag, V> key) {
        defer_window_resolver(key.id(), key.name);
    }
    void clear_identity_resolver();
    bool has_identity_resolver() const;
    // Explicit opt-in for protocols that treat invalid identities as ignored.
    // An exception from a broken resolver still returns DeviceError.
    void set_identity_rejection_policy(IdentityRejectionPolicy policy) {
        require_initialized();
        identity_rejection_policy_ = policy;
    }
    void defer_identity_resolver() {
        mutable_layout();
        identity_deferred_ = true;
    }
    // Plans retain stable slots; registration is frozen together with the layout.
  private:
    template <class Tag, class V>
    std::shared_ptr<detail::AccessResolverSlot> access_resolver_slot(FieldKey<Tag, V> key) {
        return access_resolver_slot(key.id(), key.name);
    }

  public:
    // The two-argument form receives the resolved identity (or the source
    // instance, defaulting to zero) and this mapping's logical source value.
    template <class Tag, class V, class F>
    void set_access_resolver(FieldKey<Tag, V> key,
                             F f,
                             std::source_location at = std::source_location::current()) {
        set_access_resolver(key, std::string_view{}, std::move(f), at);
    }
    template <class Tag, class V, class F>
    void set_access_resolver(FieldKey<Tag, V> key,
                             std::string_view name,
                             F f,
                             std::source_location at = std::source_location::current()) {
        using Function = detail::AccessResolverSlot::Function;
        std::shared_ptr<const Function> callback;
        if constexpr (std::is_invocable_v<F&, const RegAccessInfo&>) {
            callback = detail::bind_callback<Function>(
                std::move(f),
                [](void* target, const RegAccessInfo& info) {
                    return detail::checked_access_result<V>(
                        detail::invoke(*static_cast<F*>(target), info));
                },
                [](void* target, const detail::ScalarAccessFrame& frame) {
                    return frame.with_mapped_info([&](const RegAccessInfo& i) {
                        return detail::checked_access_result<V>(
                            detail::invoke(*static_cast<F*>(target), i));
                    });
                });
        } else {
            static_assert(std::is_invocable_v<F&, std::uint32_t, RegData>,
                          "index resolver must accept RegAccessInfo or (vf, logical)");
            callback = detail::bind_callback<Function>(
                std::move(f), [](void* target, std::uint32_t vf, RegData logical) {
                    return detail::checked_access_result<V>(
                        detail::invoke(*static_cast<F*>(target), vf, logical));
                });
        }
        bind_access_resolver(
            key.id(), key.name, std::move(callback), detail::callback_description<F>(name, at));
    }
    template <class Tag, class V>
    void clear_access_resolver(FieldKey<Tag, V> key) {
        clear_access_resolver(key.id());
    }
    template <class Tag, class V>
    void defer_access_resolver(FieldKey<Tag, V> key) {
        mutable_layout();
        access_resolver_slot(key)->deferred = true;
    }
    template <class Tag, class V>
    bool has_access_resolver(FieldKey<Tag, V> key) const {
        return has_access_resolver(key.id());
    }
    template <class F>
    void set_pre_access(F f) {
        bind_pre_access(detail::bind_pre_access(std::move(f)));
    }
    template <class Tag, class F>
    void set_pre_access(PreAccessKey<Tag> key,
                        F f,
                        std::source_location at = std::source_location::current()) {
        set_pre_access(key, std::string_view{}, std::move(f), at);
    }
    template <class Tag, class F>
    void set_pre_access(PreAccessKey<Tag> key,
                        std::string_view name,
                        F f,
                        std::source_location at = std::source_location::current()) {
        static_assert(std::same_as<std::invoke_result_t<F&, const RegAccessInfo&>, void>,
                      "pre_access must return void");
        bind_view_pre_access(key.id(),
                             key.name,
                             detail::bind_pre_access(std::move(f)),
                             detail::callback_description<F>(name, at));
    }
    template <class Tag>
    void clear_pre_access(PreAccessKey<Tag> key) {
        clear_view_pre_access(key.id());
    }
    template <class Tag>
    bool has_pre_access(PreAccessKey<Tag> key) const {
        return has_view_pre_access(key.id());
    }
    template <class Tag>
    void defer_pre_access(PreAccessKey<Tag> key) {
        defer_view_pre_access(key.id(), key.name);
    }
    void clear_pre_access();
    bool has_pre_access() const;
    std::uint64_t resolve_address(std::uint64_t address, unsigned size = 1) const;
    std::tuple<std::uint64_t, AccessRoute, std::optional<AccessIdentity>>
    resolve_address_with_identity(std::uint64_t address, unsigned size = 4);
    std::pair<std::uint64_t, AccessRoute> resolve_address_route(std::uint64_t address,
                                                                unsigned size = 1) const;
    void finalize();
    // Summary: bundle roles, array spans, shared storage and symbolic routing.
    // Full also includes static alias, identity, index and callback tables.
    // Repeats expand one representative and retain counts/address strides.
    // Also emitted once at successful finalize through hlog at Debug level.
    // Formatting never invokes user callbacks.
    std::string describe_layout(LayoutDetail detail = LayoutDetail::Summary) const;
    void validate_integrity() const;
    // Inspection never runs identity/index resolvers, behaviors or callbacks.
    // Supply a known identity to inspect that branch without executing it.
    std::string explain_address(std::uint64_t address,
                                unsigned size = 4,
                                RegTransactionKind kind = RegTransactionKind::Read,
                                std::optional<std::uint32_t> resolved_identity = {}) const;
    std::vector<LayoutWarning> layout_warnings() const;
    RegMmioWriteResult try_mmio_write_sized(std::uint64_t address, RegData value, unsigned size);
    RegMmioReadResult try_mmio_read_sized(std::uint64_t address, unsigned size);
    auto mmio_write_sized(std::uint64_t a, RegData v, unsigned s) {
        return try_mmio_write_sized(a, v, s);
    }
    auto mmio_write(std::uint64_t a, RegData v) {
        return try_mmio_write_sized(a, v, 4);
    }
    RegData mmio_read_sized(std::uint64_t a, unsigned s);
    RegData mmio_read(std::uint64_t a);
    std::uint32_t qemu_mmio_write_sized(std::uint64_t a, RegData v, unsigned s) noexcept;
    std::uint32_t qemu_mmio_read_sized(std::uint64_t a, RegData* data, unsigned s) noexcept;
    std::size_t reset();
    std::size_t reset_matching(ResetRequest request);
    void reset_all();

  private:
    std::vector<Node*> snapshot_nodes() const;
    void restore_snapshot_payload(std::span<Node* const> nodes,
                                  std::span<const RegData> data,
                                  std::span<const SnapshotEntityRuntime> runtime);

  public:
    SnapshotSchema snapshot_schema() const;
    static std::uint64_t snapshot_layout_hash(std::span<const SnapshotLayoutDesc> slots);
    auto describe_snapshot_layout() const {
        return snapshot_schema().slots;
    }
    std::size_t total_snapshot_data_count() const;
    std::size_t total_node_data_count() const;
    std::size_t dump_state(std::span<RegData> data) const;
    void restore_state(std::span<const RegData> data);

    VersionedSnapshot dump_state_versioned() const;
    void restore_state_versioned(const VersionedSnapshot& snapshot);
    // Compact archive payload: layout digest, packed values and active transactions.
    std::size_t max_compact_snapshot_words() const;
    std::vector<RegData> dump_state_compact() const;
    void restore_state_compact(std::span<const RegData> payload);
};


} // namespace reg
