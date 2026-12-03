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
- **Memory:** `8 GB` LPDDR4X (`~1.45 GB` 64B-aligned slab/heap in DRAM Bank 0 incl. `48.5 MiB` `4,096`-slot `HeapCombArena` + `.bss` 8-way RVV `VLEN=256` hot caches (`HOT_ACCOUNTS`, `HOT_BLOCKS`, `HOT_PENDING`, `HOT_CONF_HEIGHT`, `HOT_REP_WEIGHTS`) + **`5.00 GiB` (`5,120 MB`) B-Tree Buffer Pool** in High DRAM Bank 1 with `50%` (`40,960` pages/shard) dirty-coalesce watermark and `8,192`-page max-min fair WAL checkpoints).
- **Storage:** `1 TB` NVMe SSD driven by a **bare-metal 4-queue (`QD=64`) PCIe NVMe PRP driver** (`BAR0 = 0x90400000`, `Queues 0–2` dedicated lock-free per Cluster-1 stripe for `QD <= 63` non-contiguous 4 KB scatter leaf prefetches + `Queue 3` dedicated to background Hart 7 WAL/home-page DMA writes + `NVME_CMD_FLUSH` barriers, `Zicbom` cache maintenance, `16` Slotted-Page B-Tree shards with RVV 1.0 SoA 32-bit key-head search, `64 MB` `BlockBloomFilter`, and 8-way RVV `.bss` hot caches).
- **Workload (`tools/nano-stress`):** Chained 216-byte `StateBlock`s (`send`/`receive` pairs) across `10`–`256` active accounts streamed over a direct Gigabit Ethernet link (`10.10.10.1` <-> `10.10.10.2:7075`) with full `NanoDevNetwork` PoW validation (`0xffc0000000000000`), full Ed25519 signature verification, 3-stripe parallel DAG validation, sharded B-Tree ledger insertion, and block cementation.

---

## 2. Peak, Burst & 1-Hour Endurance Throughput Summary

