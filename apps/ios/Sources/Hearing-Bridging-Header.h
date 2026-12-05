// Exposes the Rust core's C interface to Swift.
//
// hearing.h is found through HEADER_SEARCH_PATHS (see project.yml), which points
// straight at crates/hearing-ffi/include, the single source of truth. The copy of
// the header bundled inside HearingCore.xcframework is identical and protected by
// the same include guard, so whichever one the compiler finds first is fine.
#include "hearing.h"
