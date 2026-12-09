//! O(1) Page-Granular Buddy Allocator + Per-Page Slab Allocator (`no_std`).
//!
//! Replaces `linked_list_allocator::LockedHeap`, whose O(H) singly-linked HoleList
//! traversal caused 10-92 ms stalls per allocation once 70k+ B-Tree nodes were freed
//! and fragmented the heap.
//!
//! Design:
//! - Small allocations (`<= 2048 B`, `align <= 64`): served from 6 per-class, cache-line-
//!   aligned slab locks (`64, 128, 256, 512, 1024, 2048 B`). Each slab page starts with a
//!   64-byte `SlabPageHeader`, so `dealloc` finds its header via a single bitwise AND.
//!   When a slab page becomes 100% empty (beyond 2 warm pages/class), the whole page is
//!   returned to the Buddy Allocator in O(1).
//! - Large allocations (`> 2048 B` or `align > 64`) and slab page refills: served in strict
//!   O(1) by a 4 KB-page Buddy Allocator using a `u32` non-empty bitmask (`ctz`) and a
//!   1-byte-per-page `page_state` metadata table (0.024% overhead: ~384 KB on 1.5 GB K1,
//!   ~3.5 MB on 14 GB K3) for O(1) buddy coalescing with zero linear scans.

use core::alloc::Layout;
use core::ptr::NonNull;
use spin::Mutex;

const PAGE_SIZE: usize = 4096;
const PAGE_SHIFT: usize = 12;
const MAX_ORDER: usize = 22; // 4 KB ..= 8 GB
const NONE: usize = usize::MAX;
const STATE_ALLOCATED: u8 = 0xFF;

const SLAB_CLASSES: usize = 6;
const MAX_SLAB_SIZE: usize = 2048;
/// Buddy order of the backing page for each slab class:
/// 64B, 128B, 256B, 512B -> 4 KB (order 0)
/// 1024B -> 8 KB (order 1, 7 slots = 87.5% utilization)
/// 2048B -> 16 KB (order 2, 7 slots = 87.5% utilization)
const SLAB_PAGE_ORDER: [usize; SLAB_CLASSES] = [0, 0, 0, 0, 1, 2];
const MAX_WARM_EMPTY_PAGES: usize = 2;

#[repr(C)]
struct FreeNode {
    prev: usize,
    next: usize,
}

#[repr(C, align(64))]
struct SlabPageHeader {
    prev_page: usize,
    next_page: usize,
    free_head: usize,
    in_use: u16,
    capacity: u16,
    class: u8,
    on_partial_list: u8,
}

struct BuddyCore {
    base: usize,
    num_pages: usize,
    meta_ptr: *mut u8,
    free_heads: [usize; MAX_ORDER],
    non_empty: u32,
    used_pages: usize,
}

// SAFETY: `BuddyCore` is only accessed while holding `BuddySlabAllocator.buddy` mutex.
unsafe impl Send for BuddyCore {}

impl BuddyCore {
    const fn empty() -> Self {
        Self {
            base: 0,
            num_pages: 0,
            meta_ptr: core::ptr::null_mut(),
            free_heads: [NONE; MAX_ORDER],
            non_empty: 0,
            used_pages: 0,
        }
    }

    #[inline]
    unsafe fn node_ptr(&self, page_idx: usize) -> *mut FreeNode {
        (self.base + (page_idx << PAGE_SHIFT)) as *mut FreeNode
    }

    #[inline]
    unsafe fn state_get(&self, page_idx: usize) -> u8 {
        *self.meta_ptr.add(page_idx)
    }

    #[inline]
    unsafe fn state_set(&mut self, page_idx: usize, val: u8) {
        *self.meta_ptr.add(page_idx) = val;
    }

    #[inline]
    unsafe fn push_free(&mut self, page_idx: usize, order: usize) {
        let old_head = self.free_heads[order];
        let node = self.node_ptr(page_idx);
        (*node).prev = NONE;
        (*node).next = old_head;
        if old_head != NONE {
            (*self.node_ptr(old_head)).prev = page_idx;
        }
        self.free_heads[order] = page_idx;
        self.non_empty |= 1u32 << order;
        self.state_set(page_idx, order as u8);
    }

