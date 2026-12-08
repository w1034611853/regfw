#pragma once
#include "runtime.hpp"
#include "detail/static_metadata.hpp"
#include <utility>
#include <new>
namespace reg {
struct AccessGroupSpec;
template <unsigned I>
struct IndexDimension {
    static constexpr unsigned value = I;
};
template <unsigned I>
inline constexpr IndexDimension<I> index{};
struct IdentityDomainCondition {
    std::uint32_t domain;
    bool operator()(const RegAccessInfo& i) const {
        return i.is_identity_domain(domain);
    }
};
constexpr auto identity_domain(std::uint32_t domain) {
    return IdentityDomainCondition{domain};
}
template <class K>
struct Passthrough {
    K field;
};
template <class K>
constexpr auto passthrough(K field) {
    return Passthrough<K>{field};
}
class Groups {
    struct Plan;
    std::vector<std::shared_ptr<Plan>> plans_;

  public:
    Groups();
    ~Groups();
    Groups(Groups&&) noexcept;
    Groups& operator=(Groups&&) noexcept;
    template <const auto& Spec, unsigned Dimension, class S, class O>
    static consteval detail::StaticIndexRule index_plan(S source, O output, std::string_view name) {
        static_assert(Dimension < Spec.rank, "static index dimension outside register rank");
        static_assert(std::same_as<typename S::Value, std::uint32_t> &&
                          std::same_as<typename O::Value, std::uint32_t>,
                      "static index rule requires uint32 fields");
        std::uint64_t coefficient = 1;
        for (std::size_t k = Dimension + 1; k < Spec.rank; ++k) {
            if (!Spec.dimensions[k] || coefficient > UINT32_MAX / Spec.dimensions[k])
                throw "static index coefficient overflow";
            coefficient *= Spec.dimensions[k];
        }
        if (!Spec.dimensions[Dimension] || Spec.dimensions[Dimension] > UINT32_MAX)
            throw "invalid static index extent";
        return {source.id(),
                output.id(),
                name,
                source.name,
                output.name,
                Dimension,
                Spec.rank,
                static_cast<std::uint32_t>(Spec.dimensions[Dimension]),
                static_cast<std::uint32_t>(coefficient)};
    }
    static void install_index(detail::EntityState* node, detail::StaticIndexRule rule);
    static detail::AccessFailure apply_index(const detail::StaticIndexRule& rule,
                                             const detail::AccessResolverSlot& slot,
                                             RegAccessInfo& info);
    void group(std::string name, const AccessGroupSpec& spec);
    void install();
};
class RegRegion {
    std::uint64_t base_{}, size_{};
    std::string name_;
    std::source_location location_;

  public:
    auto location() const {
        return location_;
    }
    RegRegion() = default;
    RegRegion(std::uint64_t base,
              std::uint64_t size,
              std::string name = {},
              std::source_location at = std::source_location::current())
        : base_(base), size_(size), name_(std::move(name)), location_(at) {
    }
    auto base() const {
        return base_;
    }
    auto size() const {
        return size_;
    }
    const auto& name() const {
        return name_;
    }
    auto end_exclusive() const {
        return base_ + size_;
    }
    auto subregion(std::uint64_t offset,
                   std::uint64_t size,
                   std::string name = {},
                   std::source_location at = std::source_location::current()) const {
        if (!size || offset % 4 || size % 4 || offset > size_ || size > size_ - offset)
            throw Error(
                "subregion outside parent: " + detail::declaration(name, base_ + offset, size, at) +
                    "\nparent: " + detail::declaration(name_, base_, size_, location_),
                ErrorKind::Configuration,
                at);
        return RegRegion(base_ + offset, size, std::move(name), at);
    }
};
namespace detail {
struct ClaimMap;
struct ResetSet {
    std::vector<detail::EntityState*> nodes;
    std::shared_ptr<detail::ResetSet> parent;
    std::weak_ptr<void> lifetime;
    std::size_t layout_scope = ~std::size_t{};
    std::size_t reset() const;
};
} // namespace detail
class RegScope;
template <class B>
B build(RegScope scope);
template <class B, std::size_t N>
class RepeatBundle {
    static_assert(N > 0, "repeat count must be positive");
    using Array = std::array<B, N>;
    B* values_{};
    std::size_t constructed_{};
    friend class RegScope;
    REGFW_DETAIL_NOINLINE void release() noexcept {
        if (values_) {
            std::destroy_n(values_, constructed_);
            std::allocator<B>{}.deallocate(values_, N);
            values_ = nullptr;
            constructed_ = 0;
        }
    }
    B* values() {
        if (!values_)
            throw Error("repeat register bundle has not been initialized",
                        ErrorKind::Configuration);
        return values_;
    }
    const B* values() const {
        if (!values_)
            throw Error("repeat register bundle has not been initialized",
                        ErrorKind::Configuration);
        return values_;
    }
    template <class Make>
    static RepeatBundle generate(Make make) {
        RepeatBundle out;
        out.values_ = std::allocator<B>{}.allocate(N);
        for (std::size_t i = 0; i < N; ++i) {
            // Direct prvalue construction avoids moving a whole B or an
            // expanded array of B objects through intermediate temporaries.
            ::new (static_cast<void*>(out.values_ + i)) B(make(i));
            ++out.constructed_;
        }
        return out;
    }

