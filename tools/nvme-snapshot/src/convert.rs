//! 16-Shard RV2 (`BNSNAPV1` / `SHARDSH4`) -> 64-Shard K3 (`SHARDSH5` + 3-Stripe VLog) Converter.
//!
//! Streams each RV2 shard `s ∈ 0..16` sequentially into RAM, verifies its 64-bit checksum,
//! traverses its B-Tree in strictly ascending key order via in-order DFS, and splits records
//! 1-to-4 into K3 shards `4*s .. 4*s+3` (`key[1] >> 2`) with zero global re-sorting.
//!
//! For unpruned snapshots (when `use_vlog` is enabled), compact `TABLE_BLOCKS (2)` bodies are
//! streamed into K3's 3-stripe append-only VLog (`0..21 -> stripe 0`, `21..42 -> stripe 1`,
//! `42..64 -> stripe 2`), leaving compact 9-byte / 41-byte VLog pointers in the 64-shard B-Tree.

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

use crate::{
    hash_bytes, query_device_or_file_bytes, read_exact_at, verify_target_not_mounted,
    write_all_at, SnapshotHeader, BLOCK_SIZE, BLOOM_BYTES, BLOOM_DATA_LBA, BLOOM_HEADER_LBA,
    BTREE_META_MAGIC, CHECKSUM_SEED, FLAG_HAS_BLOOM, FLAG_HAS_WALLETS, IO_CHUNK_BYTES,
    SECTOR_SIZE, SHARD_COUNT, STORAGE_BASE_LBA, WALLET_STORAGE_LBA, WALLET_TOTAL_PAGES,
};

const SOURCE_SHARDS: usize = 16;
const STORAGE_MAGIC_V5: u64 = 0x5348_4152_4453_4835; // "SHARDSH5"
const WAL_PAGES_V5: usize = 262_144; // 1 GiB (2 x 512 MB areas)
const VLOG_STRIPES: usize = 3;
const VLOG_RECORD_MAGIC: u8 = 0xA5;
const VLOG_RECORD_HDR_BYTES: usize = 4;
const VLOG_MAX_PAYLOAD_BYTES: usize = 240;

const PAGE_FLAG_SOA: u8 = 1;
const MAX_KEYS: usize = 64;
const KEY_SIZE: usize = 65;
const VALUE_SIZE: usize = 272;
const MAX_INSERT_BYTES: usize = 12 + 3 + KEY_SIZE + VALUE_SIZE; // 352 bytes

const TABLE_BLOCKS: u8 = 2;
const COMPACT_BLOCK_TAG: u8 = 0x80;
const COMPACT_HAS_SUCCESSOR: u8 = 0x40;

const SINK_BUF_PAGES: usize = 1024; // 4 MB sequential write buffer per K3 shard
const VLOG_BUF_PAGES: usize = 4096; // 16 MB sequential write buffer per VLog stripe

/// Returns `true` if `hdr` is a 16-shard RV2 `BNSNAPV1` snapshot (`shards[0..16]` populated,
/// `shards[16..64]` all zero).
pub fn is_16_shard_snapshot(hdr: &SnapshotHeader) -> bool {
    let any_low = hdr.shards[..SOURCE_SHARDS]
        .iter()
        .any(|s| s.next_free_page > 0);
    let all_high_zero = hdr.shards[SOURCE_SHARDS..]
        .iter()
        .all(|s| s.next_free_page == 0 && s.file_offset == 0);
    any_low && all_high_zero
}

// ── Slotted-Page B-Tree Primitives (Exact Mirror of common/src/storage/btree.rs) ──

#[inline(always)]
fn key_head32(k: &[u8]) -> u32 {
    let mut b = [0u8; 4];
    let n = k.len().min(4);
    b[..n].copy_from_slice(&k[..n]);
    u32::from_be_bytes(b)
}

#[inline(always)]
fn page_init(data: &mut [u8; BLOCK_SIZE], is_leaf: bool) {
    data.fill(0);
    data[0] = if is_leaf { 1 } else { 0 };
    data[1..3].copy_from_slice(&0u16.to_le_bytes());
    data[3..5].copy_from_slice(&(BLOCK_SIZE as u16).to_le_bytes());
    data[5..7].copy_from_slice(&0u16.to_le_bytes());
    data[7] = PAGE_FLAG_SOA;
}

#[inline(always)]
fn page_is_leaf(data: &[u8; BLOCK_SIZE]) -> bool {
    data[0] != 0
}

#[inline(always)]
fn page_num_keys(data: &[u8; BLOCK_SIZE]) -> usize {
    (u16::from_le_bytes([data[1], data[2]]) as usize).min(MAX_KEYS)
}

#[inline(always)]
fn page_set_num_keys(data: &mut [u8; BLOCK_SIZE], nk: usize) {
    data[1..3].copy_from_slice(&(nk as u16).to_le_bytes());
}

#[inline(always)]
fn page_free_end(data: &[u8; BLOCK_SIZE]) -> usize {
    let fe = u16::from_le_bytes([data[3], data[4]]) as usize;
    if fe == 0 || fe > BLOCK_SIZE {
        BLOCK_SIZE
    } else {
        fe
    }
}

#[inline(always)]
fn page_set_free_end(data: &mut [u8; BLOCK_SIZE], fe: usize) {
    data[3..5].copy_from_slice(&(fe as u16).to_le_bytes());
}