    #[inline]
    unsafe fn unlink_free(&mut self, page_idx: usize, order: usize) {
        let node = self.node_ptr(page_idx);
        let prev = (*node).prev;
        let next = (*node).next;
        if prev != NONE {
            (*self.node_ptr(prev)).next = next;
        } else {
            self.free_heads[order] = next;
        }
        if next != NONE {
            (*self.node_ptr(next)).prev = prev;
        }
        if self.free_heads[order] == NONE {
            self.non_empty &= !(1u32 << order);
        }
        self.state_set(page_idx, STATE_ALLOCATED);
    }

    unsafe fn init(&mut self, heap_start: *mut u8, heap_size: usize) {
        // Align `data_start` to at least 16 KB (max slab page size) — or 2 MB for large heaps —
        // so every buddy block of order k has both relative-index alignment and physical alignment.
        let min_align = if heap_size >= 64 * 1024 * 1024 {
            2 * 1024 * 1024
        } else if heap_size >= 4 * 1024 * 1024 {
            256 * 1024
        } else {
            16 * 1024
        };
        let raw_start = heap_start as usize;
        let raw_end = raw_start.saturating_add(heap_size) & !(PAGE_SIZE - 1);
        let meta_start = (raw_start + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        if raw_end <= meta_start + min_align * 2 {
            return;
        }

        // Upper bound on page count to size the 1-byte-per-page metadata table.
        let max_pages = (raw_end - meta_start) >> PAGE_SHIFT;
        let meta_bytes = (max_pages + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let data_start = (meta_start + meta_bytes + min_align - 1) & !(min_align - 1);
        if raw_end <= data_start {
            return;
        }
        let num_pages = (raw_end - data_start) >> PAGE_SHIFT;

        self.base = data_start;
        self.num_pages = num_pages;
        self.meta_ptr = meta_start as *mut u8;
        self.free_heads = [NONE; MAX_ORDER];
        self.non_empty = 0;
        self.used_pages = 0;

        // Mark all pages allocated initially, then seed maximal aligned power-of-two blocks.
        core::ptr::write_bytes(self.meta_ptr, STATE_ALLOCATED, num_pages);

        let mut p = 0usize;
        while p < num_pages {
            let mut order = 0usize;
            while order + 1 < MAX_ORDER
                && (p & ((1usize << (order + 1)) - 1)) == 0
                && p + (1usize << (order + 1)) <= num_pages
            {
                order += 1;
            }
            self.push_free(p, order);
            p += 1usize << order;
        }
    }

    #[inline]
    unsafe fn alloc_pages(&mut self, order: usize) -> *mut u8 {
        if order >= MAX_ORDER {
            return core::ptr::null_mut();
        }
        let avail = self.non_empty & (!0u32 << order);
        if avail == 0 {
            return core::ptr::null_mut();
        }
        let mut cur_order = avail.trailing_zeros() as usize;
        let p = self.free_heads[cur_order];
        self.unlink_free(p, cur_order);

        while cur_order > order {
            cur_order -= 1;
            let buddy = p + (1usize << cur_order);
            self.push_free(buddy, cur_order);
        }

        self.used_pages += 1usize << order;
        (self.base + (p << PAGE_SHIFT)) as *mut u8
    }

    #[inline]
    unsafe fn free_pages(&mut self, ptr: *mut u8, mut order: usize) {
        let addr = ptr as usize;
        debug_assert!(addr >= self.base);
        let mut p = (addr - self.base) >> PAGE_SHIFT;
        debug_assert!(p < self.num_pages);
        self.used_pages = self.used_pages.saturating_sub(1usize << order);

        while order + 1 < MAX_ORDER {
            let buddy = p ^ (1usize << order);
            if buddy < self.num_pages && self.state_get(buddy) == order as u8 {
                self.unlink_free(buddy, order);
                if buddy < p {
                    p = buddy;
                }
                order += 1;
            } else {
                break;
            }
        }
        self.push_free(p, order);
    }

    #[inline]
    fn size_bytes(&self) -> usize {
        self.num_pages << PAGE_SHIFT
    }

    #[inline]
    fn used_bytes(&self) -> usize {
        self.used_pages << PAGE_SHIFT
    }

    #[inline]
    fn free_bytes(&self) -> usize {
        self.num_pages.saturating_sub(self.used_pages) << PAGE_SHIFT
    }
}

struct SlabClassInner {
    partial_head: usize,
    empty_pages: usize,
    free_slots_bytes: usize,
}

impl SlabClassInner {
    const fn new() -> Self {
        Self {
            partial_head: 0,
            empty_pages: 0,
            free_slots_bytes: 0,
        }
    }

    #[inline]
    unsafe fn link_partial(&mut self, page_addr: usize) {
        let hdr = &mut *(page_addr as *mut SlabPageHeader);
        let old = self.partial_head;
        hdr.prev_page = 0;
        hdr.next_page = old;
        hdr.on_partial_list = 1;
        if old != 0 {
            (*(old as *mut SlabPageHeader)).prev_page = page_addr;
        }
        self.partial_head = page_addr;
    }

    #[inline]
    unsafe fn unlink_partial(&mut self, page_addr: usize) {
        let hdr = &mut *(page_addr as *mut SlabPageHeader);
        let prev = hdr.prev_page;
        let next = hdr.next_page;
        if prev != 0 {
            (*(prev as *mut SlabPageHeader)).next_page = next;
        } else {
            self.partial_head = next;
        }
        if next != 0 {
            (*(next as *mut SlabPageHeader)).prev_page = prev;
        }
        hdr.prev_page = 0;
        hdr.next_page = 0;
        hdr.on_partial_list = 0;
    }
}

#[repr(align(64))]
struct SlabClassSlot(Mutex<SlabClassInner>);

pub struct BuddySlabAllocator {
    buddy: Mutex<BuddyCore>,
    slabs: [SlabClassSlot; SLAB_CLASSES],
}

impl BuddySlabAllocator {
    pub const fn empty() -> Self {
        Self {
            buddy: Mutex::new(BuddyCore::empty()),
            slabs: [const { SlabClassSlot(Mutex::new(SlabClassInner::new())) }; SLAB_CLASSES],
        }
    }

    /// Initializes the allocator over `[heap_start, heap_start + heap_size)`.
    ///
    /// # Safety
    /// Must be called once before any allocations, with a valid, exclusively-owned memory range.
    pub unsafe fn init(&self, heap_start: *mut u8, heap_size: usize) {
        self.buddy.lock().init(heap_start, heap_size);
    }

    #[inline]
    fn slab_class(layout: Layout) -> Option<usize> {
        let size = layout.size();
        if size == 0 || size > MAX_SLAB_SIZE || layout.align() > 64 {
            return None;
        }
        let sz = size.max(64).next_power_of_two();
        Some((sz.trailing_zeros() as usize) - 6)
    }

    #[inline]
    fn buddy_order_for(layout: Layout) -> usize {
        let need = layout.size().max(layout.align()).max(PAGE_SIZE);
        let pages = ((need + PAGE_SIZE - 1) >> PAGE_SHIFT).next_power_of_two();
        pages.trailing_zeros() as usize
    }

    /// Allocates memory matching `layout` in strict O(1) time.
    ///
    /// # Safety
    /// Same contract as `GlobalAlloc::alloc`.
    pub unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if let Some(c) = Self::slab_class(layout) {
            let slot_size = 64usize << c;
            // Fast path: pop from an existing partial slab page under the per-class lock.
            {
                let mut slab = self.slabs[c].0.lock();
                let page_addr = slab.partial_head;
                if page_addr != 0 {
                    let hdr = &mut *(page_addr as *mut SlabPageHeader);
                    let slot = hdr.free_head;
                    debug_assert!(slot != 0);
                    hdr.free_head = *(slot as *const usize);
                    if hdr.in_use == 0 {
                        slab.empty_pages = slab.empty_pages.saturating_sub(1);
                    }
                    hdr.in_use += 1;
                    slab.free_slots_bytes = slab.free_slots_bytes.saturating_sub(slot_size);
                    if hdr.in_use == hdr.capacity {
                        slab.unlink_partial(page_addr);
                    }
                    return slot as *mut u8;
                }
            }

            // Slow path: acquire a fresh backing page from the O(1) Buddy Allocator
            // (never holding a slab lock while locking the buddy allocator).
            let order = SLAB_PAGE_ORDER[c];
            let page_ptr = self.buddy.lock().alloc_pages(order);
            if page_ptr.is_null() {
                return core::ptr::null_mut();
            }
            let page_addr = page_ptr as usize;
            let page_bytes = PAGE_SIZE << order;
            let header_bytes = 64usize;
            let capacity = (page_bytes - header_bytes) / slot_size;
            debug_assert!(capacity >= 2);

            // First slot is returned immediately to the caller; link remaining slots.
            let first_slot = page_addr + header_bytes;
            let mut head = 0usize;
            for i in (1..capacity).rev() {
                let s = page_addr + header_bytes + i * slot_size;
                *(s as *mut usize) = head;
                head = s;
            }
            let hdr = &mut *(page_addr as *mut SlabPageHeader);
            hdr.prev_page = 0;
            hdr.next_page = 0;
            hdr.free_head = head;
            hdr.in_use = 1;
            hdr.capacity = capacity as u16;
            hdr.class = c as u8;
            hdr.on_partial_list = 0;

            let mut slab = self.slabs[c].0.lock();
            slab.link_partial(page_addr);
            slab.free_slots_bytes += (capacity - 1) * slot_size;
            return first_slot as *mut u8;
        }

        let order = Self::buddy_order_for(layout);
        self.buddy.lock().alloc_pages(order)
    }

    /// Deallocates memory previously returned by `alloc` in strict O(1) time.
    ///
    /// # Safety
    /// Same contract as `GlobalAlloc::dealloc`.
    pub unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            return;
        }
        if let Some(c) = Self::slab_class(layout) {
            let slot_size = 64usize << c;
            let order = SLAB_PAGE_ORDER[c];
            let page_bytes = PAGE_SIZE << order;
            let page_addr = (ptr as usize) & !(page_bytes - 1);

            let return_page = {
                let mut slab = self.slabs[c].0.lock();
                let hdr = &mut *(page_addr as *mut SlabPageHeader);
                debug_assert_eq!(hdr.class as usize, c);
                *(ptr as *mut usize) = hdr.free_head;
                hdr.free_head = ptr as usize;
                hdr.in_use -= 1;
                slab.free_slots_bytes += slot_size;

                if hdr.on_partial_list == 0 {
                    slab.link_partial(page_addr);
                }

                if hdr.in_use == 0 {
                    if slab.empty_pages >= MAX_WARM_EMPTY_PAGES {
                        slab.unlink_partial(page_addr);
                        slab.free_slots_bytes = slab
                            .free_slots_bytes
                            .saturating_sub((hdr.capacity as usize) * slot_size);
                        true
                    } else {
                        slab.empty_pages += 1;
                        false
                    }
                } else {
                    false
                }
            };

            if return_page {
                self.buddy.lock().free_pages(page_addr as *mut u8, order);
            }
            return;
        }

