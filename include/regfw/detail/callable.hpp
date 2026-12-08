#pragma once
// Lightweight callable utilities without pulling <functional> into public headers.
#include <concepts>
#include <cstddef>
#include <memory>
#include <new>
#include <type_traits>
#include <utility>

namespace reg::detail {
[[noreturn]] void throw_empty_callback();

template <class T>
struct MemberPointerClass;
template <class M, class C>
struct MemberPointerClass<M C::*> {
    using type = C;
};

template <class F, class... Args>
constexpr decltype(auto) invoke(F&& f, Args&&... args) {
    using D = std::remove_cvref_t<F>;
    if constexpr (std::is_member_pointer_v<D>) {
        using Class = typename MemberPointerClass<D>::type;
        auto apply_member = [&](auto&& obj, auto&&... rest) -> decltype(auto) {
            using Obj = std::remove_cvref_t<decltype(obj)>;
            if constexpr (std::is_base_of_v<Class, Obj>) {
                if constexpr (std::is_member_function_pointer_v<D>)
                    return (std::forward<decltype(obj)>(obj).*f)(
                        std::forward<decltype(rest)>(rest)...);
                else
                    return std::forward<decltype(obj)>(obj).*f;
            } else {
                if constexpr (std::is_member_function_pointer_v<D>)
                    return ((*std::forward<decltype(obj)>(obj)).*f)(
                        std::forward<decltype(rest)>(rest)...);
                else
                    return (*std::forward<decltype(obj)>(obj)).*f;
            }
        };
        return apply_member(std::forward<Args>(args)...);
    } else {
        return std::forward<F>(f)(std::forward<Args>(args)...);
    }
}

// All entry points of a callback share one captured object.
class CallbackStorage {
    static constexpr std::size_t INLINE_BYTES = 2 * sizeof(void*);
    alignas(std::max_align_t) std::byte inline_storage_[INLINE_BYTES];
    void* target_;
    std::size_t alignment_;
    void (*destroy_)(void*) noexcept {};

  protected:
    CallbackStorage(std::size_t bytes, std::size_t alignment);
    ~CallbackStorage();
    void* target() const noexcept {
        return target_;
    }

  public:
    CallbackStorage(const CallbackStorage&) = delete;
    CallbackStorage& operator=(const CallbackStorage&) = delete;
    template <class F>
    void construct(F&& f) {
        using Callable = std::decay_t<F>;
        target_ = ::new (target_) Callable(std::forward<F>(f));
        if constexpr (!std::is_trivially_destructible_v<Callable>)
            destroy_ = [](void* p) noexcept {
                static_cast<Callable*>(p)->~Callable();
            };
    }
};

template <class Callback, class F, class... Entry>
std::shared_ptr<const Callback> bind_callback(F&& f, Entry... entry) {
    using Callable = std::decay_t<F>;
    auto callback = std::make_shared<Callback>(sizeof(Callable), alignof(Callable), (+entry)...);
    callback->construct(std::forward<F>(f));
    return callback;
}

template <class Signature>
class Fn;

template <class R, class... Args>
class Fn<R(Args...)> {
    struct Node final : CallbackStorage {
        using Thunk = R (*)(void*, Args...);
        Thunk thunk_;
        Node(std::size_t bytes, std::size_t alignment, Thunk thunk)
            : CallbackStorage(bytes, alignment), thunk_(thunk) {
        }
        R call(Args... args) const {
            return thunk_(target(), std::forward<Args>(args)...);
        }
    };
    std::shared_ptr<const Node> node_;

  public:
    Fn() noexcept = default;
    Fn(std::nullptr_t) noexcept {
    }
    Fn(const Fn&) = default;
    Fn(Fn&&) noexcept = default;
    Fn& operator=(const Fn&) = default;
    Fn& operator=(Fn&&) noexcept = default;
    Fn& operator=(std::nullptr_t) noexcept {
        node_.reset();
        return *this;
    }
    template <class F>
        requires(!std::same_as<std::remove_cvref_t<F>, Fn> &&
                 !std::same_as<std::remove_cvref_t<F>, std::nullptr_t> &&
                 std::is_invocable_r_v<R, std::decay_t<F>&, Args...>)
    Fn(F&& f) {
        using Callable = std::decay_t<F>;
        if constexpr (std::is_pointer_v<Callable> || std::is_member_pointer_v<Callable>) {
            if (!f)
                return;
        }
        node_ = bind_callback<Node>(std::forward<F>(f), +[](void* p, Args... args) -> R {
            if constexpr (std::is_void_v<R>)
                detail::invoke(*static_cast<Callable*>(p), std::forward<Args>(args)...);
            else
                return detail::invoke(*static_cast<Callable*>(p), std::forward<Args>(args)...);
        });
    }
    explicit operator bool() const noexcept {
        return static_cast<bool>(node_);
    }
    friend bool operator==(const Fn& fn, std::nullptr_t) noexcept {
        return !fn.node_;
    }
    R operator()(Args... args) const {
        if (!node_)
            throw_empty_callback();
        return node_->call(std::forward<Args>(args)...);
    }
};
} // namespace reg::detail
