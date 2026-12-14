# OrangePi RV2 (`no_std`) Stress Test & Throughput Report

## 1. Overview & Test Environment

This report documents the network ingestion, cryptographic verification, and sharded ledger commit throughput of the bare-metal `no_std` Nano node running directly on the **OrangePi RV2** hardware platform.

### Hardware & Runtime Configuration
- **SoC:** SpacemiT K1 / Ky X1 (`8 × X60` 64-bit RISC-V harts @ 1.6 GHz, `RV64GC` + Vector `V` 256-bit (`+zvl256b`, `DLEN=128`) + Bitmanip `Zba/Zbb/Zbc/Zbs` + Conditional ops `Zicond` + Cache/Pause ops `Zicbom/Zicboz/Zicbop/Zihintpause`).
- **Cache Hierarchy & 8-Hart Cluster Topology:** `32 KB` L1-I + `32 KB` L1-D per hart; **two 4-core clusters** with **`512 KB` shared L2 cache per cluster** (no L3 cache):
  - **Cluster 0 (Harts 0–3 — Ingress, Pre-Verification & Vote Ingestion):**
    - **Hart 0 (`VoteProc`):** `vote_cache_processor`, 4-way RVV batched `vote_processor` + `VoteApplier::vote_batch`, `vote_rebroadcaster`, async executor tasks, and 32-sig batched Ed25519 pre-verification (`help_verify_multi(8)`).
    - **Hart 1 (`Maint+Net`):** `smoltcp` polling (`128 KB` peering RX window, `64 KB` async TCP read chunks, `EMAC0` hardware MAC sync + per-descriptor U-Boot DMA TX ring), RPC (`7076`), WS (`7078`), Dashboard (`7080`), `!net_active` Ed25519 signature + `MessageProcessor` helper, watchdog.
    - **Hart 2 (`Crypto-1`):** 4-way RVV Blake2b + `4,096`-slot (`512 × 8`) hazard-pointer `HeapCombArena` Ed25519 `SignatureChecker` (`help_verify_multi(16)`), `VoteProcessor::help_verify`, paced `MessageProcessor` (`512`-msg batch, `65,536` queue, 64-shard `NetworkFilter`, 4-way `Publish(State)` deserializer), cooperative PoW & deferred drop helper.
    - **Hart 3 (`Crypto-2`):** Symmetric with Hart 2 inside Cluster 0's shared `512 KB` L2 cache.
  - **Cluster 1 (Harts 4–7 — Consensus & 3-Stripe Parallel DAG Ledger Storage):**
    - **Hart 4 (`Consensus` + `Ledger-C` Backup):** `aec_voter` & `aec_ticker` (`300 ms` ticks), `election_schedulers`, `request_aggregator`, `vote_generators`, `Ledger-C` Stripe 2 (`Shards 11–15`) helper (`try_run_ledger_c_job`), async executor tasks, deferred batch drop helper.
    - **Hart 5 (`Ledger-B`):** Parallel Stripe 1 (`Shards 5–10`) read prefetching, multi-hop DAG `BlockValidator` + `BlockInserter`, indexed sorted B-Tree flushes, parallel WAL staging & clean/trim (`8–15`), `unchecked` dependency drain.
    - **Hart 6 (`Ledger-A`):** Parallel Stripe 0 (`Shards 0–4`) read prefetching, multi-hop DAG `BlockValidator` + `BlockInserter`, indexed sorted B-Tree flushes, `500 ms` burst-hysteresis WAL coordinator, `confirming_set`.
    - **Hart 7 (`Storage+Mon` + `Ledger-C` Primary):** Parallel Stripe 2 (`Shards 11–15`) read prefetching, DAG validation & B-Tree flushes (`try_run_ledger_c_job`), asynchronous NVMe WAL + sorted B-Tree home-page DMA flusher (`try_run_wal_bg_flush`), online weight calculation, NVMe Free-List / Buffer Pool GC (`trim_excess()`), I2C OLED, telemetry.
- **Memory:** `8 GB` LPDDR4X (`~1.45 GB` O(1) `BuddySlabAllocator` heap in DRAM Bank 0 [`common/src/buddy_alloc.rs`: 6 per-class cache-line-aligned slabs `64–2048 B` + 4 KB-page O(1) Buddy Allocator with `u32` `ctz` bitmask and 1 B/page coalescing table] incl. `48.5 MiB` `4,096`-slot `HeapCombArena` + `.bss` 8-way RVV `VLEN=256` hot caches (`HOT_ACCOUNTS`, `HOT_BLOCKS`, `HOT_PENDING`, `HOT_CONF_HEIGHT`, `HOT_REP_WEIGHTS`) + **`5.00 GiB` (`5,120 MB`) B-Tree Buffer Pool** in High DRAM Bank 1 with `50%` (`40,960` pages/shard) dirty-coalesce watermark and crash-safe atomic WAL checkpoints).
- **Storage:** `1 TB` NVMe SSD driven by a **bare-metal 4-queue (`QD=64`) PCIe NVMe PRP driver** (`BAR0 = 0x90400000`, `Queues 0–2` dedicated lock-free per Cluster-1 stripe for `QD <= 63` non-contiguous 4 KB scatter leaf prefetches + `Queue 3` dedicated to background Hart 7 WAL/home-page DMA writes + `NVME_CMD_FLUSH` barriers, `Zicbom` cache maintenance, `16` Slotted-Page B-Tree shards with RVV 1.0 SoA 32-bit key-head search, `64 MB` `BlockBloomFilter`, and 8-way RVV `.bss` hot caches).
- **Workload (`tools/nano-stress`):** Chained 216-byte `StateBlock`s (`send`/`receive` pairs) across `10`–`256` active accounts streamed over a direct Gigabit Ethernet link (`10.10.10.1` <-> `10.10.10.2:7075`) with full `NanoDevNetwork` PoW validation (`0xffc0000000000000`), full Ed25519 signature verification, 3-stripe parallel DAG validation, sharded B-Tree ledger insertion, and crash-safe atomic WAL checkpointing.

---

## 2. Peak, Burst & 1-Hour Endurance Throughput Summary (`BuddySlabAllocator`)