#[inline(always)]
fn page_heads_base(is_leaf: bool, num_keys: usize) -> usize {
    let raw = if is_leaf {
        8 + num_keys * 2
    } else {
        12 + num_keys * 6
    };
    (raw + 3) & !3
}

#[inline(always)]
fn page_free_start(is_leaf: bool, num_keys: usize) -> usize {
    page_heads_base(is_leaf, num_keys) + num_keys * 4
}

#[inline(always)]
fn page_slot_off(is_leaf: bool, idx: usize) -> usize {
    if is_leaf {
        8 + idx * 2
    } else {
        12 + idx * 6
    }
}

#[inline(always)]
fn page_get_slot(data: &[u8; BLOCK_SIZE], is_leaf: bool, idx: usize) -> usize {
    let o = page_slot_off(is_leaf, idx);
    u16::from_le_bytes([data[o], data[o + 1]]) as usize
}

#[inline(always)]
fn page_set_slot(data: &mut [u8; BLOCK_SIZE], is_leaf: bool, idx: usize, cell_off: usize) {
    let o = page_slot_off(is_leaf, idx);
    data[o..o + 2].copy_from_slice(&(cell_off as u16).to_le_bytes());
}

#[inline(always)]
fn page_get_child(data: &[u8; BLOCK_SIZE], idx: usize) -> u32 {
    let o = 8 + idx * 6;
    u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]])
}

#[inline(always)]
fn page_set_child(data: &mut [u8; BLOCK_SIZE], idx: usize, child_id: u32) {
    let o = 8 + idx * 6;
    data[o..o + 4].copy_from_slice(&child_id.to_le_bytes());
}

#[inline(always)]
fn page_cell(data: &[u8; BLOCK_SIZE], cell_off: usize) -> (&[u8], &[u8]) {
    let klen = data[cell_off] as usize;
    let vlen = u16::from_le_bytes([data[cell_off + 1], data[cell_off + 2]]) as usize;
    let kstart = cell_off + 3;
    let vstart = kstart + klen;
    (&data[kstart..vstart], &data[vstart..vstart + vlen])
}

#[inline(always)]
fn page_usable_free(data: &[u8; BLOCK_SIZE]) -> usize {
    let is_leaf = page_is_leaf(data);
    let nk = page_num_keys(data);
    let fs = page_free_start(is_leaf, nk);
    let fe = page_free_end(data);
    fe.saturating_sub(fs)
}

#[inline(always)]
fn page_is_full(data: &[u8; BLOCK_SIZE]) -> bool {
    page_num_keys(data) >= MAX_KEYS || page_usable_free(data) < MAX_INSERT_BYTES
}

#[inline(always)]
fn page_can_append_staying_nonfull(
    data: &[u8; BLOCK_SIZE],
    key_slice: &[u8],
    val: &[u8],
) -> bool {
    let is_leaf = page_is_leaf(data);
    let nk = page_num_keys(data);
    if nk + 1 >= MAX_KEYS {
        return false;
    }
    let dir_bytes = page_free_start(is_leaf, nk + 1) - page_free_start(is_leaf, nk);
    let cell_bytes = 3 + key_slice.len() + val.len();
    let needed = dir_bytes + cell_bytes;
    let avail = page_usable_free(data);
    avail >= needed + MAX_INSERT_BYTES
}

#[inline(always)]
fn page_append_slot(data: &mut [u8; BLOCK_SIZE], key_slice: &[u8], val: &[u8]) {
    let is_leaf = page_is_leaf(data);
    let nk = page_num_keys(data);
    let klen = key_slice.len();
    let vlen = val.len().min(VALUE_SIZE);
    let clen = 3 + klen + vlen;
    let fe = page_free_end(data);
    let new_fe = fe - clen;
    debug_assert!(new_fe >= page_free_start(is_leaf, nk + 1));

    data[new_fe] = klen as u8;
    data[new_fe + 1..new_fe + 3].copy_from_slice(&(vlen as u16).to_le_bytes());
    data[new_fe + 3..new_fe + 3 + klen].copy_from_slice(key_slice);
    data[new_fe + 3 + klen..new_fe + clen].copy_from_slice(&val[..vlen]);
    page_set_free_end(data, new_fe);

    let old_hb = page_heads_base(is_leaf, nk);
    let new_hb = page_heads_base(is_leaf, nk + 1);
    if new_hb != old_hb && nk > 0 {
        data.copy_within(old_hb..old_hb + nk * 4, new_hb);
    }
    let h32 = key_head32(key_slice);
    let ho = new_hb + nk * 4;
    data[ho..ho + 4].copy_from_slice(&h32.to_le_bytes());

    page_set_slot(data, is_leaf, nk, new_fe);
    page_set_num_keys(data, nk + 1);
}