> [!IMPORTANT]
> **Key Throughput Benchmarks (`1 → 1,120,001` Blocks Verified, `0` Unchecked):**
> - **Peak 10,000-Block TCP Burst Ingress Rate (`--rate 0`):** **`229,905.6 – 251,000.1 blocks/second`** (`10,000` blocks streamed in **`39.84 – 43.50 ms`** = `53.6 MB/s` / `439.1 Mbps`, **`9.60×` faster** than the `26,136.5 bps` Phase 4 record; cold 256-account 10k stream **`195,965.2 bps`** in `51.03 ms`).
> - **Peak 100,000-Block End-to-End Commit Rate (`10k → 110k`, 10 Accounts @ `--rate 0`):** **`29,192.4 blocks/second`** (`3.43s` wall time, `90,757.9 bps` TCP stream; **`29,985.0 bps` (`~30k bps`)** active pipeline rate — up **`+29.5%`** over Phase 4's `22,534.3 bps` and **`+138.3%`** over the `12,248.1 bps` initial baseline).
> - **Peak 100,000-Block 256-Account Commit Rate (`110k → 210k`, 256 Accounts @ `--rate 0`):** **`25,507.9 blocks/second`** (`3.92s` wall time, `79,880.8 bps` TCP stream; **`26,212.3 bps`** active pipeline rate — up **`+110.8%`** from `12,099.2 bps` prior to `HeapCombArena`; boot-cold 10k 256-account run reached **`24,791.1 bps`** in `403.37 ms`).
> - **Peak 10,000-Block Warm Commit Rate (`1,110k → 1,120k` @ `--rate 0`):** **`27,619.8 blocks/second`** (`362.06 ms` wall time, **`28,735.6 bps`** active pipeline rate at `1.12M`-block ledger depth — up **`+63.4%`** from `16,907.9 bps`).
> - **Sustained 300,000-Block Burst End-to-End Commit Rate (`210k → 510k`, `510k → 810k`, `810k → 1,110k` @ `--rate 0`):** **`28,584.7 bps`** (`10.50s`), **`28,503.7 bps`** (`10.52s`), and **`27,092.4 bps`** (`11.07s` at `1.11M` blocks — up **`+55.0%`** over Phase 4's `17,474.1 bps` third burst).
> - **Sustained 900,000-Block Multi-Burst Pipeline Rate (`210,001 → 1,110,001`):** **`28,046.1 blocks/second` end-to-end (`32.09s` vs `44.41s`, `+38.4%`)** and **`29,181.9 bps` active pipeline rate**, averaging **`17.07 µs / block`** signature wait, **`16.25 µs / block`** 3-stripe ledger commit (`2.78 µs` DAG validate + `7.72 µs` B-Tree insert), **`0.95 µs / block`** post-processing (`-74.9%`), **`0` NVMe read misses**, and only **`+3 MB` heap delta (`216 MB → 219 MB`)**.
> - **Out-of-Core `100,000`-Block Burst Rate (`25.69M → 25.79M` @ `13.92 GiB` DB & `28.38M → 28.48M` @ `15.38 GiB` DB = `2.78×–3.08×` RAM, 256 Accounts @ `--rate 0`):** **`22,430.2 blocks/second`** (`4.46s` wall time, `22,883.3 bps` active pipeline, **`152,771` random 4 KB NVMe reads in `~1.00s` wall-clock = `~152k IOPS` / `18.90 µs/read` — `2.70×` faster** than U-Boot `QD=1`'s `~8,300 bps`, retaining **`88%` of pure in-RAM speed**), and **`21,708.2 blocks/second`** (`4.61s`, `0` unchecked) immediately after the 1-hour run at **`28.48M` blocks (`3.08×` RAM)**.
> - **1-Hour Unthrottled Continuous Endurance Test (`1 → 28,375,001` blocks, `3,600.4s`, 256 Accounts @ `--rate 0`):** **`+28,375,000` blocks** committed (**`8.58×`** more blocks than the initial `3.31M` 1-hour run and **`+2.88M` blocks** ahead of the `QD=1` `25.49M` run; `100%` recount-verified `sum_block_count = 28,375,001`, `0` unchecked, `0` drops) at **`7,881.2 bps`** cumulative 1-hour average — **100% flatlined against the host x86_64 PoW generator (`7,826 – 7,947 bps` across all 120 30s windows, `bpq_len = 0`) with zero out-of-core degradation** as the 16-shard B-Tree grew to **`16,061,636 KB` (`15.32 GiB` — `3.06×` the `5.00 GiB` DRAM Bank 1 Buffer Pool)**, servicing **`16,702,791` live Clock evictions / NVMe 4 KB reads** (`34.8 µs/read`, **`3.17×` faster** than `QD=1`'s `110.2 µs/read`) and **`4,380` fair `8,192`-page WAL checkpoints** (`35,851,876` pages = `1.26` WAL pages/block) with `db_cache_mb` pinned at **`5,120 MB`** and `heap_used_mb` capped at **`266 MB`**.
> - **Live Ledger Pruning (`enable_pruning = true`, `max_pruning_depth = 1`) Endurance & Out-of-Core (`1 → 23,737,002` Blocks, `9.65 GiB` DB = `1.93×` RAM):** Verified exact single-block RSNano pruning invariants (`blocks_full = accounts + 1` Genesis across `10k`, `110k`, `1.54M`, `4.93M`, and `5.62M` cemented blocks — **`99.98%` pruned**, `146,033` freed 4 KB pages = `570.4 MiB` reclaimed onto `first_free_page`, **`0 MB` `db_kb` growth** across `+465,000` `Change` blocks reusing freed pages), sustained **`19,742.6 bps` in-DRAM → `14,358.3 → 14,129.6 bps` (`-1.6%` step, zero cliff)** crossing the **`5,120 MB` (`5.00 GiB`)** Buffer Pool and **`12,000 – 12,600 bps`** continuous commit + live cementing + cooperative pruning up to **`9.51 GB`**, and hit **`19,542.3 bps` (`50k` `Chained` in `2.56s`, `106,065.5 bps` TCP wire)** / **`19,143.4 bps` (`50k` `Change` in `2.61s`)** unlimited-rate peak bursts at **`23.74M` blocks (`9.65 GiB` DB, `14.77M` pruned — `99.7%` of cold in-DRAM `19,591.8 bps` peak)**.

### 300,000-Block High-Rate Burst Matrix (`210,001 → 1,110,001` @ Unlimited `--rate 0`)

Executed sequentially in 300,000-block unlimited bursts across 10 active accounts over direct Gigabit Ethernet (`--target 10.10.10.2:7075 --rpc http://10.10.10.2:7076 --blocks 300000 --accounts 10 --rate 0`):

| Burst Run | Blocks Sent | Ledger Range | Target Send Rate | Measured TCP Stream Rate (Time) | Active Pipeline Time (`Rate`) | End-to-End Wall Time | Unchecked Delta | End-to-End Commit Rate |
| :--- | ---: | :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| **300k Burst #1** | `300,000` | `210,001 → 510,001` | `UNLIMITED` | **`37,019.9 bps`** (`8.10s`) | **`10,186 ms`** (`29,452.2 bps`) | **`10.50s`** | `+0` | **`28,584.7 bps`** *(+29.4%)* |
| **300k Burst #2** | `300,000` | `510,001 → 810,001` | `UNLIMITED` | **`36,847.8 bps`** (`8.14s`) | **`10,210 ms`** (`29,383.0 bps`) | **`10.52s`** | `+0` | **`28,503.7 bps`** *(+29.8%)* |
| **300k Burst #3** | `300,000` | `810,001 → 1,110,001` | `UNLIMITED` | **`35,896.0 bps`** (`8.36s`) | **`10,445 ms`** (`28,721.9 bps`) | **`11.07s`** | `+0` | **`27,092.4 bps`** *(+55.0%)* |
| **Cumulative (900k)** | **`900,000`** | **`210,001 → 1,110,001`** | `UNLIMITED` | **`36,585.4 bps`** (`24.60s`) | **`30,841 ms`** (**`29,181.9 bps`**) | **`32.09s`** | **`+0`** | **`28,046.1 bps`** *(+38.4%)* |

### 1-Hour (`3,600.4s`) Unthrottled Continuous Endurance Profile (`1 → 28,375,001` Blocks / `15.32 GiB` DB)

Unthrottled 1-hour continuous stress stream (`--duration 3600 --batch-size 1000 --accounts 256 --rate 0`) starting from Genesis (`Block 1`) and growing the 16-shard B-Tree to **`3.06×` the `5.00 GiB` DRAM Bank 1 Buffer Pool** (`16,061,636 KB` / `15.32 GiB`) on the bare-metal 4-queue (`QD=64`) PCIe NVMe driver + in-RAM B-Tree scatter prefetch engine:

| Elapsed Time | Ledger Blocks | 30s Window `bps` | Cumulative `avg bps` | `DB` Size (`db_kb`) | `Cache` Resident (`5,120 MB` Pool) | `BPM` Misses (`bpm_miss_n`) | `Heap` Used (`1.45 GB` Pool) | Unchecked |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `0s` *(Boot)* | `1` | — | — | `144 KB` | `0 MB` | `1` | `220 MB` | `0` |
| `60s` (`1m`) | `476,002` | `7,947.1 bps` | `7,911.1 bps` | — | — | — | — | `0` |
| `300s` (`5m`) | `2,376,002` | `7,899.5 bps` | `7,899.3 bps` | — | — | — | — | `0` |
| `601s` (`10m`) | `4,747,001` | `7,887.7 bps` | `7,893.0 bps` | — | — | — | — | `0` |
| `902s` (`15m`) | `7,119,002` *(7.32M @ poll)* | `7,880.3 bps` | `7,891.9 bps` | `3.91 GiB` (`4,100,616 KB`) | `4,004 MB` (`100%`) | `1` | `251 MB` | `0` |
| `1,202s` (`20m`) | `9,497,002` | `7,900.9 bps` | `7,895.7 bps` | `~5.1 GiB` | **`5,120 MB` (`Cap`)** | — | — | `0` |
| `1,503s` (`25m`) | `11,872,002` | `7,880.8 bps` | `7,895.9 bps` | — | `5,120 MB` (`Cap`) | — | — | `0` |
| `1,834s` (`30.5m`) | `14,486,002` *(14.73M @ poll)* | `7,886.1 bps` | `7,896.7 bps` | **`7.90 GiB`** (`8,280,452 KB`) | **`5,120 MB` (`Cap`)** | `1,969,198` | `258 MB` | `0` |
| `2,105s` (`35m`) | `16,622,001` | `7,903.3 bps` | `7,896.1 bps` | — | `5,120 MB` (`Cap`) | — | — | `0` |
| `2,405s` (`40m`) | `18,994,001` | `7,896.4 bps` | `7,895.3 bps` | — | `5,120 MB` (`Cap`) | — | — | `0` |
| `2,796s` (`46.6m`) | `22,069,001` *(22.28M @ poll)* | `7,852.8 bps` | `7,891.0 bps` | **`12.01 GiB`** (`12,598,548 KB`) | **`5,120 MB` (`Cap`)** | `8,976,961` | `262 MB` | `0` |
| `3,007s` (`50m`) | `23,720,002` | `7,860.2 bps` | `7,887.9 bps` | — | `5,120 MB` (`Cap`) | — | — | `0` |
| `3,307s` (`55m`) | `26,081,002` | `7,868.7 bps` | `7,884.4 bps` | — | `5,120 MB` (`Cap`) | — | — | `0` |
| **Final (`3,600.4s`)** | **`28,375,001`** | **`7,837.4 bps`** | **`7,881.2 bps`** | **`15.32 GiB` (`16,061,636 KB`)** | **`5,120 MB` (`Cap`)** | **`16,702,791`** | **`266 MB`** | **`0`** |
| **Post-1h `100k` Burst** | **`28,475,001`** *(pre-gen)* | **`21,708.2 bps`** | `4.61s` E2E | **`15.38 GiB`** (`3.08×` RAM) | **`5,120 MB` (`Cap`)** | `+155k` scatter | `266 MB` | **`0`** |

- **1-Hour Hardware Timer & Multi-Queue NVMe Totals (`28,375,000` blocks across `132,223` batches, `0` TCP reconnects, `sum_block_count = 28,375,001` recount-verified):**
  - **Zero Out-of-Core Throughput Degradation:** Unlike U-Boot `QD=1` (which slowed from `8,090 bps` to `5,354.5 bps` past `14.6M` blocks), the 4-queue `QD=64` NVMe driver kept `bpq_len = 0` across every checkpoint from `t = 0s` to `t = 3,600.4s` (host x86_64 PoW-generator limited at `~7,880 bps`), and immediately committed a pre-generated `100,000`-block burst on top of `28.38M` blocks (`3.08×` RAM) in **`4.61s` (`21,708.2 bps`)** (`4.46s` / **`22,430.2 bps`** at `25.79M` blocks).
  - `lprof_validate_ms`: `86,945 ms` across `28,375,000` blocks (**`3.06 µs / block` = `326,356 bps`** pure 3-stripe 14-rule consensus validation)
  - `prof_ledger_ms`: `1,248,909 ms` (`44.01 µs / block` incl. `16.70M` out-of-core NVMe 4 KB leaf reads — **`2.11×` lower per-block ledger cost** than `QD=1`'s `93.06 µs/blk` despite reaching `15.32 GiB` vs `13.76 GiB`!), balanced across all 3 stripes (`ledger_b_jobs = 141,678`, `ledger_c_jobs = 134,639`)
  - `prof_post_ms`: `37,320 ms` (**`1.32 µs / block`**)
  - `bpm_miss_n` / `io_read_*`: **`16,702,791` BufferPool misses** (`133,811,856` sectors = **`63.81 GiB` read** in `581,515 ms` summed across `Queues 0–2` = **`34.81 µs / 4 KB read`** [`18.90 µs / read` at full `QD=63` burst], **`3.17×–5.72×` faster** than U-Boot `QD=1`'s `110.2 µs/read`, with only `1,734 ms` queue lock wait over `3,600.4s`)
  - `wal_checkpoints` / `io_write_*`: **`4,380` checkpoints** (`35,851,876` WAL pages == `35,851,876` home pages = **`8,185.4` pages/ckpt** and **`1.26` WAL pages/block**; `574,318,552` sectors = **`273.86 GiB` written** on dedicated `Queue 3` in `710,852 ms` NVMe device time with zero read/write queue head-of-line blocking)

### Unlimited Burst (`10k` / `100k` / `300k`) Campaign Matrix (`1 → 1,120,001` Blocks)

All tests below were executed sequentially against a freshly booted node starting from the genesis block (`Block 1`) up to `1,120,001` blocks (`0` unchecked across all 7 runs):

| Test Run | Blocks Sent | Accounts | Ledger Range | Target Rate | Measured TCP Stream Rate | End-to-End Wall Time | Cluster 1 Active Pipeline Time | Internal Pipeline Rate | End-to-End Commit Rate |
| :--- | ---: | ---: | :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| **Test 1 (10k Cold)** | `10,000` | `256` | `1 → 10,001` | `UNLIMITED` | **`195,965.2 bps`** (`51.03 ms`) | **`0.403s`** *(1)* | **`392 ms`** *(1)* | **`25,510.2 bps`** | **`24,791.1 bps`** *(1)* |
| **Test 2 (100k Peak)** | `100,000` | `10` | `10,001 → 110,001` | `UNLIMITED` | **`90,757.9 bps`** (`1.10s`) | **`3.43s`** | **`3,335 ms`** | **`29,985.0 bps`** | **`29,192.4 bps`** *(2)* |
| **Test 3 (100k 256-Acc)** | `100,000` | `256` | `110,001 → 210,001` | `UNLIMITED` | **`79,880.8 bps`** (`1.25s`) | **`3.92s`** | **`3,815 ms`** | **`26,212.3 bps`** | **`25,507.9 bps`** *(3)* |
| **Test 4 (300k Burst #1)** | `300,000` | `10` | `210,001 → 510,001` | `UNLIMITED` | **`37,019.9 bps`** (`8.10s`) | **`10.50s`** | **`10,186 ms`** | **`29,452.2 bps`** | **`28,584.7 bps`** |
| **Test 5 (300k Burst #2)** | `300,000` | `10` | `510,001 → 810,001` | `UNLIMITED` | **`36,847.8 bps`** (`8.14s`) | **`10.52s`** | **`10,210 ms`** | **`29,383.0 bps`** | **`28,503.7 bps`** |
| **Test 6 (300k Burst #3)** | `300,000` | `10` | `810,001 → 1,110,001` | `UNLIMITED` | **`35,896.0 bps`** (`8.36s`) | **`11.07s`** | **`10,445 ms`** | **`28,721.9 bps`** | **`27,092.4 bps`** |
| **Test 7 (10k Warm)** | `10,000` | `10` | `1,110,001 → 1,120,001` | `UNLIMITED` | **`229,905.6 bps`** (`43.50 ms`) | **`0.362s`** *(4)* | **`348 ms`** | **`28,735.6 bps`** | **`27,619.8 bps`** *(4)* |

*Notes:*
1. **Test 1 (`1 → 10,001`, 256 accounts)** includes boot-cold construction of all `256` 128-point `build_comb_16` Ed25519 tables in the `4,096`-slot `HeapCombArena`, yet still finished in **`403.37 ms` (`24,791.1 bps` E2E, `lprof_insert_ms = 78 ms` = `7.80 µs / block`)** with `0` unchecked blocks (**`2.07×` faster** than `836.86 ms` before boot pre-init + `HeapCombArena`).
2. **Test 2 (`10,001 → 110,001`, 10 accounts)** streamed `100,000` blocks in **`1.10s` (`90,757.9 bps`)** and committed all `100,000` blocks in **`3.43s` (`29,192.4 bps` E2E, `29,985.0 bps` active pipeline)** — **`+29.5%`** faster than Phase 4's `22,534.3 bps` (`4.44s`) and **`+138.3%`** faster than the `12,248.1 bps` (`8.16s`) baseline.
3. **Test 3 (`110,001 → 210,001`, 256 accounts)** jumped from `12,099.2 bps` (`8.27s`) to **`25,507.9 bps` (`3.92s`, `+110.8%`)** with `sig_ms = 1,612 ms` (`16.12 µs / block`) after eliminating set-associative collisions and shared atomic pin contention via the `4,096`-slot `HeapCombArena`.
4. **Test 7 (`1,110,001 → 1,120,001`, 10 accounts)** streamed `10,000` blocks in **`43.50 ms` (`229,905.6 bps`)** and committed end-to-end in **`362.06 ms` (`27,619.8 bps` E2E, `28,735.6 bps` pipeline)** at `1.12M`-block ledger depth (`634 MB` DB).

---

## 3. Pipeline Stage Breakdown (`24 MHz` Hardware Timer)

```mermaid
flowchart LR
    TCP["Hart 1 (Cluster 0): smoltcp Poll\n(64 KB Read + 4-Way Publish State)\n230k-251k bps Burst Ingress"] --> MP["Harts 1-3 (Cluster 0): MessageProcessor\n64-Shard Filter + 4-Way RVV PoW\nPaced Ahead of Hart 6"]
    MP --> SIG["Harts 0-7: SignatureChecker\nIn-Reg RVV Blake2b + 4096-Slot HeapCombArena\n16.12 - 17.21 us/blk lazy wait"]
    VAL["Harts 6, 5 & 7/4 (Cluster 1): 3-Stripe DAG\n8-Way RVV Hot Caches + 14 Rules\n2.76 - 2.79 us/blk (360k bps)"]
    SIG --> VAL
    VAL --> INS["Harts 6, 5 & 7/4 (Cluster 1): 3-Stripe B-Tree\nShards 0-4 || 5-10 || 11-15 + Zicond\n5.90 - 8.09 us/blk (124k-169k bps)"]
    INS --> CEM["Hart 6 + Offloaded Drop: Post-Proc\nWaker Channels + Deferred Batch Drop\n0.81 - 0.97 us/blk (-78.6%)"]
    INS -.->|"500 ms Burst Hysteresis\n(Parallel Snapshot)"| WAL["Hart 7 (Cluster 1): Async NVMe WAL\nSorted LBA DMA Flush\nOffloaded from Ledger Stripes"]
```

### Per-Block Execution Time on Cluster 1 (`100k` Peak & `900k` Multi-Burst Pipeline)

| Pipeline Stage (Cluster 1: Harts 6, 5, 7 & 4) | 100k Peak (`10k→110k`) | 300k #1 (`210k→510k`) | 300k #2 (`510k→810k`) | 300k #3 (`810k→1.11M`) | 900k Total (`ms`) | Average per Block (`900k`) | Share of Pipeline |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **`sig_ms`** (`HeapCombArena` Hazard Pins + Batched `help_verify_multi`) | `1,835 ms` (`18.35 µs`) | `5,123 ms` | **`5,075 ms`** (`16.92 µs`) | `5,164 ms` | `15,362 ms` | **`17.07 µs / blk`** *(16.12 µs @ 256-acc)* | `49.8%` |
| **`ledger_ms`** (3-Stripe Prefetch + DAG Validate + Indexed B-Tree) | **`1,419 ms`** (`14.19 µs`) | **`4,781 ms`** (`15.94 µs`) | `4,844 ms` (`16.15 µs`) | `4,996 ms` (`16.65 µs`) | **`14,621 ms`** | **`16.25 µs / blk`** (`61.6k bps`) | `47.4%` |
| ↳ **`lprof_validate_ms`** (Parallel 3-Stripe 14-Rule DAG Validation) | `279 ms` (`2.79 µs`) | **`827 ms`** (`2.76 µs`) | `834 ms` (`2.78 µs`) | `837 ms` (`2.79 µs`) | `2,498 ms` | **`2.78 µs / blk`** (`360k bps`) | *(in `ledger_ms`)* |
| ↳ **`lprof_insert_ms`** (Parallel 3-Stripe Indexed Shard Flushes) | **`590 ms`** (`5.90 µs`) | **`2,237 ms`** (`7.46 µs`) | `2,283 ms` (`7.61 µs`) | `2,427 ms` (`8.09 µs`) | `6,947 ms` | **`7.72 µs / blk`** (`130k bps`) | *(in `ledger_ms`)* |
| **`post_ms`** (Waker Events + Off-Hart-6 `try_drop_deferred_batch`) | **`81 ms`** (`0.81 µs`) | **`282 ms`** (`0.94 µs`) | `291 ms` (`0.97 µs`) | `285 ms` (`0.95 µs`) | **`858 ms`** | **`0.95 µs / blk`** *(down `-74.9%`)* | **`2.8%`** |
| **Total Active Pipeline Time** | **`3,335 ms`** | **`10,186 ms`** | **`10,210 ms`** | **`10,445 ms`** | **`30,841 ms`** | **`34.27 µs / blk`** *(33.35 µs @ 100k)* | **`100.0%`** |
| **Internal Pipeline Rate** | **`29,985.0 bps`** | **`29,452.2 bps`** | **`29,383.0 bps`** | **`28,721.9 bps`** | **`29,181.9 bps`** | — | — |
| **3-Stripe Shard Holds (`h6 / h5 / h4+h7`, `ms`)** | `436 / 501 / 585 ms` | `1,752 / 1,883 / 1,818 ms` | `1,881 / 2,037 / 1,956 ms` | `2,250 / 2,404 / 2,197 ms` | `5,883 / 6,324 / 5,971 ms` | **Balanced 3-way `(5, 6, 5)` shards** | *Harts 6, 5, 7 & 4* |

### Evolution Across Optimization Phases

| Metric | Initial Baseline | Phase 1–4 (RVV SoA + Async WAL + Event Sched) | Phase 5A (2-Stripe DAG + `.bss` Caches + `CombGuard`) | **Phase 5B (3-Stripe DAG + `4,096`-Slot `HeapCombArena` + `12 KB` L1D Comb)** | Total Improvement vs. Baseline |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Ledger + B-Tree Commit (`ledger_ms` / block)** | `37.42 µs / blk` | `20.29 µs / blk` | `16.27 µs` (`100k`) / `18.42 µs` (`900k`) | **`14.19 µs / blk` (`100k`) / `16.25 µs / blk` (`900k` @ `1.11M`)** *(5.90–7.72 µs B-Tree)* | **`-62.1%` latency (`2.64×` faster)** |
| **256-Account 100k Commit Rate** | `~6,341 bps` | `~11,800 bps` | `12,099.2 bps` (`8.27s`) | **`25,507.9 bps` (`3.92s`)** *(`26,212.3 bps` pipeline)* | **`4.02×` faster (`+110.8%` vs 5A)** |
| **Post-Processing (`post_ms` / block)** | `5.65 µs / blk` | `3.78 µs / blk` | `0.82 µs` (`100k`) / `1.19 µs` (`900k`) | **`0.81 µs / blk` (`100k`) / `0.95 µs / blk` (`900k`)** | **`-85.7%` latency (`6.98×` faster)** |
| **Peak 100k End-to-End Commit Rate** | `12,248.1 bps` (`8.16s`) | `22,534.3 bps` (`4.44s`) | `27,966.0 bps` (`3.58s`) | **`29,192.4 bps` (`3.43s`)** *(`29,985.0 bps` pipeline)* | **`+138.3%` (`2.38×` faster)** |
| **Peak TCP Burst Ingress Rate (10k)** | `21,392.0 bps` | `26,136.5 bps` | `251,000.1 bps` (`39.84 ms`) | **`229,905.6 – 251,000.1 bps`** | **`11.73×` faster** |
| **Sustained 300k / 900k End-to-End Rate** | `15,991.5 bps` (`18.76s`) | `22,083.4 bps` / `20,265.7 bps` (`900k`) | `27,319.5 bps` / `26,865.7 bps` (`900k`) | **`28,584.7 bps` (`10.50s`) / `28,046.1 bps` (`900k` in `32.09s`)** | **`+78.8%` (`300k`) / `+38.4%` (`900k`)** |

---

## 4. Architectural Optimizations & Hardware Bottleneck Analysis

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