> [!IMPORTANT]
> **Key Throughput Benchmarks (`1 → 33,170,001` Blocks Verified, `0` Unchecked, `0` Stalls):**
> - **O(1) `BuddySlabAllocator` Heap Stability (`1 → 33.17M` Blocks, `1h+` Continuous Load):** Replacing `linked_list_allocator::LockedHeap` with `common/src/buddy_alloc.rs` eliminated O(H) free-list fragmentation stalls and kept `heap_used_mb` bounded at **`267 – 292 MB`** (`1,167 MB` free, `slab_cached_mb = 0–2 MB`) across `33,170,001` blocks, while cutting Cluster-1 `lprof_validate_ms` to **`1.64 – 1.66 µs/blk` (`-40.3%`)**, `prof_post_ms` to **`0.75 – 1.06 µs/blk` (`-21.1%`)**, and 1-hour out-of-core `prof_ledger_ms` to **`29.75 µs/blk` (`-32.4%` vs `44.01 µs/blk`)**.
> - **Peak 10,000-Block TCP Burst Ingress Rate (`--rate 0`):** **`171,978.1 – 178,533.5 blocks/second`** (`10,000` blocks streamed in **`56.01 – 58.15 ms`**; `100k` 10-account stream **`84,300.0 bps`** in `1.19s`).
> - **Peak 10,000-Block Cold Commit Rate (`1 → 10,001`, 256 Accounts @ `--rate 0`):** **`23,944.1 blocks/second`** (`417.64 ms` wall time, **`24,875.6 bps`** active pipeline rate, `0` WAL checkpoints, `heap_used_mb = 235 MB` flat).
> - **Peak 100,000-Block End-to-End Commit Rate (`10k → 110k`, 10 Accounts @ `--rate 0`):** **`19,149.2 blocks/second`** (`5.22s` wall time incl. `28` live atomic WAL checkpoints; **`38,314.2 bps`** Cluster-1 active pipeline rate = `2,610 ms`, `val = 2.00 µs/blk`, `post = 0.86 µs/blk`).
> - **Peak 100,000-Block 256-Account Commit Rate (`110k → 210k`, 256 Accounts @ `--rate 0`):** **`13,066.5 blocks/second`** (`7.65s` wall time incl. `49` live atomic WAL checkpoints; **`51,098.6 bps`** Cluster-1 active pipeline rate = `1,957 ms`, `val = 1.21 µs/blk`, `post = 0.77 µs/blk`).
> - **Sustained 900,000-Block Multi-Burst (`210,001 → 1,110,001`, 3×300k @ `--rate 0`):** **`12,578.6 blocks/second`** end-to-end (`71.55s` wall time including `431` continuous crash-safe atomic WAL checkpoints) and **`63,140.2 bps`** Cluster-1 active pipeline rate (`14,254 ms`), averaging **`1.66 µs/blk`** 3-stripe DAG validation, **`9.36 µs/blk`** B-Tree insert, **`0.75 µs/blk`** post-processing, and **`0` NVMe read misses**.
> - **1-Hour Unthrottled Continuous Endurance Test (`1,120,001 → 33,070,001` Blocks, `3,600.6s`, 256 Accounts @ `--rate 0`):** **`+31,950,000` blocks** committed (**`+3.575M` / `+12.6%` more blocks** than the previous `28.375M` 1-hour record; **`9.65×`** the initial `3.31M` baseline; `0` unchecked, `0` stalls, `0` drops) at **`8,873.5 bps`** cumulative 1-hour average (`10,672 bps` in-DRAM → `9,548 – 10,020 bps` crossing `5.00 GiB` → `7,249 – 8,873 bps` at `3.56×` RAM) as the 16-shard B-Tree grew to **`18,669,884 KB` (`17.80 GiB` — `3.56×` the `5.00 GiB` DRAM Bank 1 Buffer Pool)**, servicing **`23,124,556` live NVMe 4 KB reads (`88.21 GiB` @ `24.28 µs/read`)** and **`20,024` crash-safe WAL checkpoints** (`80,112,855` WAL pages == `80,112,855` applied home pages = `611.92 GiB` written on `Queue 3`) with `db_cache_mb` pinned at **`5,120 MB`** and `heap_used_mb` bounded at **`267 – 292 MB` (`slab_cached_mb = 0 MB`)**.
> - **Out-of-Core Post-1h `100,000`-Block Burst (`33.07M → 33.17M` @ `17.86 GiB` DB = `3.57×` RAM, 256 Accounts @ `--rate 0`):** **`8,902.6 blocks/second`** end-to-end (`11.23s` wall time incl. `65` WAL checkpoints / `8,769 ms` `wal_ckpt_ms`) and **`27,404.8 bps`** Cluster-1 active pipeline rate (`3,649 ms`, `val = 1.10 µs/blk`, `post = 0.95 µs/blk`), servicing **`147,859` random 4 KB NVMe reads in `2,646 ms` device time (`17.90 µs/read`)** with `0` unchecked.
> - **Note on Continuous Atomic WAL Scheduling (`49c5093a`):** Between the Phase 5B baseline and this `BuddySlabAllocator` run, commit `49c5093a` enabled continuous `has_more_dirty()` non-blocking atomic WAL checkpoints during active bursts (for crash-safe recovery). This caused `431` WAL checkpoints (`~20.8s` `wal_ckpt_ms` per `300k` burst, `2.51` WAL pages/block) during the short unlimited bursts, lowering E2E burst wall-clock rates compared to deferred-WAL bursts (`28.6k → 12.6k bps`) even though Cluster-1's pure active pipeline (`sig + ledger + post`) accelerated significantly (`29.2k → 63.1k bps`).

### 300,000-Block High-Rate Burst Matrix (`210,001 → 1,110,001` @ Unlimited `--rate 0`)

Executed sequentially in 300,000-block unlimited bursts across 10 active accounts over direct Gigabit Ethernet (`--target 10.10.10.2:7075 --rpc http://10.10.10.2:7076 --network dev --blocks 300000 --accounts 10 --rate 0`):

| Burst Run | Blocks Sent | Ledger Range | Target Send Rate | Measured TCP Stream Rate (Time) | Active Pipeline Time (`Rate`) | WAL Ckpts (`wal_ckpt_ms`) | End-to-End Wall Time | Unchecked Delta | End-to-End Commit Rate |
| :--- | ---: | :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **300k Burst #1** | `300,000` | `210,001 → 510,001` | `UNLIMITED` | **`24,735.6 bps`** (`12.13s`) | **`4,762 ms`** (`62,998.7 bps`) | `143` (`20,842 ms`) | **`23.40s`** | `+0` | **`12,818.1 bps`** |
| **300k Burst #2** | `300,000` | `510,001 → 810,001` | `UNLIMITED` | **`24,624.2 bps`** (`12.18s`) | **`4,652 ms`** (`64,488.4 bps`) | `144` | **`23.87s`** | `+0` | **`12,565.8 bps`** |
| **300k Burst #3** | `300,000` | `810,001 → 1,110,001` | `UNLIMITED` | **`24,604.3 bps`** (`12.19s`) | **`4,840 ms`** (`61,983.5 bps`) | `144` | **`24.28s`** | `+0` | **`12,356.2 bps`** |
| **Cumulative (900k)** | **`900,000`** | **`210,001 → 1,110,001`** | `UNLIMITED` | **`24,657.5 bps`** (`36.50s`) | **`14,254 ms`** (**`63,140.2 bps`**) | **`431`** | **`71.55s`** | **`+0`** | **`12,578.6 bps`** |

### 1-Hour (`3,600.6s`) Unthrottled Continuous Endurance Profile (`1,120,001 → 33,070,001` Blocks / `17.80 GiB` DB)

Unthrottled 1-hour continuous stress stream (`--duration 3600 --batch-size 1000 --accounts 256 --rate 0`) starting immediately after the `1.12M` burst campaign and growing the 16-shard B-Tree to **`3.56×` the `5.00 GiB` DRAM Bank 1 Buffer Pool** (`18,669,884 KB` / `17.80 GiB`) on `BuddySlabAllocator` + the bare-metal 4-queue (`QD=64`) PCIe NVMe driver:

| Elapsed Time | Ledger Blocks | 30s Window `bps` | Cumulative `avg bps` | `DB` Size (`MB` / `GiB`) | `Cache` Resident (`5,120 MB` Pool) | `BPM` Misses (`bpm_miss_n`) | `WAL` Ckpts | `Heap` Used (`1.45 GB` Pool) | Unchecked |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `0s` *(Start)* | `1,120,001` | — | — | `620 MB` (`0.61 GiB`) | `620 MB` (`100%`) | `1` | `522` | `256 MB` | `0` |
| `60s` (`1m`) | `1,761,313` | `10,732.6 bps` | `10,672.4 bps` | `919 MB` | `919 MB` (`100%`) | `1` | `902` | `273 MB` | `0` |
| `300s` (`5m`) | `4,296,734` | `10,471.5 bps` | `10,560.4 bps` | `2,316 MB` (`2.26 GiB`) | `2,316 MB` (`100%`) | `1` | `2,444` | `268 MB` | `0` |
| `602s` (`10m`) | `7,421,032` | `9,895.5 bps` | `10,466.4 bps` | `4,029 MB` (`3.93 GiB`) | `4,029 MB` (`100%`) | `1` | `4,347` | `278 MB` | `0` |
| **`782s` (`13m`)** | **`9,269,217`** | **`9,899.0 bps`** | **`10,408.7 bps`** | **`5,065 MB` (`4.95 GiB`)** | **`5,065 MB` (`98.9%`)** | **`11`** | `5,486` | `279 MB` | `0` |
| **`812s` (`13.5m`)** | **`9,558,246`** | **`9,616.7 bps`** | **`10,379.4 bps`** | **`5,223 MB` (`5.10 GiB`)** | **`5,120 MB` (`Cap`)** | **`7,730`** | `5,665` | `278 MB` | `0` |
| `903s` (`15m`) | `10,433,232` | `9,548.0 bps` | `10,312.6 bps` | `5,706 MB` (`5.57 GiB`) | `5,120 MB` (`Cap`) | `108,771` | `6,219` | `274 MB` | `0` |
| `1,204s` (`20m`) | `13,287,708` | `9,265.0 bps` | `10,102.9 bps` | `7,284 MB` (`7.11 GiB`) | `5,120 MB` (`Cap`) | `1,101,323` | `8,007` | `273 MB` | `0` |
| `1,505s` (`25m`) | `15,953,517` | `9,343.8 bps` | `9,853.2 bps` | `8,763 MB` (`8.56 GiB`) | `5,120 MB` (`Cap`) | `2,797,575` | `9,679` | `275 MB` | `0` |
| `1,806s` (`30m`) | `18,573,159` | `8,709.3 bps` | `9,659.5 bps` | **`10,212 MB` (`9.97 GiB`)** | `5,120 MB` (`Cap`) | `5,018,130` | `11,308` | `281 MB` | `0` |
| `2,108s` (`35m`) | `21,051,481` | `8,942.0 bps` | `9,452.9 bps` | `11,573 MB` (`11.30 GiB`) | `5,120 MB` (`Cap`) | `7,508,968` | `12,869` | `286 MB` | `0` |
| `2,412s` (`40m`) | `23,524,216` | `8,671.1 bps` | `9,288.0 bps` | `12,943 MB` (`12.64 GiB`) | `5,120 MB` (`Cap`) | `10,301,051` | `14,427` | `286 MB` | `0` |
| `2,713s` (`45m`) | `25,988,306` | `7,863.5 bps` | `9,165.0 bps` | `14,301 MB` (`13.97 GiB`) | `5,120 MB` (`Cap`) | `13,329,607` | `16,009` | `287 MB` | `0` |
| `3,014s` (`50m`) | `28,448,571` | `7,966.7 bps` | `9,064.8 bps` | `15,666 MB` (`15.30 GiB`) | `5,120 MB` (`Cap`) | `16,565,599` | `17,592` | `287 MB` | `0` |
| `3,285s` (`55m`) | `30,594,529` | `7,769.0 bps` | `8,970.4 bps` | `16,861 MB` (`16.47 GiB`) | `5,120 MB` (`Cap`) | `19,538,036` | `18,969` | `288 MB` | `0` |
| **Final (`3,600.6s`)** | **`33,070,001`** | **`8,464.1 bps`** | **`8,873.5 bps`** | **`18,232 MB` (`17.80 GiB`)** | **`5,120 MB` (`Cap`)** | **`23,124,557`** | **`20,546`** | **`286 MB`** | **`0`** |
| **Post-1h `100k` Burst** | **`33,170,001`** *(pre-gen)* | **`8,902.6 bps`** *(`27.4k` pipe)* | `11.23s` E2E | **`18,286 MB` (`17.86 GiB`, `3.57×` RAM)** | **`5,120 MB` (`Cap`)** | `+147,859` scatter | `+65` | **`317 MB`** | **`0`** |

- **1-Hour Hardware Timer, `BuddySlabAllocator` & Multi-Queue NVMe Totals (`+31,950,000` blocks across `31,959` batches, `0` TCP reconnects, `0` stalls, `0` unchecked):**
  - **Higher Sustained Volume (+3.575M Blocks / +12.6%):** Exceeded the previous `28.375M`-block 1-hour record by **`+3,575,000` blocks** (`31.95M` in 1 hour, `33.07M` total), crossing the `5.00 GiB` Buffer Pool smoothly at `t = 782s → 812s` (`9,899.0 → 9,616.7 bps`, `-2.8%` step) and sustaining `7,249 – 8,873 bps` all the way to **`17.80 GiB` (`3.56×` RAM)**.
  - **`BuddySlabAllocator` Memory Efficiency:** Across 1 hour of continuous `31.95M`-block churn, `heap_used_mb` stayed tightly bounded between **`267 MB` and `292 MB`** (`1,167 MB` free, `slab_cached_mb = 0 MB` at rest), proving zero heap fragmentation buildup or O(H) allocator latency degradation.
  - `lprof_validate_ms`: `52,259 ms` across `31,950,000` blocks (**`1.64 µs / block` = `611,378 bps`** pure 3-stripe 14-rule consensus validation — **`-46.4%`** faster than `3.06 µs/blk`).
  - `prof_ledger_ms`: `950,570 ms` (**`29.75 µs / block`** incl. `23.12M` out-of-core NVMe 4 KB leaf reads — **`-32.4%` lower** per-block ledger cost than the previous `44.01 µs/blk` despite `2.48 GiB` larger DB!), balanced across all 3 stripes (`ledger_b_jobs = 57,712`, `ledger_c_jobs = 55,660`, shard wait only `504 ms` on Hart 5 / `493 ms` on Hart 6 over 1 hour = `0.014%`).
  - `prof_post_ms`: `33,901 ms` (**`1.06 µs / block`** — **`-19.7%`** faster than `1.32 µs/blk`).
  - `bpm_miss_n` / `io_read_*`: **`23,124,556` BufferPool misses** (`184,996,448` sectors = **`88.21 GiB` read** in `561,539 ms` summed across `Queues 0–2` = **`24.28 µs / 4 KB read`** [`17.90 µs / read` during post-1h `QD=63` burst], **`-30.2%` faster** than `34.81 µs/read` previously).
  - `wal_checkpoints` / `io_write_*`: **`20,024` checkpoints** (`80,112,855` WAL pages == `80,112,855` home pages = **`4,000.8` pages/ckpt** and **`2.51` WAL pages/block**; `1,283,299,016` sectors = **`611.92 GiB` written** on dedicated `Queue 3` in `1,414,533 ms` NVMe device time).

### Unlimited Burst (`10k` / `100k` / `300k`) Campaign Matrix (`1 → 1,120,001` Blocks)

All tests below were executed sequentially against a freshly booted node (`BuddySlabAllocator`, `heap_used_mb = 235 MB`) starting from the genesis block (`Block 1`) up to `1,120,001` blocks (`0` unchecked, `0` stalls across all 7 runs):