#[inline(always)]
fn page_pop_last_slot(
    data: &mut [u8; BLOCK_SIZE],
    k_out: &mut [u8; KEY_SIZE],
    v_out: &mut [u8; VALUE_SIZE],
) -> (usize, usize) {
    let is_leaf = page_is_leaf(data);
    let nk = page_num_keys(data);
    debug_assert!(nk >= 2);
    let last_idx = nk - 1;
    let off = page_get_slot(data, is_leaf, last_idx);
    debug_assert_eq!(off, page_free_end(data));
    let (ck, cv) = page_cell(data, off);
    let klen = ck.len();
    let vlen = cv.len();
    k_out[..klen].copy_from_slice(ck);
    v_out[..vlen].copy_from_slice(cv);
    let clen = 3 + klen + vlen;

    data[off..off + clen].fill(0);
    page_set_free_end(data, off + clen);

    let old_hb = page_heads_base(is_leaf, nk);
    let new_hb = page_heads_base(is_leaf, last_idx);

    let slot_off = page_slot_off(is_leaf, last_idx);
    data[slot_off..slot_off + 2].fill(0);
    if new_hb != old_hb && last_idx > 0 {
        data.copy_within(old_hb..old_hb + last_idx * 4, new_hb);
    }
    data[new_hb + last_idx * 4..old_hb + nk * 4].fill(0);
    page_set_num_keys(data, last_idx);
    (klen, vlen)
}

#[inline(always)]
fn expand_key(kslice: &[u8]) -> [u8; KEY_SIZE] {
    let mut k = [0u8; KEY_SIZE];
    let n = kslice.len().min(KEY_SIZE);
    k[..n].copy_from_slice(&kslice[..n]);
    k
}

// ── Buffered Sequential NVMe Shard Sink ──────────────────────────────────────

struct NvmeShardSink<'a> {
    file: Option<&'a File>,
    shard_base_byte_offset: u64,
    shard_max_pages: u32,
    buf: Vec<u8>,
    buf_start_page: u32,
    buf_pages: u32,
}

impl<'a> NvmeShardSink<'a> {
    fn new(file: Option<&'a File>, shard_base_page: u64, shard_max_pages: u32) -> Self {
        Self {
            file,
            shard_base_byte_offset: STORAGE_BASE_LBA * SECTOR_SIZE
                + shard_base_page * BLOCK_SIZE as u64,
            shard_max_pages,
            buf: if file.is_some() {
                Vec::with_capacity(SINK_BUF_PAGES * BLOCK_SIZE)
            } else {
                Vec::new()
            },
            buf_start_page: 1,
            buf_pages: 0,
        }
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        if self.buf_pages == 0 {
            return Ok(());
        }
        if let Some(f) = self.file {
            let off = self.shard_base_byte_offset + (self.buf_start_page as u64) * BLOCK_SIZE as u64;
            write_all_at(f, &self.buf, off)?;
        }
        self.buf.clear();
        self.buf_start_page += self.buf_pages;
        self.buf_pages = 0;
        Ok(())
    }

    fn write_page(&mut self, page_id: u32, data: &[u8; BLOCK_SIZE]) -> io::Result<()> {
        if page_id > self.shard_max_pages {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!(
                    "K3 shard overflow: page_id={} exceeds target shard_size={}",
                    page_id, self.shard_max_pages
                ),
            ));
        }
        if self.file.is_some() {
            if self.buf_pages == 0 {
                self.buf_start_page = page_id;
            } else if page_id != self.buf_start_page + self.buf_pages {
                self.flush_buf()?;
                self.buf_start_page = page_id;
            }
            self.buf.extend_from_slice(data);
            self.buf_pages += 1;
            if self.buf_pages as usize >= SINK_BUF_PAGES {
                self.flush_buf()?;
            }
        }
        Ok(())
    }

    fn write_metadata(&mut self, root_page_id: u32, next_free_page: u32) -> io::Result<()> {
        self.flush_buf()?;
        if let Some(f) = self.file {
            let mut meta = [0u8; BLOCK_SIZE];
            meta[0..4].copy_from_slice(&BTREE_META_MAGIC.to_le_bytes());
            meta[4..8].copy_from_slice(&root_page_id.to_le_bytes());
            meta[8..12].copy_from_slice(&next_free_page.to_le_bytes());
            meta[12..16].copy_from_slice(&0u32.to_le_bytes()); // first_free_page = 0
            write_all_at(f, &meta, self.shard_base_byte_offset)?;
        }
        Ok(())
    }
}

// ── Streaming Rightmost-Spine B-Tree Builder ─────────────────────────────────

struct StreamingBTreeBuilder<'a> {
    sink: NvmeShardSink<'a>,
    next_page_id: u32,
    levels: Vec<[u8; BLOCK_SIZE]>,
    total_entries: u64,
    has_prev: bool,
    prev_key: [u8; KEY_SIZE],
}

impl<'a> StreamingBTreeBuilder<'a> {
    fn new(sink: NvmeShardSink<'a>) -> Self {
        let mut leaf = [0u8; BLOCK_SIZE];
        page_init(&mut leaf, true);
        Self {
            sink,
            next_page_id: 1,
            levels: vec![leaf],
            total_entries: 0,
            has_prev: false,
            prev_key: [0u8; KEY_SIZE],
        }
    }

    #[inline(always)]
    fn alloc_and_write_level(&mut self, level: usize) -> io::Result<u32> {
        let id = self.next_page_id;
        self.next_page_id += 1;
        self.sink.write_page(id, &self.levels[level])?;
        Ok(id)
    }