  public:
    RepeatBundle() noexcept = default;
    explicit RepeatBundle(Array values)
        : RepeatBundle(generate([&](std::size_t i) {
              return std::move(values[i]);
          })) {
    }
    RepeatBundle(const RepeatBundle& other)
        requires(std::is_copy_constructible_v<B>)
    {
        if (other.values_) {
            auto next = generate([&](std::size_t i) {
                return other.values_[i];
            });
            *this = std::move(next);
        }
    }
    RepeatBundle& operator=(const RepeatBundle& other)
        requires(std::is_copy_constructible_v<B>)
    {
        if (this != &other) {
            RepeatBundle next(other);
            *this = std::move(next);
        }
        return *this;
    }
    RepeatBundle(RepeatBundle&& other) noexcept
        : values_(std::exchange(other.values_, nullptr)),
          constructed_(std::exchange(other.constructed_, 0)) {
    }
    RepeatBundle& operator=(RepeatBundle&& other) noexcept {
        if (this != &other) {
            release();
            values_ = std::exchange(other.values_, nullptr);
            constructed_ = std::exchange(other.constructed_, 0);
        }
        return *this;
    }
    ~RepeatBundle() {
        release();
    }
    explicit operator bool() const noexcept {
        return values_ != nullptr;
    }
    B& operator[](std::size_t i) {
        auto p = values();
        if (i >= N)
            throw std::out_of_range("repeat index");
        return p[i];
    }
    const B& operator[](std::size_t i) const {
        auto p = values();
        if (i >= N)
            throw std::out_of_range("repeat index");
        return p[i];
    }
    B* begin() {
        return values();
    }
    B* end() {
        return values() + N;
    }
    const B* begin() const {
        return values();
    }
    const B* end() const {
        return values() + N;
    }
    static constexpr std::size_t size() {
        return N;
    }
    void reset() const {
        for (auto& b : *this)
            b.reset();
    }
};
struct EntitySpec {
    std::optional<ResetScope> scope;
    std::optional<ResetScope::Kind> instance_scope;
    std::source_location location = std::source_location::current();
    constexpr auto reset_scope(ResetScope value) const {
        auto out = *this;
        out.scope = value;
        out.instance_scope.reset();
        return out;
    }
    constexpr auto reset_per_instance(ResetScope::Kind kind) const {
        auto out = *this;
        out.instance_scope = kind;
        out.scope.reset();
        return out;
    }
};
constexpr EntitySpec entity(std::source_location at = std::source_location::current()) {
    return {{}, {}, at};
}
class RegScope {
    friend class Bundle;
    friend struct detail::Access;
    template <class B>
    friend B build(RegScope scope);