| Test Run | Blocks Sent | Accounts | Ledger Range | Target Rate | Measured TCP Stream Rate | End-to-End Wall Time | Cluster 1 Active Pipeline Time | Internal Pipeline Rate | WAL Ckpts | End-to-End Commit Rate |
| :--- | ---: | ---: | :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Test 1 (10k Cold)** | `10,000` | `256` | `1 → 10,001` | `UNLIMITED` | **`171,978.1 bps`** (`58.15 ms`) | **`0.418s`** *(1)* | **`402 ms`** | **`24,875.6 bps`** | `0` | **`23,944.1 bps`** *(1)* |
| **Test 2 (100k Peak)** | `100,000` | `10` | `10,001 → 110,001` | `UNLIMITED` | **`84,300.0 bps`** (`1.19s`) | **`5.22s`** *(2)* | **`2,610 ms`** | **`38,314.2 bps`** | `28` | **`19,149.2 bps`** *(2)* |
| **Test 3 (100k 256-Acc)** | `100,000` | `256` | `110,001 → 210,001` | `UNLIMITED` | **`59,858.9 bps`** (`1.67s`) | **`7.65s`** *(3)* | **`1,957 ms`** | **`51,098.6 bps`** | `49` | **`13,066.5 bps`** *(3)* |
| **Test 4 (300k Burst #1)** | `300,000` | `10` | `210,001 → 510,001` | `UNLIMITED` | **`24,735.6 bps`** (`12.13s`) | **`23.40s`** | **`4,762 ms`** | **`62,998.7 bps`** | `143` | **`12,818.1 bps`** |
| **Test 5 (300k Burst #2)** | `300,000` | `10` | `510,001 → 810,001` | `UNLIMITED` | **`24,624.2 bps`** (`12.18s`) | **`23.87s`** | **`4,652 ms`** | **`64,488.4 bps`** | `144` | **`12,565.8 bps`** |
| **Test 6 (300k Burst #3)** | `300,000` | `10` | `810,001 → 1,110,001` | `UNLIMITED` | **`24,604.3 bps`** (`12.19s`) | **`24.28s`** | **`4,840 ms`** | **`61,983.5 bps`** | `144` | **`12,356.2 bps`** |
| **Test 7 (10k Warm)** | `10,000` | `10` | `1,110,001 → 1,120,001` | `UNLIMITED` | **`178,533.5 bps`** (`56.01 ms`) | **`0.750s`** *(4)* | **`255 ms`** | **`39,215.7 bps`** | `5` | **`13,335.8 bps`** *(4)* |

*Notes:*
1. **Test 1 (`1 → 10,001`, 256 accounts)** includes boot-cold construction of all `256` 128-point `build_comb_16` Ed25519 tables in the `4,096`-slot `HeapCombArena`, finishing in **`417.64 ms` (`23,944.1 bps` E2E, `0` WAL checkpoints, `heap_used_mb = 235 MB` flat)**.
2. **Test 2 (`10,001 → 110,001`, 10 accounts)** achieved **`38,314.2 bps`** Cluster-1 active pipeline rate (`2,610 ms`: `sig = 1,008 ms`, `led = 1,516 ms` [`val = 200 ms`, `ins = 825 ms`], `post = 86 ms`), while `28` live atomic WAL checkpoints brought E2E wall time to `5.22s` (`19,149.2 bps`).
3. **Test 3 (`110,001 → 210,001`, 256 accounts)** achieved **`51,098.6 bps`** Cluster-1 active pipeline rate (`1,957 ms`: `sig = 163 ms`, `led = 1,717 ms`, `post = 77 ms`), with `49` live atomic WAL checkpoints bringing E2E wall time to `7.65s` (`13,066.5 bps`).
4. **Test 7 (`1,110,001 → 1,120,001`, 10 accounts)** streamed `10,000` blocks in **`56.01 ms` (`178,533.5 bps`)** and completed Cluster-1 active pipeline work in **`255 ms` (`39,215.7 bps`)** (`+36.5%` faster than `348 ms` / `28,735.6 bps` before `BuddySlabAllocator`), with `5` atomic WAL checkpoints bringing E2E wall time to `749.86 ms` (`13,335.8 bps`).

---

## 3. Pipeline Stage Breakdown (`24 MHz` Hardware Timer)

```mermaid
flowchart LR
    TCP["Hart 1 (Cluster 0): smoltcp Poll\n(64 KB Read + 4-Way Publish State)\n172k-179k bps Burst Ingress"] --> MP["Harts 1-3 (Cluster 0): MessageProcessor\n64-Shard Filter + 4-Way RVV PoW\nPaced Ahead of Hart 6"]
    MP --> SIG["Harts 0-7: SignatureChecker\nIn-Reg RVV Blake2b + 4096-Slot HeapCombArena\n0.40 - 1.13 us/blk lazy wait"]
    VAL["Harts 6, 5 & 7/4 (Cluster 1): 3-Stripe DAG\n8-Way RVV Hot Caches + 14 Rules\n1.64 - 1.66 us/blk (600k+ bps)"]
    SIG --> VAL
    VAL --> INS["Harts 6, 5 & 7/4 (Cluster 1): 3-Stripe B-Tree\nShards 0-4 || 5-10 || 11-15 + Zicond\n8.25 - 9.57 us/blk in-DRAM"]
    INS --> CEM["Hart 6 + Offloaded Drop: Post-Proc\nBuddySlabAllocator O(1) Slab + Waker\n0.75 - 1.06 us/blk (-21.1%)"]
    INS -.->|"Continuous Atomic WAL\n(Parallel Snapshot)"| WAL["Hart 7 (Cluster 1): Async NVMe WAL\nSorted LBA DMA Flush (Queue 3)\n20,024 Ckpts / 611.9 GiB in 1h"]
```

### Per-Block Execution Time on Cluster 1 (`100k` Peak & `900k` Multi-Burst Pipeline)

| Pipeline Stage (Cluster 1: Harts 6, 5, 7 & 4) | 100k Peak (`10k→110k`) | 300k #1 (`210k→510k`) | 300k #2 (`510k→810k`) | 300k #3 (`810k→1.11M`) | 900k Total (`ms`) | Average per Block (`900k`) | Share of Pipeline |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **`sig_ms`** (`HeapCombArena` Hazard Pins + Batched `help_verify_multi`) | `1,008 ms` (`10.08 µs`) | `120 ms` | **`113 ms`** (`0.38 µs`) | `123 ms` | `356 ms` | **`0.40 µs / blk`** *(pre-verified ahead)* | `2.5%` |
| **`ledger_ms`** (3-Stripe Prefetch + DAG Validate + Indexed B-Tree) | **`1,516 ms`** (`15.16 µs`) | `4,418 ms` (`14.73 µs`) | **`4,315 ms`** (`14.38 µs`) | `4,492 ms` (`14.97 µs`) | **`13,225 ms`** | **`14.69 µs / blk`** (`68.1k bps`) | `92.8%` |
| ↳ **`lprof_validate_ms`** (Parallel 3-Stripe 14-Rule DAG Validation) | `200 ms` (`2.00 µs`) | `434 ms` (`1.45 µs`) | **`419 ms`** (`1.40 µs`) | `645 ms` (`2.15 µs`) | `1,498 ms` | **`1.66 µs / blk`** (`601k bps`) | *(in `ledger_ms`)* |
| ↳ **`lprof_insert_ms`** (Parallel 3-Stripe Indexed Shard Flushes) | **`825 ms`** (`8.25 µs`) | **`2,729 ms`** (`9.10 µs`) | `2,822 ms` (`9.41 µs`) | `2,872 ms` (`9.57 µs`) | `8,423 ms` | **`9.36 µs / blk`** (`107k bps`) | *(in `ledger_ms`)* |
| **`post_ms`** (Waker Events + O(1) `BuddySlabAllocator` Deferred Drop) | `86 ms` (`0.86 µs`) | **`224 ms`** (`0.75 µs`) | **`224 ms`** (`0.75 µs`) | `225 ms` (`0.75 µs`) | **`673 ms`** | **`0.75 µs / blk`** *(down `-21.1%`)* | **`4.7%`** |
| **Total Active Pipeline Time** | **`2,610 ms`** | **`4,762 ms`** | **`4,652 ms`** | **`4,840 ms`** | **`14,254 ms`** | **`15.84 µs / blk`** | **`100.0%`** |
| **Internal Pipeline Rate** | **`38,314.2 bps`** | **`62,998.7 bps`** | **`64,488.4 bps`** | **`61,983.5 bps`** | **`63,140.2 bps`** | — | — |
| **3-Stripe Shard Holds (`h6 / h5 / h4+h7`, `ms`)** | `947 / 1,028 / 580 ms` | `3,821 / 4,163 / 2,195 ms` | `3,888 / 4,296 / 2,330 ms` | `3,938 / 4,386 / 2,389 ms` | `11,647 / 12,845 / 6,914 ms` | `b_jobs = 1,765` / `c_jobs = 1,664` | *Harts 6, 5, 7 & 4* |

### Evolution Across Optimization Phases

| Metric | Initial Baseline | Phase 1–4 (RVV SoA + Async WAL + Event Sched) | Phase 5B (3-Stripe DAG + `HeapCombArena` + `LockedHeap`) | **Phase 6 (`BuddySlabAllocator` + Crash-Safe Atomic WAL)** | Change vs. Phase 5B / Baseline |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **3-Stripe DAG Validation (`lprof_validate_ms` / blk)** | `—` | `—` | `2.78 µs` (`900k`) / `3.06 µs` (`1h`) | **`1.66 µs` (`900k`) / `1.64 µs` (`1h`)** | **`-40.3%` (`900k`) / `-46.4%` (`1h`)** |
| **Ledger + B-Tree Commit (`ledger_ms` / blk)** | `37.42 µs` | `20.29 µs` | `16.25 µs` (`900k`) / `44.01 µs` (`1h` OOC) | **`14.69 µs` (`900k`) / `29.75 µs` (`1h` OOC @ `17.8 GiB`)** | **`-9.6%` (`900k`) / `-32.4%` (`1h` OOC)** |
| **Post-Processing (`post_ms` / blk)** | `5.65 µs` | `3.78 µs` | `0.95 µs` (`900k`) / `1.32 µs` (`1h`) | **`0.75 µs` (`900k`) / `1.06 µs` (`1h`)** | **`-21.1%` (`900k`) / `-86.7%` vs. Baseline** |
| **1-Hour Continuous Volume (`--rate 0`, 256 Acc)** | `3.31M` blocks | `25.49M` (`QD=1`) | `28.375M` (`7,881 bps`, `15.32 GiB`) | **`+31.95M` (`8,873.5 bps`, `33.07M` tot, `17.80 GiB`)** | **`+12.6%` (`+3.575M` blks) / `9.65×` Baseline** |
| **NVMe 4 KB Read Latency (`io_read_dev_ms / miss`)** | `~110.2 µs` (`QD=1`) | `~110.2 µs` (`QD=1`) | `34.81 µs` (`1h`) / `18.90 µs` (`100k` OOC) | **`24.28 µs` (`1h`) / `17.90 µs` (`100k` OOC @ `3.57×` RAM)** | **`-30.2%` (`1h`) / `6.16×` vs. `QD=1`** |
| **Heap Memory (`1h` Endurance Peak / Slab Cache)** | Fragmented `LockedHeap` | Fragmented `LockedHeap` | `266 MB` (`15.32 GiB` DB) | **`267 – 292 MB` (`17.80 GiB` DB, `0 MB` slab cache, `0` stalls)** | **Strict O(1) alloc/dealloc, zero stalls** |
| **Burst E2E vs. Active Pipeline (`100k` / `900k`)** | `12.2k` / `16.0k` bps | `22.5k` / `20.3k` bps | `29.2k` / `28.0k` E2E (`30.0k` / `29.2k` pipe) | **`19.1k` / `12.6k` E2E (`38.3k` / `63.1k` active pipe)** *(1)* | *Continuous atomic WAL during burst* *(1)* |

*(1) In Phase 6, commit `49c5093a` enabled continuous `has_more_dirty()` atomic WAL checkpoints during active bursts (2.51 WAL pages/blk vs 1.26 in Phase 5B), trading short-burst E2E wall-clock speed for crash-safe durability while Cluster-1's pure active pipeline throughput doubled (`29.2k → 63.1k bps`).*

---

## 4. Architectural Optimizations & Hardware Bottleneck Analysis

### 0. O(1) `BuddySlabAllocator` (`common/src/buddy_alloc.rs`): Zero-Stall Heap Under 33M-Block Churn
- **Architecture:** Replaces `linked_list_allocator::LockedHeap` (whose O(H) singly-linked `HoleList` caused `10–92 ms` allocation stalls under heavy B-Tree/message churn) with a two-tier O(1) bare-metal allocator:
  - **Small Allocations (`<= 2048 B`, `align <= 64`):** Served from 6 per-class, 64B cache-line-aligned slab locks (`64, 128, 256, 512, 1024, 2048 B`) using `SlabPageHeader` bitwise page masking (`O(1)` free) and automatic full-page reclamation back to the buddy tier (`MAX_WARM_EMPTY_PAGES = 2`).
  - **Large Allocations (`> 2048 B` or `align > 64`) & Slab Refills:** Served in strict O(1) by a 4 KB-page Buddy Allocator using a `u32` non-empty bitmask (`ctz`) and a 1-byte/page `page_state` metadata table (`~384 KB` on 1.5 GB K1, `0.024%` overhead).
- **Measured Impact on OrangePi RV2:** Across `33,170,001` blocks (`1h+` continuous stress + bursts), `heap_used_mb` remained flat at **`267–292 MB`** (`1,167 MB` free, `slab_cached_mb = 0 MB` at rest) with **`0` stalls**, cutting `post_ms` by **`-21.1%`** (`0.95 → 0.75 µs/blk`), `lprof_validate_ms` by **`-40.3%` to `-46.4%`** (`2.78 → 1.66 µs/blk`, `3.06 → 1.64 µs/blk`), and 1-hour out-of-core `prof_ledger_ms` by **`-32.4%`** (`44.01 → 29.75 µs/blk`).

### 1. 3-Stripe Parallel DAG Validation, 8-Way RVV `.bss` Hot Caches & Indexed Shard Flushes (`37.42 µs → 14.19–16.25 µs / block`)
- **Parallel 3-Stripe Multi-Hop DAG Validation (`2.78 µs / block`, `360k bps`):** Read prefetching (`PrefetchReads`), 14-rule Nano block validation (`ValidateStripe`), and indexed B-Tree writes (`FlushWrites`) execute concurrently across **3 Cluster-1 stripes** sharing the same `512 KB` L2 cache: **Hart 6 (`Stripe 0: Shards 0–4`)**, **Hart 5 (`Stripe 1: Shards 5–10`)**, and **Hart 7 + Hart 4 backup (`Stripe 2: Shards 11–15`)**, using atomic cross-stripe `BatchCommitSlot` handoffs (`1,767` `Ledger-B` + `1,662` `Ledger-C` jobs across `900k` blocks).
- **8-Way RVV `VLEN=256` `.bss` Hot Caches & Compact Indexed Shard Flushes:** `HOT_ACCOUNTS` (`2,048` slots), `HOT_BLOCKS` (`4,096` slots), `HOT_PENDING` (`4,096` slots), `HOT_CONF_HEIGHT` (`1,024` slots), and `HOT_REP_WEIGHTS` (`1,024` slots) probe 8 ways in a single 256-bit RVV instruction sequence (`match_8way_gen_tag*`), while `put_batch_indexed_multi` + `+zicond` cut `lprof_insert_ms` to **`5.90 µs / block` (`169,492 bps`)** at `100k` and **`7.72 µs / block` (`129,581 bps`)** across `900,000` blocks (`0` NVMe read misses).

### 2. `4,096`-Slot (`512 × 8`) Hazard-Pointer `HeapCombArena`, `12 KB` L1D `COMB_B_PRECOMP` & Branchless `madd_signed`
- **Zero-Write Cache Hits Across Clusters:** Expanding the Ed25519 16-tooth comb cache from `256` `.bss` slots to a `4,096`-slot (`48.5 MiB` heap) 8-way set-associative `HeapCombArena` with 64-byte-aligned per-hart hazard pointers (`HART_COMB_PINS`) and `key_tag` filtering eliminated cross-cluster `Modified` cache-line ping-pong and lifted 256-account throughput by **`+110.8%`** (`12,099.2 → 25,507.9 bps`, `sig_ms = 16.12 µs / block`).
- **`24 KB < 32 KB` L1D Residency & `Zicond` `madd_signed`:** Packing the 16 comb rows of basepoint `B` into a contiguous `12 KB` `COMB_B_PRECOMP` table (alongside each account's `12 KB` `comb_a` table) keeps both tables inside X60's `32 KB` L1D cache, while `Point::madd_signed` eliminates 50/50 random scalar-digit sign branch mispredictions.
- **Whole-Chip Dual-Cluster Saturation (`~30,000 bps` Silicon Equilibrium):** Across the `900,000`-block campaign (`30.84s` active pipeline), all 8 X60 harts @ `1.6 GHz` (`DLEN=128`) operate in balanced saturation: `58,586 sigs/sec` effective multi-hart RVV crypto verification + `61,555 blocks/sec` 3-stripe Cluster-1 B-Tree commit + `0.52`-core Gigabit `smoltcp` NIC polling + asynchronous Hart 7 NVMe WAL DMA flushes.

### 3. 4-Way Wire Deserialization, 64-Shard `NetworkFilter` & Lossless `batch4` Backpressure (`26.1k → 251.0k bps` TCP Ingress)
- **4-Way `Publish(State)` & `AscPullAck` RVV Hashing:** `MessageDeserializer::next_publish_state_batch_4` and `BlocksAckPayload::deserialize` batch every 4 `StateBlock`s through zero-spill in-register `blake2b::hash_batch_4`, while `NetworkFilter` shards duplicate detection across `64` cache-line-aligned (`64B`) partitions and `TcpNetworkAdapter` reads `64 KB` chunks into a `65,536`-slot `InboundMessageQueue`.
- **Lossless `VecDeque` Pause Queue & `EMAC0` Unicast MAC Sync:** Preserving trailing `batch4` frames in `NanoDataReceiver::retry_enqueue` (`VecDeque<Message>`) and syncing `MAC_ADDRESS1` (`0xCAC8_0120..0xCAC8_0128`) with `smoltcp` sustained **`229,905.6 – 251,000.1 bps`** `10k` TCP bursts with **`0` dropped or orphaned blocks** across `1,120,000` blocks at `--rate 0`.

### 4. Waker-Driven Channels & Off-Hart-6 Deferred Batch Reclamation (`post_ms`: `3.78 µs → 0.81–0.95 µs / block`)
- Replacing `10 ms` polling sleeps in `BackpressureEventProcessor` with immediate `Waker` wakeups in `BackpressureChannel`, eliminating `Block`/`Sideband` clones in `BlockBatchProcessor`, and offloading `VecDeque<Arc<BlockContext>>` deallocations from Hart 6 to idle worker harts via `try_drop_deferred_batch()` reduced `post_ms` by **`-74.9%` to `-78.6%`** (`0.81 µs / block` at `100k`, `0.95 µs / block` across `900k`).

### 5. Bare-Metal 4-Queue (`QD=64`) PCIe NVMe PRP Driver, In-RAM B-Tree Scatter Prefetch & Fair WAL (`~8.3k → 22.4k bps` Out-of-Core)
- **Native 4-Queue (`QD=64`) PCIe NVMe Driver & `QD <= 63` Scatter Prefetch (`common/src/nvme.rs`, `btree.rs`, `bpm.rs`):** Resolving `BAR0 = 0x90400000` directly from U-Boot's `struct blk_desc` cookie, dedicating `Queues 0–2` lock-free to the 3 Cluster-1 ledger stripes and `Queue 3` to Hart 7 background WAL writes (`NVME_CMD_FLUSH` barriers), and resolving non-resident B-Tree leaf pages purely in RAM (`BTree::prefetch_keys_iter` + `BufferPool::prefetch_pages_batch`) cut per-page NVMe read cost from `108.1 µs` to **`18.90 µs`** (`~152,000` random 4 KB IOPS across 3 parallel queues = `~625 MB/s`), boosting out-of-core `100k` commit speed at `25.79M`–`28.48M` blocks (`2.78×–3.08×` RAM) from `~8,300 bps` to **`21,708.2 – 22,430.2 bps` (`2.70×` faster, `88%` of pure in-RAM speed)**.
- **Max-Min Fair Water-Filling, Cyclic `dirty_cursor` & Bounded `checkpoint_urgent` Backpressure:** `compute_fair_caps` distributes each `8,192`-page (`32 MB`) WAL batch fairly across all 16 shards using `SHARD_DIRTY_EST`, while `BufferPool::collect_dirty_batch` (`50%` dirty watermark) + `O(1)` all-dirty skip + `wal::checkpoint_urgent()` sustained **`28,375,001` blocks (`15.32 GiB` DB = `3.06×` RAM Buffer Pool)** across 1 hour (`7,881.2 bps` zero-degradation flatline, `16.70M` NVMe reads, `4,380` WAL checkpoints, `db_cache_mb = 5,120 MB`, `heap_used_mb = 266 MB`, `0` errors).

### 6. Batched Consensus Vote Verification & `VoteApplier::vote_batch`
- `Vote::verify_batch` hashes and verifies votes in 4-way RVV lockstep (`hash_batch_4` + `verify_batch_4`), `VoteProcessor::help_verify` pre-verifies prioritized votes on Harts 2 & 3, and `VoteApplier::vote_batch` coalesces `rep_weights`, `online_reps`, and `active_elections.write()` locks across 64-vote sub-batches.

### 7. 80 GB Live-Network Ledger (`222.5M` Blocks, `35M` Accounts): Multi-Page NVMe Read-Ahead & Scan-Eviction Protection
When operating on the full **`80.0 GB` (`81,947,496 KB`) live Nano ledger** (`222,556,009` blocks, `216,128,522` confirmed blocks), the dataset exceeds the `5,120 MB` DRAM Bank 1 Buffer Pool by **`16×`**. Five targeted storage and bootstrap optimizations eliminated scan cache thrashing and amortized NVMe DMA latency:
1. **16-Page (`64 KB`) DMA Bounce Buffer & Contiguous Sibling Read-Ahead (`prefetch_contiguous_scan`):** Batches up to 16 consecutive non-resident sibling pages (`128` sectors) into a single `uboot::dev_read` call in 32-bit addressable Bank 0 (`< 0x8000_0000`).
2. **Scan-Priority Cache Protection (`BufferPool::fetch_page_scan`):** Assigns sequentially scanned leaves `ref_count = 0` while keeping internal B-Tree routing nodes at `ref_count = 4`.
3. **Zero Cold `TABLE_BLOCKS` Lookups on Initial Bootstrap Queries:** Skips `get_healed_account_frontiers()` when `next.fails == 0`.
4. **Target-Hash Dependency Unblocking in `BlockAckProcessor` & `PriorityRequester`:** Eliminates live-bootstrap dependency stalls.
5. **Aligned `DatabaseCrawler` Batching (`64` Accounts) & `BacklogScan` Throttling:** Reduced Hart 4 NVMe I/O time by **`44.9%`**.

| Live 80 GB Ledger Metric (`222.5M` Blocks, `98` Live Peers) | Before (`30 min` / `1,769s`) | After (`42 min` / `2,526s` Total) | Steady-State Warm Cache (`10m → 42m`, `Δ = 1,941s`) | Improvement |
| :--- | ---: | ---: | ---: | :--- |
| **Avg Sectors per NVMe Read (`io_read_sectors / io_read_n`)** | `8.06` sectors (`1.01 pg`) | `19.09` sectors (`2.39 pg`) | **`18.48` sectors (`2.31 pg`)** | **`2.37×` larger NVMe reads** |
| **Hart 7 (`BootstrapClient`) Cache Miss Latency** | `73.6 µs / miss` | `42.1 µs / miss` | **`42.6 µs / miss`** | **`-42.8%` miss latency (`1.75×` faster)** |
| **Hart 6 (`Ledger-A`) Cache Misses per Block** | `1.000 misses / blk` | `0.681 misses / blk` | **`0.659 misses / blk`** | **`-34.1%` fewer NVMe misses/block** |
| **Hart 6 (`Ledger-A`) Block Validation (`lprof_validate_ms / blk`)** | `147.5 µs / blk` | `41.4 µs / blk` | **`37.0 µs / blk`** | **`-74.9%` validation latency (`3.98×` faster)** |
| **Hart 6 (`Ledger-A`) Total Ledger Time (`validate + insert`)** | `294.7 µs / blk` *(411 µs initial)* | `210.2 µs / blk` | **`204.8 µs / blk`** | **`2.01×` faster than initial `411 µs/blk`** |
| **Hart 6 (`Ledger-A`) Shard Lock Hold Share of Wall Time** | `0.40%` (`7.09s / 1,769s`) | `1.40%` (`35.40s / 2,526s`) | **`1.66%` (`32.20s / 1,941s`)** | **`~60–70×` CPU/storage headroom (`> 4,500 bps` cap)** |
| **Live Block Processing Rate (`prof_blocks / sec`)** | `17.9 blk/s` (`31,674`) | `66.5 blk/s` (`168,055`) | **`79.1 blk/s` (`153,570`)** | **`4.42×` higher live block throughput** |
| **Live Net Stored / Confirmed Catch-Up Rate** | `17.6 BPS` / `~11.9 CPS` | `56.1 BPS` / `39.4 CPS` | **`65.6 BPS` / `40.4 CPS`** | **`3.72×` faster live ledger catch-up** |

---

## 5. Live Ledger Pruning (`enable_pruning = true`) Burst, Flat-DB Recycling & Out-of-Core (`9.65 GiB`) Endurance Benchmarks

To validate concurrent block ingestion, live `ConfirmAck` vote processing + `ConfirmingSet` cementation, cooperative `256`-block background pruning (`step_ongoing_pruning` on Harts `0` & `4`), `BlockBloom` tombstone negative-lookup protection, B-Tree `first_free_page` 4 KB leaf reclamation, and out-of-core Buffer Pool eviction past `5.00 GiB` (`5,120 MB`), the node was booted on `NanoDevNetwork` with:

```toml
[node.experimental]
enable_pruning = true
max_pruning_age = 5
max_pruning_depth = 1
```

and stressed from Genesis (`Block 1`) up to **`23,737,002` blocks (`9.65 GiB` DB = `1.93×` the `5.00 GiB` Buffer Pool)** using `tools/nano-stress` with multi-threaded host PoW generation (`> 57k bps` local) and real-time `DEV_GENESIS_KEY` final `ConfirmAck` frontier votes (`--confirm`).

### A. Single-Block Pruning Invariant & Free-Page Recycling Matrix (`1 → 5,621,002` Blocks)

| Phase / Workload | Blocks Streamed (`Ledger Range`) | Active Accounts | Sustained / Burst `BPS` | Post-Pass `blocks_full` *(Exact Invariant)* | Post-Pass `blocks_pruned` (`%`) | Reclaimed Free-List Pages (`first_free_page`) | `unchecked` |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **1. Warmup Burst** (`Chained + Confirm`, `rate=0`) | `+10,000` (`1 → 10,001`) | `64` (`65` tot) | **`18,596.5 bps`** (`537.7 ms`) | **`66`** *(`65` frontiers + `1` Genesis)* | **`9,935`** (`99.34%`) | `821` pages (`3.2 MiB`) | `0` |
| **2. `100k` Max Burst** (`Chained + Confirm`, `rate=0`) | `+100,000` (`10,001 → 110,001`) | `256` (`321` tot) | **`19,591.8 bps`** (`5.10s`, `82.8k` wire) | **`322`** *(`321` frontiers + `1` Genesis)* | **`109,679`** (`99.71%`) | `8,491` pages (`33.2 MiB`; `29.4 MB` live DB) | `0` |
| **3. `180s` Paced Stream** (`Chained + Confirm`) | `+1,426,001` (`110,001 → 1,536,002`) | `256` (`577` tot) | **`7,908.7 bps`** (`full` bounded `20k–57k`) | **`579`** *(`577` frontiers + `1` Gen + `1` unc)* | **`1,535,423`** (`99.96%`) | `5,392` free + tens of thousands reused in-stream | `0` |
| **4. `180s` Max-Rate `Change`** (`rate=0`, `0` pending) | `+3,390,000` (`1.54M → 4,926,002`) | `256` (`833` tot) | **`19,187.1 bps`** in-stream (`19.7k` peak) | **`835`** *(`833` frontiers + `1` Gen + `1` unc)* | **`4,925,167`** (`99.98%`) | **`146,033` pages (`570.4 MiB` reclaimed)** | `0` |
| **5. `90s` Flat-DB Verification** (`Change`, `rate=9000`) | `+695,000` (`4.93M → 5,621,002`) | `256` (`1,089` tot) | **`7,723.6 bps`** (`full` bounded `36k–60k`) | **`1,091`** *(`1,089` frontiers + `1` Gen + `1` unc)* | **`5,619,911`** (`99.98%`) | **`0 MB` `db_kb` growth** over first `+465k` blks (`1,347 MB` flat) | `0` |

- **Flat `TABLE_BLOCKS` Proof:** Across Phase 5 (`+695,000` `Change` blocks = `~180 MB` of unpruned block bodies), `db_kb` remained **100% flat at `1,347 MB` (`0 KB` growth)** across the first `+465,000` blocks (`t = 0..60s`) as B-Tree splits drew directly from `first_free_page` (`146,033` reclaimed pages), and ended at `1,378 MB` (`+31 MB` total)—proving that `TABLE_BLOCKS` recycles in place with zero net page growth while only the protocol-mandated `42 B/block` `TABLE_PRUNED` tombstones (`~6.5×` smaller than full blocks) accumulate.
- **Minimal Cross-Hart Lock Contention:** Across `1,536,002` committed blocks and `1,535,423` pruned blocks in Phases 1–3, cumulative shard lock wait was `100 ms` on Hart 5 (`0.05%`) and `277 ms` on Hart 6 (`0.15%`), confirming cooperative `256`-block pruning chunks on Harts `0`/`4` do not stall Cluster-1 block commits.

### B. 20-Minute (`1,200s`) Unthrottled Endurance Crossing the `5.00 GiB` (`5,120 MB`) Buffer Pool (`5,621,002 → 23,617,002` Blocks)

To drive the live-pruned database past the `5,120 MB` (`5.00 GiB`) DRAM Bank 1 Buffer Pool under simultaneous Ed25519 batch verification, 3-stripe DAG commit, live `ConfirmAck` cementation, WAL flushing, and cooperative pruning, `nano-stress` streamed unreceived `Chained` sends (`+123 B` permanent `TABLE_PENDING` entry/block) unthrottled (`--duration 1200 --accounts 256 --rate 0 --batch-size 2000 --confirm`) for 20 minutes (`+17,996,000` blocks, **`14,809.9 bps` 20-min E2E average**, `0` unchecked, `0` drops, `0` TCP reconnects):

| Regime | Elapsed (`s`) | Ledger Blocks (`Cemented`) | `blocks_pruned` | `DB` Size (`MB`) | `Cache` (`5,120 MB` Pool) | `BPM` Misses (`bpm_miss_n`) | `WAL` Ckpts | `Heap` (`MB`) | 30s Window `bps` | Cumulative `avg bps` |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **In-DRAM (`<50%` dirty)** | `30s` | `6,213,572` (`6.21M`) | `5,889,465` | `1,386 MB` | `1,386 MB` | `1` | `322` | `360 MB` | **`19,742.6 bps`** | `19,742.6 bps` |
| **In-DRAM (`<50%` dirty)** | `120s` | `7,947,049` (`7.94M`) | `6,867,056` | `1,777 MB` | `1,777 MB` | `1` | `325` | `368 MB` | **`18,990.1 bps`** | `19,357.1 bps` |
| **In-DRAM (`<50%` dirty)** | `240s` | `10,223,426` (`10.21M`) | `8,225,799` | `2,692 MB` | `2,692 MB` | `1` | `334` | `376 MB` | **`18,707.5 bps`** | `19,117.5 bps` |
| **In-DRAM + Continuous WAL** | `300s` | `11,293,322` (`11.28M`) | `8,677,522` | `3,131 MB` | `3,127 MB` | `1,329` | `385` | `377 MB` | **`17,766.3 bps`** | `18,853.8 bps` |
| **In-DRAM + Continuous WAL** | `451s` | `13,691,022` (`13.67M`) | `9,540,242` | `4,222 MB` | `4,150 MB` | `2,580` | `648` | `380 MB` | **`15,181.8 bps`** | `17,877.9 bps` |
| **In-DRAM (`99.9%` Pool)** | `602s` | `15,917,185` (`15.90M`) | `9,990,290` | `5,294 MB` | `5,116 MB` | `8,718` | `978` | `381 MB` | **`14,358.3 bps`** | `17,103.2 bps` |
| **`5.00 GiB` Pool Crossing** | **`632s`** | **`16,343,088` (`16.32M`)** | **`10,032,156`** | **`5,515 MB`** | **`5,120 MB` (`Cap`)** | **`39,687`** | **`1,044`** | **`382 MB`** | **`14,129.6 bps`** *(`-1.6%`)* | **`16,961.3 bps`** |
| **Out-of-Core (`1.25×` RAM)** | `752s` | `17,987,338` (`17.98M`) | `10,152,338` | `6,388 MB` | `5,120 MB` (`Cap`) | `434,204` | `1,300` | `386 MB` | **`13,464.0 bps`** | `16,434.6 bps` |
| **Out-of-Core (`1.45×` RAM)** | `902s` | `19,943,344` (`19.93M`) | `10,275,730` | `7,427 MB` | `5,120 MB` (`Cap`) | `1,451,647` | `1,606` | `389 MB` | **`12,759.2 bps`** | `15,863.2 bps` |
| **Out-of-Core (`1.65×` RAM)** | `1,053s` | `21,829,190` (`21.81M`) | `10,394,002` | `8,461 MB` | `5,120 MB` (`Cap`) | `2,887,631` | `1,903` | `393 MB` | **`12,399.1 bps`** | `15,388.5 bps` |
| **Out-of-Core (`1.86×` RAM)** | **`1,200s`** | **`23,617,002` (`23.62M`)** | **`10,506,130`** *(→`14.77M`)* | **`9,511 MB` (`9.29 GiB`)** | **`5,120 MB` (`Cap`)** | **`4,823,931`** (`47.0 µs/miss`) | **`2,349`** | **`388 MB`** | **`12,272.8 bps`** | **`14,809.9 bps`** |

- **Smooth `5.00 GiB` Transition & Steady Out-of-Core Plateau:** Crossing `cache_mb = 5,120 MB` (`t = 602s → 632s`) produced only a **`-1.6%` step (`14,358.3 → 14,129.6 bps`)**, settling into a steady **`12,000 – 12,600 bps`** out-of-core plateau all the way to `9.51 GB` (`4.82M` NVMe 4 KB misses serviced at `47.0 µs/miss` while internal B-Tree routing nodes stayed pinned at `ref_count = 4`).
- **Adaptive Pruning Backpressure:** Below `3.1 GB` (`t = 0..300s`), cooperative pruning ran concurrently at **`~10,192` blocks/sec** alongside `19k+ bps` ingestion. Once `NEED_CHECKPOINT && is_wal_bg_pending()` stayed active past `5.00 GiB` under the unthrottled `12k–14k bps` flood, `step_ongoing_pruning()` automatically yielded (`~830` blocks/sec during flood) to preserve live commit & WAL bandwidth, then immediately resumed **`~8,800` blocks/sec** out-of-core pruning (`+2.34M` blocks pruned in 4 minutes) as soon as the flood paused.

### C. Unlimited-Rate (`--rate 0`) Peak Bursts on Top of the `23.74M`-Block (`9.65 GiB`, `1.93×` RAM) Pruned Ledger

Executed immediately on top of the `23.62M → 23.74M` out-of-core ledger while background pruning continued advancing (`blocks_pruned` reaching `14,774,647`):

| Unlimited Peak Burst (`256` Accounts, `rate = 0`) | Blocks Sent | Ledger Range (`DB` Size) | 1GbE TCP Wire Rate | End-to-End Wall Time | **Peak Node Commit `bps`** | Retention vs. Cold In-DRAM |
| :--- | ---: | :--- | ---: | ---: | ---: | ---: |
| **Cold In-DRAM Baseline** (`Chained + Confirm`) | `100,000` | `10,001 → 110,001` (`6 MB`) | `82,792.2 bps` (`1.21s`) | `5.10s` | **`19,591.8 bps`** | `100.0%` |
| **Out-of-Core Burst #1** (`Chained`, `@ 1.90×` RAM) | `50,000` | `23,617,001 → 23,667,002` (`9.50 GiB`) | **`106,065.5 bps`** (`471.41 ms`) | **`2.56s`** | **`19,542.3 bps`** | **`99.75%`** |
| **Out-of-Core Burst #2** (`Change + Confirm`, `@ 1.93×` RAM) | `20,000` | `23,667,002 → 23,687,002` (`9.65 GiB`) | **`111,872.3 bps`** (`178.78 ms`) | *(`+20k` cemented)* | — | — |
| **Out-of-Core Burst #3** (`Change`, `@ 1.93×` RAM) | `50,000` | `23,687,002 → 23,737,002` (`9.65 GiB`) | **`104,180.6 bps`** (`479.94 ms`) | **`2.61s`** | **`19,143.4 bps`** | **`97.71%`** |