    #[inline]
    fn push(&mut self, kslice: &[u8], val: &[u8]) -> io::Result<()> {
        let expanded = expand_key(kslice);
        if self.has_prev && expanded <= self.prev_key {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Non-ascending key order during 16->64 split: prev={:02X?}, cur={:02X?}",
                    &self.prev_key[..8],
                    &expanded[..8]
                ),
            ));
        }
        self.prev_key = expanded;
        self.has_prev = true;
        self.total_entries += 1;

        if page_can_append_staying_nonfull(&self.levels[0], kslice, val) {
            page_append_slot(&mut self.levels[0], kslice, val);
            return Ok(());
        }

        let mut sep_k = [0u8; KEY_SIZE];
        let mut sep_v = [0u8; VALUE_SIZE];
        let (sep_klen, sep_vlen) = page_pop_last_slot(&mut self.levels[0], &mut sep_k, &mut sep_v);
        debug_assert!(!page_is_full(&self.levels[0]));

        let left_leaf_id = self.alloc_and_write_level(0)?;

        page_init(&mut self.levels[0], true);
        page_append_slot(&mut self.levels[0], kslice, val);

        self.promote(1, &sep_k[..sep_klen], &sep_v[..sep_vlen], left_leaf_id)
    }

    fn promote(
        &mut self,
        level: usize,
        sep_k: &[u8],
        sep_v: &[u8],
        left_child_id: u32,
    ) -> io::Result<()> {
        if level == self.levels.len() {
            let mut node = [0u8; BLOCK_SIZE];
            page_init(&mut node, false);
            page_set_child(&mut node, 0, left_child_id);
            page_append_slot(&mut node, sep_k, sep_v);
            self.levels.push(node);
            return Ok(());
        }

        if page_can_append_staying_nonfull(&self.levels[level], sep_k, sep_v) {
            let nk = page_num_keys(&self.levels[level]);
            page_set_child(&mut self.levels[level], nk, left_child_id);
            page_append_slot(&mut self.levels[level], sep_k, sep_v);
            return Ok(());
        }

        let mut up_k = [0u8; KEY_SIZE];
        let mut up_v = [0u8; VALUE_SIZE];
        let (up_klen, up_vlen) = page_pop_last_slot(&mut self.levels[level], &mut up_k, &mut up_v);
        debug_assert!(!page_is_full(&self.levels[level]));

        let upper_left_id = self.alloc_and_write_level(level)?;

        page_init(&mut self.levels[level], false);
        page_set_child(&mut self.levels[level], 0, left_child_id);
        page_append_slot(&mut self.levels[level], sep_k, sep_v);

        self.promote(level + 1, &up_k[..up_klen], &up_v[..up_vlen], upper_left_id)
    }

    fn finalize(mut self) -> io::Result<(u32, u32, u64)> {
        let mut child_id = self.alloc_and_write_level(0)?;
        for level in 1..self.levels.len() {
            let nk = page_num_keys(&self.levels[level]);
            page_set_child(&mut self.levels[level], nk, child_id);
            debug_assert!(!page_is_full(&self.levels[level]));
            child_id = self.alloc_and_write_level(level)?;
        }
        let next_free = self.next_page_id;
        self.sink.write_metadata(child_id, next_free)?;
        Ok((child_id, next_free, self.total_entries))
    }
}

// ── 3-Stripe Sequential VLog Writer (Exact Mirror of common/src/storage/vlog.rs) ──

#[inline(always)]
fn shard_to_stripe(k3_shard: usize) -> usize {
    if k3_shard < 21 {
        0
    } else if k3_shard < 42 {
        1
    } else {
        2
    }
}

struct VlogStripeWriter<'a> {
    stripe: usize,
    file: Option<&'a File>,
    base_byte_offset: u64,
    capacity_bytes: u64,
    write_pos: u64,
    buf_start_page: u64,
    buf: Vec<u8>,
    cur_page: [u8; BLOCK_SIZE],
    records: u64,
}

impl<'a> VlogStripeWriter<'a> {
    fn new(
        stripe: usize,
        file: Option<&'a File>,
        stripe_base_page: u64,
        per_stripe_pages: u64,
    ) -> Self {
        Self {
            stripe,
            file,
            base_byte_offset: STORAGE_BASE_LBA * SECTOR_SIZE + stripe_base_page * BLOCK_SIZE as u64,
            capacity_bytes: per_stripe_pages * BLOCK_SIZE as u64,
            write_pos: 0,
            buf_start_page: 0,
            buf: if file.is_some() {
                Vec::with_capacity(VLOG_BUF_PAGES * BLOCK_SIZE)
            } else {
                Vec::new()
            },
            cur_page: [0u8; BLOCK_SIZE],
            records: 0,
        }
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let pages = (self.buf.len() / BLOCK_SIZE) as u64;
        if let Some(f) = self.file {
            let off = self.base_byte_offset + self.buf_start_page * BLOCK_SIZE as u64;
            write_all_at(f, &self.buf, off)?;
        }
        self.buf.clear();
        self.buf_start_page += pages;
        Ok(())
    }