  private:
    RegisterMap* map{};
    RegRegion region_;
    std::optional<std::uint32_t> instance;
    ResetScope default_reset_scope;
    std::shared_ptr<detail::ResetSet> reset_set;
    // Validated, non-overlapping intervals; construction must not scan all
    // earlier array elements for every new declaration.
    std::shared_ptr<detail::ClaimMap> claims;
    bool storage_only_{};

  public:
    RegScope(RegisterMap& m,
             std::uint64_t base,
             std::uint64_t size,
             std::string name = {},
             ResetScope rs = {},
             std::optional<std::uint32_t> inst = {},
             std::shared_ptr<detail::ResetSet> parent = {},
             std::uint64_t repeat_count = 1,
             std::uint64_t repeat_stride = 0,
             std::uint64_t repeat_index = 0,
             bool storage_only = false);
    auto region() const {
        return region_;
    }
    auto base() const {
        return region_.base();
    }
    auto size() const {
        return region_.size();
    }
    void set_default_reset_scope(ResetScope scope) {
        default_reset_scope = scope;
    }

  private:
    void check_claim(std::uint64_t offset,
                     std::uint64_t size,
                     std::string_view name,
                     std::source_location at) const;
    void claim(std::uint64_t offset,
               std::uint64_t size,
               std::string name = {},
               std::source_location at = std::source_location::current());
    std::vector<std::uint64_t>
    prepare_reg(std::string_view name, const detail::RegisterConfig& spec, unsigned value_bits);
    void finish_reg(std::string_view name,
                    std::span<const std::uint64_t> addresses,
                    unsigned occupied,
                    detail::EntityState* node);
    detail::EntityState* reg_node(std::string_view name,
                                  const detail::RegisterConfig& spec,
                                  const detail::StorageType& type,
                                  const void* token,
                                  bool dynamic = false);
    template <bool Wide, std::size_t R, class B, bool A, bool W>
    REGFW_DETAIL_NOINLINE detail::EntityState* reg_spec(std::string_view name,
                                                        const RegisterSpec<R, B, A, W>& spec,
                                                        const detail::StorageType& type,
                                                        const void* token,
                                                        bool dynamic = false) {
        return reg_node(name, detail::register_config<Wide>(spec), type, token, dynamic);
    }
    template <class T, std::size_t R, class B, bool A, bool W>
    REGFW_DETAIL_INIT_CTOR auto
    reg(std::string_view name, const RegisterSpec<R, B, A, W>& spec, bool dynamic = false) {
        auto* node = reg_spec<detail::wide_value_v<T>>(
            name, spec, detail::storage_type_for<T>(), &detail::value_type_token<T>, dynamic);
        return RegView<T, R, !A>(node, 0);
    }

    template <class B>
    auto declare_entity(std::string_view name, const EntitySpec& spec) {
        if (spec.instance_scope)
            throw Error("single entity cannot use per-instance reset scope",
                        ErrorKind::Configuration);
        return build<B>(RegScope(*map,
                                 0,
                                 map->size_bytes(),
                                 detail::join_name(region_.name(), name),
                                 spec.scope.value_or(default_reset_scope),
                                 instance,
                                 reset_set,
                                 1,
                                 0,
                                 0,
                                 true));
    }

    template <class B, std::size_t N>
    auto declare_repeat_entity(std::string_view name, const EntitySpec& spec) {
        static_assert(N > 0 && N <= UINT32_MAX, "repeat entity count must be 1..UINT32_MAX");
        return RepeatBundle<B, N>::generate([&](std::size_t i) {
            auto rs = spec.scope.value_or(default_reset_scope);
            if (spec.instance_scope)
                rs = {*spec.instance_scope,
                      *spec.instance_scope == ResetScope::Vf ? static_cast<std::uint32_t>(i) : 0};
            return build<B>(RegScope(*map,
                                     0,
                                     map->size_bytes(),
                                     detail::join_name(region_.name(), name) + "[" +
                                         std::to_string(i) + "]",
                                     rs,
                                     static_cast<std::uint32_t>(i),
                                     reset_set,
                                     N,
                                     0,
                                     i,
                                     true));
        });
    }

