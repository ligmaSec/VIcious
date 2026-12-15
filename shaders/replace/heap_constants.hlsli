// Host view-heap layout constants.
// Defaults match the portable 1M view heap (1,000,000 views: NVIDIA and tier 1/2
// hosts). `apps/larp/build.rs` also compiles `.2m.dxil` variants with
// `-D LARP_HEAP_LIMIT=2097151u -D LARP_TITLE_LIMIT=1703934u -D LARP_HEAP_VIEW_SLOT=1703935u`
// for uncapped 2M view heaps (2,097,152 views: AMD Radeon).
#ifndef LARP_HEAP_LIMIT
#define LARP_HEAP_LIMIT 999999u
#endif
#ifndef LARP_TITLE_LIMIT
#define LARP_TITLE_LIMIT 606782u
#endif
#ifndef LARP_HEAP_VIEW_SLOT
#define LARP_HEAP_VIEW_SLOT 606783u
#endif