    fn push_full_page(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            self.buf.extend_from_slice(&self.cur_page);
            if self.buf.len() >= VLOG_BUF_PAGES * BLOCK_SIZE {
                self.flush_buf()?;
            }
        }
        self.cur_page.fill(0);
        Ok(())
    }

    #[inline]
    fn append_record(&mut self, hash_bytes: &[u8], payload: &[u8]) -> io::Result<Option<u64>> {
        if payload.is_empty() || payload.len() > VLOG_MAX_PAYLOAD_BYTES {
            return Ok(None);
        }
        let rec_len = VLOG_RECORD_HDR_BYTES + payload.len();
        let mut pos = self.write_pos;
        let in_page = (pos & 4095) as usize;
        if in_page + rec_len > BLOCK_SIZE {
            // Pad remainder of current 4 KB page with 0 and flush it.
            self.cur_page[in_page..BLOCK_SIZE].fill(0);
            self.push_full_page()?;
            pos = ((pos / BLOCK_SIZE as u64) + 1) * BLOCK_SIZE as u64;
        }
        if pos + rec_len as u64 > self.capacity_bytes {
            return Ok(None);
        }

        let off = (pos & 4095) as usize;
        self.cur_page[off] = payload.len() as u8;
        self.cur_page[off + 1] = VLOG_RECORD_MAGIC;
        self.cur_page[off + 2] = hash_bytes[0];
        self.cur_page[off + 3] = hash_bytes[1];
        self.cur_page[off + 4..off + rec_len].copy_from_slice(payload);

        self.write_pos = pos + rec_len as u64;
        self.records += 1;

        if (self.write_pos & 4095) == 0 {
            self.push_full_page()?;
        }

        let packed = ((self.stripe as u64 & 0xFF) << 56) | (pos & 0x00FF_FFFF_FFFF_FFFF);
        Ok(Some(packed))
    }

    fn finish(&mut self) -> io::Result<u64> {
        if (self.write_pos & 4095) != 0 {
            let in_page = (self.write_pos & 4095) as usize;
            self.cur_page[in_page..BLOCK_SIZE].fill(0);
            self.push_full_page()?;
        }
        self.flush_buf()?;
        Ok(self.write_pos)
    }
}

// ── In-Order DFS Traversal of a Source 16-Shard RV2 B-Tree in RAM ────────────

fn walk_rv2_btree<F>(
    shard_bytes: &[u8],
    num_pages: u32,
    page_id: u32,
    depth: usize,
    visit: &mut F,
) -> io::Result<()>
where
    F: FnMut(&[u8], &[u8]) -> io::Result<()>,
{
    if page_id == 0 || page_id >= num_pages {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Out-of-bounds RV2 B-Tree page_id={} (shard has {} pages)",
                page_id, num_pages
            ),
        ));
    }
    if depth > 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RV2 B-Tree recursion depth exceeded 16 (possible cycle)",
        ));
    }
    let off = (page_id as usize) * BLOCK_SIZE;
    let page: &[u8; BLOCK_SIZE] = shard_bytes[off..off + BLOCK_SIZE].try_into().unwrap();
    let is_leaf = page_is_leaf(page);
    let nk = page_num_keys(page);

    if is_leaf {
        for i in 0..nk {
            let slot_off = page_get_slot(page, true, i);
            let (k, v) = page_cell(page, slot_off);
            visit(k, v)?;
        }
    } else {
        for i in 0..nk {
            let child = page_get_child(page, i);
            walk_rv2_btree(shard_bytes, num_pages, child, depth + 1, visit)?;
            let slot_off = page_get_slot(page, false, i);
            let (k, v) = page_cell(page, slot_off);
            visit(k, v)?;
        }
        let right_child = page_get_child(page, nk);
        walk_rv2_btree(shard_bytes, num_pages, right_child, depth + 1, visit)?;
    }
    Ok(())
}

// ── Main 16 -> 64 Conversion Routine ─────────────────────────────────────────