  public:
    auto reset() const {
        return reset_set->reset();
    }
};
class Bundle {
    friend struct detail::Access;

  protected:
    RegScope scope_;
    bool storage_only_scope() const noexcept {
        return scope_.storage_only_;
    }
    template <class T, std::size_t R, class B, bool A, bool W>
    REGFW_DETAIL_ALWAYS_INLINE auto declare(std::string_view name,
                                            const RegisterSpec<R, B, A, W>& spec) {
        return scope_.template reg<T>(name, spec);
    }
    template <class T, std::size_t R, class B, bool A, bool W>
    REGFW_DETAIL_ALWAYS_INLINE auto declare_dynamic(std::string_view name,
                                                    const RegisterSpec<R, B, A, W>& spec) {
        return scope_.template reg<T>(name, spec, true);
    }
    template <class B>
    auto declare_entity(std::string_view name, const EntitySpec& spec = {}) {
        return scope_.template declare_entity<B>(name, spec);
    }
    template <class B, std::size_t N>
    auto declare_repeat_entity(std::string_view name, const EntitySpec& spec = {}) {
        return scope_.template declare_repeat_entity<B, N>(name, spec);
    }

  public:
    using RegBundleBase = Bundle;
    static auto _regfw_auto_probe(detail::DeclarationIndex<0>) -> std::true_type;
    explicit Bundle(RegScope scope) : scope_(std::move(scope)) {
    }
    Bundle(Bundle&&) = default;
    Bundle& operator=(Bundle&&) = default;
    Bundle(const Bundle&) = delete;
    Bundle& operator=(const Bundle&) = delete;
    auto reset() const {
        return scope_.reset();
    }
    auto region() const {
        return scope_.region();
    }
    std::vector<RegisterMetadata> metadata() const;
};
class RegEntityBundle : public Bundle {
  public:
    using RegBundleBase = RegEntityBundle;
    explicit RegEntityBundle(RegScope scope) : Bundle(std::move(scope)) {
    }
};
template <class B>
REGFW_DETAIL_NOINLINE B build(RegScope scope) {
    auto* map = scope.map;
    B out(std::move(scope));
    if constexpr (requires(B& b, RegisterMap& m) { b.configure_layout(m); })
        out.configure_layout(*map);
    return out;
}
inline auto scope(RegisterMap& map,
                  std::uint64_t base,
                  std::uint64_t size,
                  std::string name = {},
                  ResetScope reset = {}) {
    return RegScope(map, base, size, std::move(name), reset);
}
namespace detail {
template <class T>
std::size_t schema_member_nodes(const T& member) {
    if constexpr (std::derived_from<T, Bundle>) {
        const auto count = Access::entity_nodes(member).size();
        if constexpr (requires { member._regfw_schema_nodes(); }) {
            if (member._regfw_schema_nodes() != count)
                throw Error("REG_SCHEMA must list every entity member exactly once",
                            ErrorKind::Configuration);
        }
        return count;
    } else if constexpr (requires {
                             member.size();
                             member[0];
                         }) {
        std::size_t total = 0;
        for (std::size_t i = 0; i < member.size(); ++i)
            total += schema_member_nodes(member[i]);
        return total;
    } else {
        return 1;
    }
}
template <class B, class... Members>
std::size_t count_schema_nodes(const B& owner, Members B::*... members) {
    return (std::size_t{0} + ... + schema_member_nodes(owner.*members));
}
} // namespace detail
} // namespace reg

