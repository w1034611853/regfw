#pragma once
// Full declaration entry: also pulls in the constexpr layout compiler, as in
// 0.32 and earlier. New device headers that only declare bundles should
// include <regfw/bundle.hpp> instead.
#include "detail/declarations_base.hpp"
#include "address_view.hpp"
#include "static_layout.hpp"