pub fn run_convert_16_to_64(
    snap_path: &Path,
    nvme_path: &Path,
    hdr: &SnapshotHeader,
    snap_file: &File,
    include_wallets: bool,
    no_vlog: bool,
    dry_run: bool,
) -> io::Result<()> {
    let t0 = Instant::now();
    let snap_len = snap_file.metadata()?.len();
    let mut total_src_pages = 0u64;
    for s in &hdr.shards[..SOURCE_SHARDS] {
        total_src_pages += s.next_free_page as u64;
    }

    let nvme_file = if dry_run {
        None
    } else {
        verify_target_not_mounted(nvme_path)?;
        Some(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(nvme_path)?,
        )
    };

    // Determine target NVMe geometry (exact mirror of K3 `common/src/storage/mod.rs::init_shards`).
    // In dry-run mode without a device, simulate a 1 TB NVMe (1,000 GB).
    let dev_bytes = if let Some(ref nvme) = nvme_file {
        query_device_or_file_bytes(nvme)?
    } else if nvme_path.exists() {
        File::open(nvme_path)
            .and_then(|f| query_device_or_file_bytes(&f))
            .unwrap_or(1_000_204_886_016)
    } else {
        1_000_204_886_016
    };

    let total_sectors = dev_bytes / SECTOR_SIZE;
    if total_sectors <= STORAGE_BASE_LBA + 262_144 * 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Target NVMe is too small for SHARDSH5 ({} bytes)", dev_bytes),
        ));
    }
    let total_pages = ((total_sectors - STORAGE_BASE_LBA) / 8) as usize;
    let use_vlog = !no_vlog && hdr.cached_pruned == 0 && total_pages >= 512;
    let vlog_pages = if use_vlog {
        ((total_pages / 2) / VLOG_STRIPES) * VLOG_STRIPES
    } else {
        0
    };
    let rem_pages = total_pages - vlog_pages;
    let wal_pages = std::cmp::min(WAL_PAGES_V5, (rem_pages / 8) & !1);
    let shard_size = (rem_pages - 1 - wal_pages) / SHARD_COUNT - 1;
    let wal_base = 1 + SHARD_COUNT * (shard_size + 1);
    let vlog_base = wal_base + wal_pages;
    let per_stripe_pages = (vlog_pages / VLOG_STRIPES) as u64;

    println!("==================================================================");
    println!(" Barely-Nano 16-Shard RV2 -> 64-Shard K3 (SHARDSH5) Converter");
    println!("==================================================================");
    println!("  Snapshot In   : {} ({:.2} GiB, 16 shards)", snap_path.display(), snap_len as f64 / (1024.0 * 1024.0 * 1024.0));
    println!("  Target NVMe   : {} ({:.2} GiB)", nvme_path.display(), dev_bytes as f64 / (1024.0 * 1024.0 * 1024.0));
    println!(
        "  Ledger Counts : accounts={} | blocks={} | confirmed={} | pruned={}",
        hdr.cached_accounts, hdr.cached_blocks, hdr.cached_confirmed, hdr.cached_pruned
    );
    println!(
        "  Source Pages  : {} pages across 16 shards ({:.2} GiB)",
        total_src_pages,
        (total_src_pages as f64 * 4096.0) / (1024.0 * 1024.0 * 1024.0)
    );
    println!(
        "  Target Layout : SHARDSH5 | 64 shards x {} pg ({:.2} GiB/shard) | WAL {} MiB | VLog {}",
        shard_size,
        (shard_size as f64 * 4096.0) / (1024.0 * 1024.0 * 1024.0),
        (wal_pages * 4) / 1024,
        if use_vlog {
            format!("3 stripes x {:.2} GiB", (per_stripe_pages as f64 * 4096.0) / (1024.0 * 1024.0 * 1024.0))
        } else {
            "DISABLED (inline B-Tree)".to_string()
        }
    );
    println!("  Mode          : {}", if dry_run { "DRY RUN (full verify & build, no disk writes)" } else { "LIVE WRITE TO NVMe" });
    println!("------------------------------------------------------------------");

    // [1/4] Verify & copy 64 MB BlockBloom filter verbatim
    if (hdr.flags & FLAG_HAS_BLOOM) != 0 && hdr.bloom_len == (BLOCK_SIZE + BLOOM_BYTES) as u64 {
        print!("[1/4] Verifying & copying 64 MB BlockBloom filter... ");
        io::stdout().flush().ok();
        let mut bloom_hdr = [0u8; BLOCK_SIZE];
        read_exact_at(snap_file, &mut bloom_hdr, hdr.bloom_offset)?;
        let mut h = hash_bytes(&bloom_hdr, CHECKSUM_SEED);

        let mut chunk = vec![0u8; IO_CHUNK_BYTES];
        let mut remaining = BLOOM_BYTES;
        let mut src_off = hdr.bloom_offset + BLOCK_SIZE as u64;
        let mut dst_off = BLOOM_DATA_LBA * SECTOR_SIZE;
        while remaining > 0 {
            let n = remaining.min(IO_CHUNK_BYTES);
            read_exact_at(snap_file, &mut chunk[..n], src_off)?;
            h = hash_bytes(&chunk[..n], h);
            if let Some(ref nvme) = nvme_file {
                write_all_at(nvme, &chunk[..n], dst_off)?;
            }
            src_off += n as u64;
            dst_off += n as u64;
            remaining -= n;
        }
        if h != hdr.bloom_checksum {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Bloom filter checksum mismatch! Expected 0x{:016X}, got 0x{:016X}",
                    hdr.bloom_checksum, h
                ),
            ));
        }
        if let Some(ref nvme) = nvme_file {
            write_all_at(nvme, &bloom_hdr, BLOOM_HEADER_LBA * SECTOR_SIZE)?;
        }
        println!("OK (checksum verified)");
    } else {
        println!("[1/4] Snapshot has no BlockBloom filter; K3 will rebuild on boot.");
    }

    // Optional wallet restore
    if include_wallets && (hdr.flags & FLAG_HAS_WALLETS) != 0 && hdr.wallet_len > 0 {
        print!("      Verifying & restoring 16.25 MB hardware wallet partition... ");
        io::stdout().flush().ok();
        let wlen = hdr.wallet_len as usize;
        let mut wbuf = vec![0u8; wlen];
        read_exact_at(snap_file, &mut wbuf, hdr.wallet_offset)?;
        let actual = hash_bytes(&wbuf, CHECKSUM_SEED);
        if actual != hdr.wallet_checksum {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Wallet checksum mismatch! Expected 0x{:016X}, got 0x{:016X}",
                    hdr.wallet_checksum, actual
                ),
            ));
        }
        if let Some(ref nvme) = nvme_file {
            let expected_bytes = WALLET_TOTAL_PAGES * BLOCK_SIZE;
            if wlen != expected_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Unexpected wallet size {} (expected {})", wlen, expected_bytes),
                ));
            }
            write_all_at(nvme, &wbuf, WALLET_STORAGE_LBA * SECTOR_SIZE)?;
        }
        println!("OK");
    }

    // [2/4] Initialize 3-stripe VLog writers
    let mut vlog_writers = [
        VlogStripeWriter::new(0, nvme_file.as_ref(), vlog_base as u64, per_stripe_pages),
        VlogStripeWriter::new(
            1,
            nvme_file.as_ref(),
            vlog_base as u64 + per_stripe_pages,
            per_stripe_pages,
        ),
        VlogStripeWriter::new(
            2,
            nvme_file.as_ref(),
            vlog_base as u64 + 2 * per_stripe_pages,
            per_stripe_pages,
        ),
    ];

    // [3/4] Stream-convert each of the 16 RV2 shards -> 4 K3 shards
    println!("[2/4] Converting 16 RV2 shards -> 64 K3 shards (strict 1-to-4 key-order split)...");
    let mut src_buf: Vec<u8> = Vec::new();
    let mut total_entries = 0u64;
    let mut total_k3_pages = 0u64;
    let mut table_counts = [0u64; 16];
    let mut vlog_offloaded = 0u64;
    let mut blocks_inline = 0u64;

    for rv2_shard in 0..SOURCE_SHARDS {
        let st = Instant::now();
        let entry = hdr.shards[rv2_shard];
        let num_pages = entry.next_free_page;
        let shard_bytes_len = (num_pages as usize) * BLOCK_SIZE;

        // Resize & sequentially read entire RV2 shard in 16 MB chunks while computing checksum
        src_buf.resize(shard_bytes_len, 0);
        let mut h = CHECKSUM_SEED;
        let mut pos = 0usize;
        while pos < shard_bytes_len {
            let n = (shard_bytes_len - pos).min(IO_CHUNK_BYTES);
            read_exact_at(snap_file, &mut src_buf[pos..pos + n], entry.file_offset + pos as u64)?;
            h = hash_bytes(&src_buf[pos..pos + n], h);
            pos += n;
        }
        if h != entry.checksum {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "RV2 Shard {} checksum mismatch! Expected 0x{:016X}, got 0x{:016X}",
                    rv2_shard, entry.checksum, h
                ),
            ));
        }

        // Prepare 4 K3 StreamingBTreeBuilders for shards `4*rv2_shard .. 4*rv2_shard + 4`
        let base_k3 = rv2_shard * 4;
        let mut builders = [
            StreamingBTreeBuilder::new(NvmeShardSink::new(
                nvme_file.as_ref(),
                (1 + (base_k3 + 0) * (shard_size + 1)) as u64,
                shard_size as u32,
            )),
            StreamingBTreeBuilder::new(NvmeShardSink::new(
                nvme_file.as_ref(),
                (1 + (base_k3 + 1) * (shard_size + 1)) as u64,
                shard_size as u32,
            )),
            StreamingBTreeBuilder::new(NvmeShardSink::new(
                nvme_file.as_ref(),
                (1 + (base_k3 + 2) * (shard_size + 1)) as u64,
                shard_size as u32,
            )),
            StreamingBTreeBuilder::new(NvmeShardSink::new(
                nvme_file.as_ref(),
                (1 + (base_k3 + 3) * (shard_size + 1)) as u64,
                shard_size as u32,
            )),
        ];

        let mut shard_entries = 0u64;
        let mut body_buf = [0u8; 272];
        let mut ref_buf = [0u8; 41];

        walk_rv2_btree(&src_buf, num_pages, entry.root_page_id, 0, &mut |k, v| {
            let k3_shard = if k.len() >= 2 { (k[1] >> 2) as usize } else { 0 };
            let sub = k3_shard.checked_sub(base_k3).filter(|&x| x < 4).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Key in RV2 shard {} mapped to K3 shard {} (expected {}..{})",
                        rv2_shard,
                        k3_shard,
                        base_k3,
                        base_k3 + 4
                    ),
                )
            })?;

            let tid = k[0] as usize;
            if tid < table_counts.len() {
                table_counts[tid] += 1;
            }
            shard_entries += 1;

            if use_vlog && k[0] == TABLE_BLOCKS && k.len() >= 33 && !v.is_empty() && (v[0] & COMPACT_BLOCK_TAG) != 0 {
                let has_succ = (v[0] & COMPACT_HAS_SUCCESSOR) != 0;
                let (body_len, succ_opt) = if has_succ && v.len() >= 33 {
                    let blen = v.len() - 32;
                    body_buf[0] = v[0] & !COMPACT_HAS_SUCCESSOR;
                    body_buf[1..blen].copy_from_slice(&v[1..blen]);
                    (blen, Some(&v[blen..v.len()]))
                } else if !has_succ {
                    let blen = v.len();
                    body_buf[..blen].copy_from_slice(v);
                    (blen, None)
                } else {
                    (0, None)
                };

                if body_len > 0 && body_len <= VLOG_MAX_PAYLOAD_BYTES {
                    let stripe = shard_to_stripe(k3_shard);
                    if let Some(vlog_addr) =
                        vlog_writers[stripe].append_record(&k[1..33], &body_buf[..body_len])?
                    {
                        let rlen = if let Some(succ) = succ_opt {
                            ref_buf[0] = 0xC0;
                            ref_buf[1..9].copy_from_slice(&vlog_addr.to_le_bytes());
                            ref_buf[9..41].copy_from_slice(succ);
                            41
                        } else {
                            ref_buf[0] = 0x80;
                            ref_buf[1..9].copy_from_slice(&vlog_addr.to_le_bytes());
                            9
                        };
                        vlog_offloaded += 1;
                        return builders[sub].push(k, &ref_buf[..rlen]);
                    }
                }
                blocks_inline += 1;
            } else if k[0] == TABLE_BLOCKS {
                blocks_inline += 1;
            }

            builders[sub].push(k, v)
        })?;

        let mut k3_pages_4 = 0u64;
        for b in builders {
            let (_root, next_free, _cnt) = b.finalize()?;
            k3_pages_4 += next_free as u64;
        }
        total_entries += shard_entries;
        total_k3_pages += k3_pages_4;

        println!(
            "  RV2 Shard {:2}/16 -> K3 Shards {:2}..={:2} | {:10} entries | {:7} src pg -> {:7} K3 pg ({:.1}s)",
            rv2_shard + 1,
            base_k3,
            base_k3 + 3,
            shard_entries,
            num_pages,
            k3_pages_4,
            st.elapsed().as_secs_f64()
        );
    }

    // [3/4] Finish & flush all 3 VLog stripes
    let mut vlog_pos = [0u64; VLOG_STRIPES];
    if use_vlog {
        for s in 0..VLOG_STRIPES {
            vlog_pos[s] = vlog_writers[s].finish()?;
        }
        println!(
            "[3/4] Flushed 3-Stripe VLog: stripe0={:.2} GiB ({} recs) | stripe1={:.2} GiB ({} recs) | stripe2={:.2} GiB ({} recs)",
            vlog_pos[0] as f64 / (1024.0 * 1024.0 * 1024.0),
            vlog_writers[0].records,
            vlog_pos[1] as f64 / (1024.0 * 1024.0 * 1024.0),
            vlog_writers[1].records,
            vlog_pos[2] as f64 / (1024.0 * 1024.0 * 1024.0),
            vlog_writers[2].records,
        );
    } else {
        println!("[3/4] VLog disabled (all blocks stored inline in 64 B-Tree shards).");
    }

    // [4/4] Clear WAL area headers & commit SHARDSH5 master header at Page 0
    if let Some(ref nvme) = nvme_file {
        print!("[4/4] Clearing WAL headers and committing SHARDSH5 master header... ");
        io::stdout().flush().ok();

        let mut existing_hdr = [0u8; BLOCK_SIZE];
        let _ = read_exact_at(nvme, &mut existing_hdr, STORAGE_BASE_LBA * SECTOR_SIZE);
        let existing_epoch = u64::from_le_bytes(existing_hdr[24..32].try_into().unwrap());
        let new_epoch = existing_epoch.wrapping_add(1).max(1);

        let zero = [0u8; BLOCK_SIZE];
        let wal_a_off = STORAGE_BASE_LBA * SECTOR_SIZE + (wal_base as u64) * BLOCK_SIZE as u64;
        let wal_b_off =
            STORAGE_BASE_LBA * SECTOR_SIZE + ((wal_base + wal_pages / 2) as u64) * BLOCK_SIZE as u64;
        write_all_at(nvme, &zero, wal_a_off)?;
        write_all_at(nvme, &zero, wal_b_off)?;

        let mut h = [0u8; BLOCK_SIZE];
        h[0..8].copy_from_slice(&STORAGE_MAGIC_V5.to_le_bytes());
        h[8..16].copy_from_slice(&(shard_size as u64).to_le_bytes());
        h[16..20].copy_from_slice(&(SHARD_COUNT as u32).to_le_bytes());
        h[24..32].copy_from_slice(&new_epoch.to_le_bytes());
        h[32..40].copy_from_slice(&(wal_base as u64).to_le_bytes());
        h[40..48].copy_from_slice(&(wal_pages as u64).to_le_bytes());
        h[48..56].copy_from_slice(&(vlog_base as u64).to_le_bytes());
        h[56..64].copy_from_slice(&(vlog_pages as u64).to_le_bytes());
        h[64..72].copy_from_slice(&vlog_pos[0].to_le_bytes());
        h[72..80].copy_from_slice(&vlog_pos[1].to_le_bytes());
        h[80..88].copy_from_slice(&vlog_pos[2].to_le_bytes());
        write_all_at(nvme, &h, STORAGE_BASE_LBA * SECTOR_SIZE)?;
        nvme.sync_all()?;
        println!("OK (wal_epoch={})", new_epoch);
    } else {
        println!("[4/4] [DRY RUN] Conversion verified cleanly! Target NVMe was not modified.");
    }

    let vlog_total_gib =
        (vlog_pos[0] + vlog_pos[1] + vlog_pos[2]) as f64 / (1024.0 * 1024.0 * 1024.0);
    let btree_gib = (total_k3_pages as f64 * 4096.0) / (1024.0 * 1024.0 * 1024.0);
    println!("==================================================================");
    println!(
        " DONE in {:.1}s | Total Entries: {} | K3 B-Tree: {:.2} GiB ({} pg) | VLog: {:.2} GiB",
        t0.elapsed().as_secs_f64(),
        total_entries,
        btree_gib,
        total_k3_pages,
        vlog_total_gib
    );
    println!(
        " Tables: accounts={} | blocks={} (vlog={}, inline={}) | conf={} | pruned={} | pending={} | rep_weights={} | version={}",
        table_counts[1],
        table_counts[2],
        vlog_offloaded,
        blocks_inline,
        table_counts[3],
        table_counts[5],
        table_counts[7],
        table_counts[12],
        table_counts[11]
    );
    println!("==================================================================");
    Ok(())
}