#define REG(NAME, TYPE, ...)                                                                       \
    static inline constexpr auto NAME##_spec = (__VA_ARGS__);                                      \
    ::reg::RegView<TYPE,                                                                           \
                   std::remove_cvref_t<decltype(NAME##_spec)>::rank,                               \
                   !std::remove_cvref_t<decltype(NAME##_spec)>::is_array>                          \
        NAME = this->template declare<TYPE>(#NAME, NAME##_spec)
#define REG_DYNAMIC(NAME, TYPE, ...)                                                               \
    static inline const auto NAME##_spec = (__VA_ARGS__);                                          \
    ::reg::RegView<TYPE,                                                                           \
                   std::remove_cvref_t<decltype(NAME##_spec)>::rank,                               \
                   !std::remove_cvref_t<decltype(NAME##_spec)>::is_array>                          \
        NAME = this->template declare_dynamic<TYPE>(#NAME, NAME##_spec)

#define REG_ENTITY(NAME, TYPE, ...)                                                                \
    static_assert(std::derived_from<TYPE, ::reg::RegEntityBundle>,                                 \
                  "REG_ENTITY requires a RegEntityBundle");                                        \
    TYPE NAME = this->template declare_entity<TYPE>(#NAME __VA_OPT__(, ) __VA_ARGS__);             \
    template <class RegfwOwner>                                                                    \
    static constexpr std::string_view _regfw_static_member(                                        \
        std::integral_constant<decltype(&RegfwOwner::NAME), &RegfwOwner::NAME>) {                  \
        return #NAME;                                                                              \
    }                                                                                              \
    REGFW_DETAIL_AUTO_BUNDLE(NAME)
#define REG_REPEAT_ENTITY(NAME, TYPE, COUNT, ...)                                                  \
    static_assert(std::derived_from<TYPE, ::reg::RegEntityBundle>,                                 \
                  "REG_REPEAT_ENTITY requires a RegEntityBundle");                                 \
    ::reg::RepeatBundle<TYPE, COUNT> NAME =                                                        \
        this->template declare_repeat_entity<TYPE, COUNT>(#NAME __VA_OPT__(, ) __VA_ARGS__);       \
    template <class RegfwOwner>                                                                    \
    static constexpr std::string_view _regfw_static_member(                                        \
        std::integral_constant<decltype(&RegfwOwner::NAME), &RegfwOwner::NAME>) {                  \
        return #NAME;                                                                              \
    }                                                                                              \
    REGFW_DETAIL_AUTO_BUNDLE(NAME)

// Only bundle construction/movement/destruction use this compile policy.
// MMIO, callbacks, storage and direct references retain the target's options.
#define REG_BUNDLE(TYPE)                                                                           \
    using RegBundleType = TYPE;                                                                    \
    REGFW_DETAIL_INIT_CTOR explicit TYPE(::reg::RegScope scope)                                    \
        : RegBundleBase(std::move(scope)) {                                                        \
    }                                                                                              \
    REGFW_DETAIL_INIT_CTOR TYPE(TYPE&&) = default;                                                 \
    REGFW_DETAIL_INIT_CTOR TYPE& operator=(TYPE&&) = default;                                      \
    REGFW_DETAIL_INIT_CTOR ~TYPE() = default

// For large devices, put declarations in the PCH and definitions in one .cpp.
// Expand both macros in the same namespace as TYPE (use an unqualified name).
#define REG_BUNDLE_DECL(TYPE)                                                                      \
    using RegBundleType = TYPE;                                                                    \
    REGFW_DETAIL_INIT_CTOR explicit TYPE(::reg::RegScope scope);                                   \
    REGFW_DETAIL_INIT_CTOR TYPE(TYPE&&) noexcept = default;                                        \
    REGFW_DETAIL_INIT_CTOR TYPE& operator=(TYPE&&) noexcept = default;                             \
    REGFW_DETAIL_INIT_CTOR ~TYPE()
#define REG_BUNDLE_IMPL(TYPE)                                                                      \
    REGFW_DETAIL_INIT_CTOR TYPE::TYPE(::reg::RegScope scope) : RegBundleBase(std::move(scope)) {   \
    }                                                                                              \
    REGFW_DETAIL_INIT_CTOR TYPE::~TYPE() = default

// Optional explicit member check for static layouts.
#define REG_SCHEMA(...)                                                                            \
    std::size_t _regfw_schema_nodes() const {                                                      \
        static_assert(::reg::detail::static_unique_members<__VA_ARGS__>(),                         \
                      "duplicate REG_SCHEMA member");                                              \
        return ::reg::detail::count_schema_nodes(*this __VA_OPT__(, ) __VA_ARGS__);                \
    }