        let order = Self::buddy_order_for(layout);
        self.buddy.lock().free_pages(ptr, order);
    }

    /// Non-blocking snapshot of `(used_bytes, free_bytes, total_bytes)` for telemetry/OOM.
    pub fn try_stats(&self) -> Option<(usize, usize, usize)> {
        self.buddy
            .try_lock()
            .map(|b| (b.used_bytes(), b.free_bytes(), b.size_bytes()))
    }

    /// Blocking snapshot of `(used_bytes, free_bytes, total_bytes)`.
    pub fn stats(&self) -> (usize, usize, usize) {
        let b = self.buddy.lock();
        (b.used_bytes(), b.free_bytes(), b.size_bytes())
    }

    /// Returns `(start, len)` covering both the buddy metadata table and managed heap pages.
    pub fn managed_range(&self) -> (usize, usize) {
        let b = self.buddy.lock();
        if b.num_pages == 0 {
            return (0, 0);
        }
        let start = b.meta_ptr as usize;
        let end = b.base + b.size_bytes();
        (start, end.saturating_sub(start))
    }

    /// Force-unlocks internal allocator locks during cold boot recovery.
    ///
    /// # Safety
    /// Only safe during single-threaded early boot before secondary harts start.
    pub unsafe fn force_unlock(&self) {
        self.buddy.force_unlock();
        for c in 0..SLAB_CLASSES {
            self.slabs[c].0.force_unlock();
        }
    }

    /// Approximate bytes parked in free slab slots across all 6 small classes (non-blocking).
    pub fn slab_cached_bytes(&self) -> usize {
        let mut total = 0usize;
        for c in 0..SLAB_CLASSES {
            if let Some(slab) = self.slabs[c].0.try_lock() {
                total += slab.free_slots_bytes;
            }
        }
        total
    }

    /// Releases the warm empty slab pages back to the Buddy Allocator (used only on OOM retry).
    pub unsafe fn drain_empty_slabs(&self) {
        for c in (0..SLAB_CLASSES).rev() {
            let order = SLAB_PAGE_ORDER[c];
            let slot_size = 64usize << c;
            loop {
                let empty_page = {
                    let mut slab = self.slabs[c].0.lock();
                    let mut cur = slab.partial_head;
                    let mut found = 0usize;
                    while cur != 0 {
                        let hdr = &*(cur as *const SlabPageHeader);
                        let next = hdr.next_page;
                        if hdr.in_use == 0 {
                            slab.unlink_partial(cur);
                            slab.empty_pages = slab.empty_pages.saturating_sub(1);
                            slab.free_slots_bytes = slab
                                .free_slots_bytes
                                .saturating_sub((hdr.capacity as usize) * slot_size);
                            found = cur;
                            break;
                        }
                        cur = next;
                    }
                    found
                };
                if empty_page == 0 {
                    break;
                }
                self.buddy.lock().free_pages(empty_page as *mut u8, order);
            }
        }
    }

    /// Helper for `NonNull` callers if needed.
    #[allow(dead_code)]
    pub unsafe fn alloc_non_null(&self, layout: Layout) -> Option<NonNull<u8>> {
        NonNull::new(self.alloc(layout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn make_arena(bytes: usize) -> (Vec<u8>, BuddySlabAllocator) {
        let mut buf = alloc::vec![0u8; bytes + 65536];
        let alloc = BuddySlabAllocator::empty();
        unsafe {
            alloc.init(buf.as_mut_ptr(), bytes);
        }
        (buf, alloc)
    }

    #[test]
    fn buddy_and_slab_roundtrip_all_sizes() {
        let (_buf, a) = make_arena(8 * 1024 * 1024);
        let (_, free_before, total) = a.stats();
        assert!(total > 7 * 1024 * 1024);
        assert_eq!(free_before, total);

        let sizes = [1, 16, 64, 65, 128, 256, 512, 1024, 2048, 2049, 4096, 8192, 65536, 512 * 1024];
        let mut ptrs = Vec::new();
        for &sz in &sizes {
            let layout = Layout::from_size_align(sz, 8).unwrap();
            let p = unsafe { a.alloc(layout) };
            assert!(!p.is_null(), "alloc failed for size {}", sz);
            unsafe {
                core::ptr::write_bytes(p, (sz & 0xFF) as u8, sz);
            }
            ptrs.push((p, layout));
        }

        for &(p, layout) in &ptrs {
            let expected = (layout.size() & 0xFF) as u8;
            let slice = unsafe { core::slice::from_raw_parts(p, layout.size()) };
            assert!(slice.iter().all(|&b| b == expected));
        }

        for (p, layout) in ptrs {
            unsafe { a.dealloc(p, layout) };
        }
        unsafe { a.drain_empty_slabs() };

        let (used_after, free_after, _) = a.stats();
        assert_eq!(used_after, 0);
        assert_eq!(free_after, total);
    }

    #[test]
    fn heavy_interleaved_fragmentation_reclaims_in_o1() {
        // Simulate 40k interleaved BTreeMap node allocs/frees (~48 MB peak) that crippled linked_list_allocator.
        let (_buf, a) = make_arena(64 * 1024 * 1024);
        let (_, _, total) = a.stats();

        let layouts = [
            Layout::from_size_align(64, 8).unwrap(),
            Layout::from_size_align(192, 8).unwrap(),
            Layout::from_size_align(448, 8).unwrap(),
            Layout::from_size_align(1024, 8).unwrap(),
            Layout::from_size_align(4096, 8).unwrap(),
        ];

        let mut live = Vec::with_capacity(40_000);
        for i in 0..40_000usize {
            let l = layouts[i % layouts.len()];
            let p = unsafe { a.alloc(l) };
            assert!(!p.is_null());
            live.push((p, l));
        }

        // Free every other object (worst-case Swiss-cheese fragmentation)
        let mut kept = Vec::with_capacity(20_000);
        for (i, item) in live.into_iter().enumerate() {
            if i % 2 == 0 {
                unsafe { a.dealloc(item.0, item.1) };
            } else {
                kept.push(item);
            }
        }

        // Allocate & free 20,000 more objects under fragmentation
        for i in 0..20_000usize {
            let l = layouts[(i + 2) % layouts.len()];
            let p = unsafe { a.alloc(l) };
            assert!(!p.is_null());
            unsafe { a.dealloc(p, l) };
        }

        // Free remaining kept objects and verify 100% coalescing back to full arena
        for (p, l) in kept {
            unsafe { a.dealloc(p, l) };
        }
        unsafe { a.drain_empty_slabs() };
        let (used_after, free_after, _) = a.stats();
        assert_eq!(used_after, 0);
        assert_eq!(free_after, total);
    }

    #[test]
    fn high_alignment_and_slab_buddy_transitions() {
        let (_buf, a) = make_arena(16 * 1024 * 1024);
        let (_, _, total) = a.stats();

        let layouts = [
            Layout::from_size_align(1, 64).unwrap(),
            Layout::from_size_align(64, 128).unwrap(),
            Layout::from_size_align(64, 4096).unwrap(),
            Layout::from_size_align(128, 65536).unwrap(),
            Layout::from_size_align(2048, 64).unwrap(),
            Layout::from_size_align(2048, 128).unwrap(),
            Layout::from_size_align(4096, 4096).unwrap(),
            Layout::from_size_align(32 * 1024, 65536).unwrap(),
        ];

        let mut live = Vec::new();
        for (idx, &layout) in layouts.iter().enumerate() {
            for rep in 0..8usize {
                let p = unsafe { a.alloc(layout) };
                assert!(!p.is_null(), "alloc failed for {:?}", layout);
                assert_eq!(
                    (p as usize) % layout.align(),
                    0,
                    "misaligned ptr {:p} for {:?}",
                    p,
                    layout
                );
                let tag = ((idx * 17 + rep) & 0xFF) as u8;
                unsafe { core::ptr::write_bytes(p, tag, layout.size()) };
                live.push((p, layout, tag));
            }
        }

        // Verify all payloads remain intact (no overlapping allocations)
        for &(p, layout, tag) in &live {
            let slice = unsafe { core::slice::from_raw_parts(p, layout.size()) };
            assert!(slice.iter().all(|&b| b == tag));
        }

        // Simulate realloc transitions: slab->slab, slab->buddy, buddy->slab, buddy->buddy
        let transition_sizes = [32usize, 512, 2048, 8192, 65536, 128, 4096, 64];
        let mut cur_layout = Layout::from_size_align(transition_sizes[0], 8).unwrap();
        let mut cur_ptr = unsafe { a.alloc(cur_layout) };
        assert!(!cur_ptr.is_null());
        unsafe { core::ptr::write_bytes(cur_ptr, 0x5A, cur_layout.size()) };

        for &next_sz in &transition_sizes[1..] {
            let next_layout = Layout::from_size_align(next_sz, 8).unwrap();
            let next_ptr = unsafe { a.alloc(next_layout) };
            assert!(!next_ptr.is_null());
            let copy_len = cur_layout.size().min(next_sz);
            unsafe {
                core::ptr::copy_nonoverlapping(cur_ptr, next_ptr, copy_len);
                let preserved = core::slice::from_raw_parts(next_ptr, copy_len);
                assert!(preserved.iter().all(|&b| b == 0x5A));
                if next_sz > copy_len {
                    core::ptr::write_bytes(next_ptr.add(copy_len), 0x5A, next_sz - copy_len);
                }
                a.dealloc(cur_ptr, cur_layout);
            }
            cur_ptr = next_ptr;
            cur_layout = next_layout;
        }
        unsafe { a.dealloc(cur_ptr, cur_layout) };

        for (p, layout, _) in live {
            unsafe { a.dealloc(p, layout) };
        }
        unsafe { a.drain_empty_slabs() };
        let (used_after, free_after, _) = a.stats();
        assert_eq!(used_after, 0);
        assert_eq!(free_after, total);
    }

    #[test]
    fn oom_triggers_drain_empty_slabs_and_recovers() {
        let (_buf, a) = make_arena(8 * 1024 * 1024);
        let (_, _, total) = a.stats();

        // Park warm empty slab pages across all 6 slab classes.
        let mut parked = Vec::new();
        for c in 0..SLAB_CLASSES {
            let sz = 64usize << c;
            let layout = Layout::from_size_align(sz, 8).unwrap();
            for _ in 0..512 {
                let p = unsafe { a.alloc(layout) };
                if p.is_null() {
                    break;
                }
                parked.push((p, layout));
            }
        }
        for (p, layout) in parked {
            unsafe { a.dealloc(p, layout) };
        }
        assert!(a.slab_cached_bytes() > 0, "expected warm empty slab pages");

        // Request a large contiguous buddy allocation (half the arena): if the first attempt
        // fails because warm empty slab pages fragment the top order, drain_empty_slabs()
        // must reclaim them and allow the allocation to succeed.
        let large_bytes = (total / 2).next_power_of_two() / 2;
        let large_layout = Layout::from_size_align(large_bytes, PAGE_SIZE).unwrap();
        let mut p1 = unsafe { a.alloc(large_layout) };
        let mut p2 = unsafe { a.alloc(large_layout) };
        if p1.is_null() || p2.is_null() {
            unsafe { a.drain_empty_slabs() };
            if p1.is_null() {
                p1 = unsafe { a.alloc(large_layout) };
            }
            if p2.is_null() {
                p2 = unsafe { a.alloc(large_layout) };
            }
        }
        assert!(!p1.is_null());
        assert!(!p2.is_null());
        unsafe {
            core::ptr::write_bytes(p1, 0xAA, large_bytes);
            core::ptr::write_bytes(p2, 0xBB, large_bytes);
            assert!(core::slice::from_raw_parts(p1, large_bytes).iter().all(|&b| b == 0xAA));
            assert!(core::slice::from_raw_parts(p2, large_bytes).iter().all(|&b| b == 0xBB));
        }

        // Genuine OOM (request larger than arena) must return null cleanly without corruption.
        let impossible = Layout::from_size_align(total * 2, PAGE_SIZE).unwrap();
        assert!(unsafe { a.alloc(impossible) }.is_null());

        unsafe {
            a.dealloc(p1, large_layout);
            a.dealloc(p2, large_layout);
            a.drain_empty_slabs();
        }
        let (used_after, free_after, _) = a.stats();
        assert_eq!(used_after, 0);
        assert_eq!(free_after, total);
    }

    struct TaggedAlloc {
        ptr: *mut u8,
        layout: Layout,
        tag: u64,
    }
    unsafe impl Send for TaggedAlloc {}

    #[inline]
    fn xorshift64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    #[inline]
    unsafe fn write_canary(ptr: *mut u8, size: usize, tag: u64) {
        let byte = (tag as u8) ^ 0xA5;
        if size >= 16 {
            core::ptr::write_unaligned(ptr as *mut u64, tag);
            core::ptr::write_unaligned(ptr.add(size - 8) as *mut u64, !tag);
            if size <= 256 {
                core::ptr::write_bytes(ptr.add(8), byte, size - 16);
            }
        } else {
            core::ptr::write_bytes(ptr, byte, size);
        }
    }

    #[inline]
    unsafe fn verify_canary(ptr: *mut u8, size: usize, tag: u64) {
        let byte = (tag as u8) ^ 0xA5;
        if size >= 16 {
            let head = core::ptr::read_unaligned(ptr as *const u64);
            let tail = core::ptr::read_unaligned(ptr.add(size - 8) as *const u64);
            assert_eq!(head, tag, "head canary corrupted at {:p} (size={})", ptr, size);
            assert_eq!(tail, !tag, "tail canary corrupted at {:p} (size={})", ptr, size);
            if size <= 256 {
                let mid = core::slice::from_raw_parts(ptr.add(8), size - 16);
                assert!(
                    mid.iter().all(|&b| b == byte),
                    "body corrupted at {:p} (size={})",
                    ptr,
                    size
                );
            }
        } else {
            let slice = core::slice::from_raw_parts(ptr, size);
            assert!(slice.iter().all(|&b| b == byte));
        }
    }

    fn run_multithreaded_stress(
        arena_bytes: usize,
        threads: usize,
        ops_per_thread: usize,
        max_live_per_thread: usize,
        include_1mb: bool,
    ) {
        extern crate std;
        use alloc::collections::VecDeque;

        let (_buf, alloc) = make_arena(arena_bytes);
        let (_, _, total) = alloc.stats();
        let handoff: std::sync::Mutex<VecDeque<TaggedAlloc>> =
            std::sync::Mutex::new(VecDeque::with_capacity(2048));

        let mut layouts: Vec<Layout> = alloc::vec![
            Layout::from_size_align(8, 8).unwrap(),
            Layout::from_size_align(48, 8).unwrap(),
            Layout::from_size_align(64, 64).unwrap(),
            Layout::from_size_align(128, 8).unwrap(),
            Layout::from_size_align(192, 8).unwrap(),
            Layout::from_size_align(384, 16).unwrap(),
            Layout::from_size_align(768, 8).unwrap(),
            Layout::from_size_align(1536, 32).unwrap(),
            Layout::from_size_align(2048, 64).unwrap(),
            Layout::from_size_align(64, 128).unwrap(),
            Layout::from_size_align(4096, 4096).unwrap(),
            Layout::from_size_align(16 * 1024, 8).unwrap(),
            Layout::from_size_align(64 * 1024, 4096).unwrap(),
            Layout::from_size_align(256 * 1024, 4096).unwrap(),
        ];
        if include_1mb {
            layouts.push(Layout::from_size_align(1024 * 1024, 4096).unwrap());
        }

        std::thread::scope(|s| {
            for tid in 0..threads {
                let alloc_ref = &alloc;
                let handoff_ref = &handoff;
                let layouts_ref = &layouts;
                s.spawn(move || {
                    let mut rng = 0x9E37_79B9_7F4A_7C15u64
                        ^ (tid as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    let mut local: Vec<TaggedAlloc> = Vec::with_capacity(max_live_per_thread);

                    for step in 0..ops_per_thread {
                        let r = xorshift64(&mut rng);
                        let action = r % 100;

                        if action < 48 && local.len() < max_live_per_thread {
                            // Bias towards slab sizes (matching real node traffic) with periodic large buddy allocs
                            let idx = if (r >> 8) % 16 == 0 {
                                10 + (((r >> 16) as usize) % (layouts_ref.len() - 10))
                            } else {
                                ((r >> 16) as usize) % 10
                            };
                            let layout = layouts_ref[idx];
                            let mut ptr = unsafe { alloc_ref.alloc(layout) };
                            if ptr.is_null() {
                                unsafe { alloc_ref.drain_empty_slabs() };
                                ptr = unsafe { alloc_ref.alloc(layout) };
                            }
                            if !ptr.is_null() {
                                assert_eq!((ptr as usize) % layout.align(), 0);
                                let tag = ((tid as u64) << 56) ^ (step as u64) ^ 0xCAFE_BABE_1234_5678;
                                unsafe { write_canary(ptr, layout.size(), tag) };
                                let item = TaggedAlloc { ptr, layout, tag };

                                // 25% of allocations handed off for cross-hart free
                                if (r >> 24) % 4 == 0 {
                                    let mut q = handoff_ref.lock().unwrap();
                                    if q.len() < 1024 {
                                        q.push_back(item);
                                    } else {
                                        drop(q);
                                        local.push(item);
                                    }
                                } else {
                                    local.push(item);
                                }
                            }
                        } else if action < 78 && !local.is_empty() {
                            let pos = ((r >> 8) as usize) % local.len();
                            let item = local.swap_remove(pos);
                            unsafe {
                                verify_canary(item.ptr, item.layout.size(), item.tag);
                                alloc_ref.dealloc(item.ptr, item.layout);
                            }
                        } else if action < 96 {
                            // Cross-thread free (simulates Hart 1 -> Hart 0/5 ownership transfer)
                            let popped = handoff_ref.lock().unwrap().pop_front();
                            if let Some(item) = popped {
                                unsafe {
                                    verify_canary(item.ptr, item.layout.size(), item.tag);
                                    alloc_ref.dealloc(item.ptr, item.layout);
                                }
                            }
                        } else {
                            // Concurrent telemetry + empty-slab reclamation under contention
                            let _ = alloc_ref.try_stats();
                            let _ = alloc_ref.slab_cached_bytes();
                            if step % 128 == 0 {
                                unsafe { alloc_ref.drain_empty_slabs() };
                            }
                        }
                    }

                    for item in local {
                        unsafe {
                            verify_canary(item.ptr, item.layout.size(), item.tag);
                            alloc_ref.dealloc(item.ptr, item.layout);
                        }
                    }
                });
            }
        });

        let mut remaining = handoff.into_inner().unwrap();
        while let Some(item) = remaining.pop_front() {
            unsafe {
                verify_canary(item.ptr, item.layout.size(), item.tag);
                alloc.dealloc(item.ptr, item.layout);
            }
        }

        unsafe { alloc.drain_empty_slabs() };
        let (used_after, free_after, _) = alloc.stats();
        assert_eq!(used_after, 0, "leaked {} bytes after concurrent stress", used_after);
        assert_eq!(free_after, total, "free bytes mismatch after coalescing");
    }

    #[test]
    fn multithreaded_8_hart_stress_and_cross_thread_frees() {
        run_multithreaded_stress(64 * 1024 * 1024, 8, 25_000, 128, false);
    }

    #[test]
    #[ignore = "extended multi-million op endurance soak test; run manually with -- --ignored"]
    fn endurance_soak_8_harts_extended() {
        run_multithreaded_stress(128 * 1024 * 1024, 8, 250_000, 256, true);
    }
}
