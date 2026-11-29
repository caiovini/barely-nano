# SpacemiT K3 Pico-ITX 10GbE SFP+ Stress Test & Endurance Report

## 1. Executive Summary

This report documents the hardware stress test and endurance benchmarks for **`barely-nano`** (`RsNano V3.0.0-no_std-k3`), a bare-metal `no_std` RISC-V Nano node running directly on the **SpacemiT K3 Pico-ITX** (`16 GB LPDDR5`, 16 RISC-V harts, 1 TB PCIe Gen3 ×4 M.2 NVMe SSD) over its onboard **Realtek RTL8127ATF 10GbE SFP+** network interface (`eth1: eth_rtl8169`).

All benchmarks preserve **100% Nano protocol integrity and RSNano consensus compatibility**:
- Every inbound `Publish` message is framed and deserialized from the TCP stream (`MessageDeserializer`).
- Every block's 32-byte Blake2b hash is computed from its raw wire fields (`StateBlock::finish_batch_16`) and validated against the network Proof-of-Work entry threshold.
- Every non-local block undergoes full Ed25519 curve decompression and signature verification (`verify_batch_16` on `VLEN=1024` A100 cores / `verify_batch_4` on `VLEN=256` X100 cores).
- Every block is validated sequentially through all 14 `BlockValidator` consensus rules (`duplicate`, `account existence`, `frontier continuity`, `burn account`, `pending receive existence & amount`, `balance underflow`, `epoch rules`, `work threshold`, and `signature status`).
- Every committed block is persisted into the 64-shard slotted-page B-Tree (`blocks`, `accounts`, `pending`, `successors`, `rep_weights`), buffered in the 12.00 GB High-DRAM Buffer Pool, and flushed to the 1 TB NVMe SSD via the dual-area checksummed Write-Ahead Log (WAL).

### Headline Performance Highlights

| Metric | Measured Result | Notes |
| :--- | :---: | :--- |
| **Firmware Binary Size (`barely-nano.bin`)** | **`4.2 MB`** | All 8-way `.bss` L2 hot caches & Ed25519 comb tables zero-initialized in `.bss` |
| **10GbE SFP+ Peak Wire Ingress (`10k` / `50k` blocks)** | **`5,994,596.5 BPS`** (`1.67 ms`) / **`1,960,514.3 BPS`** (`25.50 ms`) | `2.19 MB` / `10.94 MB` TCP payload received into 16 MB `smoltcp` RX window |
| **Peak End-to-End Node Commit Rate (`10` accounts, `50k` blks)** | **`91,780.2 BPS`** (`544.78 ms`) | Full P2P TCP ingress $\rightarrow$ Blake2b $\rightarrow$ Ed25519 $\rightarrow$ 14-rule validation $\rightarrow$ B-Tree + WAL |
| **Peak End-to-End Node Commit Rate (`256` accounts, `50k` blks)** | **`86,206.2 BPS`** (`580.00 ms`) | Unlimited `--rate 0` burst across 256 chained accounts (`0` orphans) |
| **Peak End-to-End Node Commit Rate (`256` accounts, `100k` blks)** | **`80,265.7 BPS`** (`1.25 s`) | `100,000` blocks (`21.88 MB` wire payload in `72.82 ms` = `1,373,194.8 BPS` wire rate) |
| **Peak Cold-Start Commit Rate (`256` accounts, `10k` blks)** | **`84,653.8 BPS`** (`118.13 ms`) | Cold start from Genesis (`1 → 10,001` blocks, `0` orphans) |
| **Pure 64-Shard B-Tree Ledger Commit Rate (`prof_ledger_ms`)** | **`151,515.2 BPS`** (`6.60 µs / block`) | `138,067.1 BPS` (`7.24 µs / block`) cumulative across `210,000` blocks (`Harts 5, 6, 7`) |
| **Pure Validator Setup & Hot-Cache Pre-Scan (`lprof_create_validator_ms`)** | **`387,596.9 BPS`** (`2.58 µs / block`) | 8-way `VLEN=256` (`vl=8, e32, m1`) hot caches + Send-block receive-lookup skip |
| **Pure 14-Rule Consensus Validation Rate (`lprof_validate_ms`)** | **`625,000.0 BPS`** (`1.60 µs / block`) | Zero-clone `previous_block` frontier balance resolution (`614,035.1 BPS` cumulative) |
| **Pure 3-Stripe B-Tree + WAL Insertion Rate (`lprof_insert_ms`)** | **`420,168.1 BPS`** (`2.38 µs / block`) | 3-Stripe parallel quicksort + shard-batched B-Tree mutations (`340,356.6 BPS` cumulative) |
| **Cold B-Tree Read Misses / `PrefetchReads` Dispatches** | **`0` / `0`** | 100% hit rate in 8-way `#[repr(C, align(64))]` `VLEN=256` `.bss` L2 hot caches |
| **Cross-Hart 64-Shard Lock Contention (`shard_wait_ms`)** | **`0 ms / 1 ms / 0 ms`** | Across all `210,000` blocks (`< 0.1%` of shard lock hold time) |

---

## 2. Hardware & Software Testbed

| Component | Specification |
| :--- | :--- |
| **Target Board** | **SpacemiT K3 Pico-ITX** (`16 GB` dual-channel LPDDR5 `2 × MT62F2G32D4DS` @ `0x1_0000_0000 .. 0x5_0000_0000`) |
| **CPU Clusters (16 Harts)** | **Cluster 0 & 1:** `8× X100 @ 2.4 GHz` (4-issue OoO, `VLEN=256`, `Zvkb`, `2 MB` L2 per cluster)<br>**Cluster 2 & 3:** `8× A100 @ 2.0 GHz` (`VLEN=1024`, `Zvkb`, 16-way SIMD crypto workers) |
| **Target Compilation Flags** | `riscv64gc-unknown-none-elf`, `-C target-feature=+v,+zvl256b,+zba,+zbb,+zbc,+zbs,+zicbom,+zicboz,+zicond,+zihintpause,+zvbb,+zvbc,+zvkb` |
| **Target 10GbE NIC** | Onboard **Realtek RTL8127ATF 10GbE SFP+** (`pcie@80800000` `PCIE-2` Gen3 ×2, `eth1: eth_rtl8169`, `10.10.10.2/24`, `1024` TX / `512` RX descriptors) |
| **Target NVMe Storage** | **1 TB M.2 2280 PCIe Gen3 ×4 NVMe SSD** (`pcie@80000000` `PCIE-0`, 64-bit zero-copy PRP DMA, `NVME_Q_DEPTH = 64`, `256 KB` batch transfers) |
| **Host Load Generator** | x86_64 Linux workstation with **Mellanox MT27710 ConnectX-4 Lx 10GbE SFP+** (`enp5s0f1np1`, `10.10.10.1/24`) via 10GbE SFP+ DAC cable (`OEM SFP-H10GB-CU1M`) |
| **Memory Layout** | **`3.00 GB` Heap** (`0x1_1800_0000 .. 0x1_D800_0000`), **`12.00 GB` 64-Shard Buffer Pool** (`0x1_E000_0000 .. 0x4_F000_0000`), **8-Way `#[repr(C, align(64))]` `VLEN=256` `.bss` L2 Hot Caches** (`HOT_BLOCKS` 65,536 slots, `HOT_PENDING` 32,768 slots, `HOT_ACCOUNTS` 8,192 slots, `HOT_CONF_HEIGHT` 8,192 slots, `HOT_REP_WEIGHTS` 1,024 slots, `COMB_CACHE` 2,048 slots) |

---

## 3. High-Throughput Stress Test Suite (`210,000` Blocks)

The 4-stage high-throughput stress suite streams `210,000` cryptographically signed, PoW-valid (`0xffc0000000000000`) chained `StateBlock`s (interleaved `send` and `open`/`receive` blocks) over the 10GbE SFP+ link to peering port `10.10.10.2:7075` and verifies ledger convergence via JSON-RPC (`http://10.10.10.2:7076`) and hardware telemetry (`http://10.10.10.2:7080/api/metrics`).

### Summary Across All 4 High-Throughput Runs (`1 → 210,001` Blocks)

| Test Stage | Blocks Sent | Active Accounts | Target Send Rate | 10GbE TCP Stream Time | Wire Send Rate | End-to-End Commit Time | **End-to-End Node Commit Rate** | Unchecked Orphans |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **1. Cold Open Burst (`256` Acc, `10k`)** | `10,000` | `256` | `UNLIMITED` (`--rate 0`) | **`1.92 ms`** *(peak `1.67 ms`)* | **`5,209,752.4 BPS`** *(peak **`5,994,596.5 BPS`**)* | **`118.13 ms`** | **`84,653.8 BPS`** | `0` |
| **2. Unlimited Burst (`256` Acc, `50k`)** | `50,000` | `256` | `UNLIMITED` (`--rate 0`) | `238.38 ms` *(peak **`25.50 ms`**)* | `209,746.9 BPS` *(peak **`1,960,514.3 BPS`**)* | **`580.00 ms`** | **`86,206.2 BPS`** | `0` |
| **3. High-Rate Stream (`10` Acc, `50k`)** | `50,000` | `10` | `500,000 BPS` | `315.26 ms` | `158,599.8 BPS` | **`544.78 ms`** | **`91,780.2 BPS`** | `0` |
| **4. Unlimited Burst (`256` Acc, `100k`)** | `100,000` | `256` | `UNLIMITED` (`--rate 0`) | **`72.82 ms`** | **`1,373,194.8 BPS`** | **`1.25 s`** | **`80,265.7 BPS`** | `0` |

*(Paced rate-tracking verification runs at `5,000 BPS` and `15,000 BPS` across `256` accounts tracked the generator rate with `< 0.02%` delta: `4,877.1 BPS` wire $\rightarrow$ `4,876.2 BPS` committed and `13,890.8 BPS` wire $\rightarrow$ `13,889.8 BPS` committed, `0` orphans.)*

---

## 4. Pipeline Stage & Hardware Telemetry Breakdown

Hardware CSR (`rdtime` @ 24 MHz) counters collected via `GET http://10.10.10.2:7080/api/metrics` provide cycle-accurate timing across every stage of the block processing pipeline:

### A. Per-Test Pipeline Stage Deltas (`1 → 210,001` Blocks)

| Pipeline Metric | Test 1 (`10k @ Burst`, 256 acc) | Test 2 (`50k @ Burst`, 256 acc) | Test 3 (`50k @ 500k`, 10 acc) | Test 4 (`100k @ Burst`, 256 acc) | Cumulative (`210,000` Blocks) |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **Ledger Block Count** | `1 → 10,001` | `10,001 → 60,001` | `60,001 → 110,001` | `110,001 → 210,001` | **`210,001`** (`+210,000`) |
| **Batches Processed (`prof_batches`)** | `8` (`1,250.0` blk/b) | **`30` (`1,666.7` blk/b)** | **`28` (`1,785.7` blk/b)** | **`51` (`1,960.8` blk/b)** | **`117` (`1,794.9` blk/b)** |
| **`PrefetchReads` Dispatches** | `0` | **`0`** | **`0`** | **`0`** | **`0`** (`117 - 117`) |
| **`prof_sig_ms` (Signature Sync Wait)** | `36 ms` (`3.60 µs/blk`) | **`129 ms` (`2.58 µs/blk`)** | **`136 ms` (`2.72 µs/blk`)** | `324 ms` (`3.24 µs/blk`) | **`625 ms` (`2.98 µs/blk`)** |
| **`prof_ledger_ms` (Total 64-Shard Ledger)** | **`68 ms` (`147,059 BPS`)** | **`365 ms` (`136,986 BPS`)** | **`330 ms` (`151,515 BPS`)** | **`758 ms` (`131,926 BPS`)** | **`1,521 ms` (`138,067 BPS` / `7.24 µs`)** |
| **`lprof_create_validator_ms` (Pre-Scan + Setup)** | **`27 ms` (`2.70 µs/blk`)** | **`137 ms` (`2.74 µs/blk`)** | **`130 ms` (`2.60 µs/blk`)** | **`268 ms` (`2.68 µs/blk`)** | **`562 ms` (`2.68 µs/blk` = `373,665 BPS`)** |
| **`lprof_validate_ms` (14 Consensus Rules)** | **`16 ms` (`1.60 µs/blk`)** | **`82 ms` (`1.64 µs/blk`)** | **`81 ms` (`1.62 µs/blk`)** | **`163 ms` (`1.63 µs/blk`)** | **`342 ms` (`1.63 µs/blk` = `614,035 BPS`)** |
| **`lprof_insert_ms` (3-Stripe Sort + B-Tree + WAL)** | **`25 ms` (`400,000 BPS`)** | **`146 ms` (`342,466 BPS`)** | **`119 ms` (`420,168 BPS`)** | **`327 ms` (`305,810 BPS`)** | **`617 ms` (`2.94 µs/blk` = `340,357 BPS`)** |
| **`prof_post_ms` (Events + Election Scheduler)** | `6 ms` (`0.60 µs/blk`) | **`43 ms` (`0.86 µs/blk`)** | **`44 ms` (`0.88 µs/blk`)** | **`82 ms` (`0.82 µs/blk`)** | **`175 ms` (`0.83 µs/blk`)** |
| **`shard_hold_ms_h5 / h6 / h7` (Parallel Lock Hold)** | `11 / 13 / 11 ms` | **`74 / 81 / 71 ms`** | **`78 / 78 / 69 ms`** | **`187 / 207 / 176 ms`** | **`350 / 379 / 327 ms`** |
| **`shard_wait_ms_h5 / h6 / h7` (Lock Contention)** | `0 / 0 / 0 ms` | **`0 / 0 / 0 ms`** | **`0 / 0 / 0 ms`** | **`0 / 1 / 0 ms`** | **`0 / 1 / 0 ms`** |
| **NVMe Read Misses (`io_read_n` Delta)** | `0` | **`0`** | **`0`** | **`0`** | **`0`** (`173 → 173`) |
| **WAL Checkpoints (`wal_checkpoints`)** | `4` (`1,565` pages) | `7` (`10,112` pages) | `11` (`25,720` pages) | `19` (`55,502` pages) | **`19` (`216.8 MB` WAL applied)** |

### B. Memory, Storage & NVMe I/O Health After `210,000` Blocks

- **Heap Utilization (`3.00 GB` Pool):** `328 MB` used / `2,743 MB` free (`46 MB` slab cache) — flat and bounded across all runs.
- **64-Shard NVMe B-Tree Footprint:** `62,624 KB` (`61.2 MB` across 64 shards in the `12.00 GB` High-DRAM Buffer Pool; `243,978,264` free 4 KB pages on the 1 TB NVMe SSD).
- **NVMe DMA Write Bandwidth:** `6,625` batched NVMe PRP DMA write operations transferring `1,042,416` sectors (`509.0 MiB`) in `257 ms` cumulative NVMe device time (**`~1.98 GiB/s` effective NVMe write throughput**, `1 ms` I/O wait).

---

## 5. Endurance Test Results (1-Hour Continuous Stress Run — `11,112,000` Blocks)

To validate long-term thermal, memory, 12.00 GB High-DRAM Buffer Pool, 64-shard B-Tree page split, and dual-area NVMe WAL checkpoint stability under continuous load, [`tools/nano-stress`](tools/nano-stress) was executed in continuous duration mode (`--duration 3600 --accounts 256 --rate 5000 --batch-size 1000`) for **1 hour (`3,600.3 seconds`)** directly after the initial burst suite (`460,001 → 11,572,001` blocks).

### A. 1-Hour Endurance Summary

| Endurance Metric | Start of 1-Hour Run | End of 1-Hour Run | 1-Hour Delta / Rate |
| :--- | :---: | :---: | :---: |
| **Elapsed Duration** | `t = 0.0 s` (`uptime = 1,412 s`) | `t = 3,600.3 s` (`uptime = 5,102 s`) | **`3,600.3 s` (`1.00 hour`)** |
| **Total Blocks Sent by Host (`nano-stress`)** | `0` | `11,112,000` | **`+11,112,000` blocks (`2.32 GiB` wire data)** |
| **Ledger Stored Blocks (`blocks_stored`)** | `460,001` | **`11,572,001`** | **`+11,112,000` blocks (`100.000%` committed)** |
| **Unchecked Orphans / Dropped Blocks** | `0` / `0` | **`0` / `0`** | **`0` orphans, `0` drops, `0` reconnects** |
| **Sustained Continuous Commit Rate** | `3,082.0 BPS` (`t = 30s`) | **`3,102.8 BPS` (`t = 3,585s`)** | **`3,086.4 BPS` avg** (host generator-paced; zero slowdown at `11.57M` blks) |
| **Pure 64-Shard B-Tree Ledger Time (`prof_ledger_ms`)** | `3,266 ms` | `178,380 ms` | **`175,114 ms` (`15.76 µs/blk` = `63,455.8 BPS` across `11.11M` blks)** |
| **`lprof_create_validator_ms` (Pre-Scan + Setup)** | `1,217 ms` | `38,820 ms` | **`37,603 ms` (`3.38 µs / block` = `295,508.3 BPS`)** |
| **`lprof_validate_ms` (14 Consensus Rules)** | `748 ms` | `21,124 ms` | **`20,376 ms` (`1.83 µs / block` = `545,347.5 BPS`)** |
| **`lprof_insert_ms` (3-Stripe Sort + B-Tree + WAL)** | `1,301 ms` | `118,436 ms` | **`117,135 ms` (`10.54 µs / block` = `94,864.9 BPS`)** |
| **`prof_post_ms` (Events + Election Scheduler)** | `403 ms` | `8,729 ms` | **`8,326 ms` (`0.75 µs / block`)** |
| **3-Stripe Parallel Shard Lock Hold (`h5 / h6 / h7`)** | `925 / 961 / 767 ms` | `78,310 / 102,207 / 52,333 ms` | **`77.39 s / 101.25 s / 51.57 s`** parallel B-Tree hold |
| **Cross-Hart 64-Shard Lock Wait (`h5 / h6 / h7`)** | `1 / 1 / 1 ms` | `404 / 836 / 374 ms` | **`403 / 835 / 373 ms` over `3,600.3 s` (`< 0.023%` wall time)** |
| **Heap Memory Usage (`3.00 GB` Allocator)** | `368 MB` (`2,703 MB` free) | **`388 MB` (`2,683 MB` free)** | **`+20 MB` across `11.11M` blocks (`90 MB` slab, `0` leaks)** |
| **64-Shard B-Tree Size (`db_kb` / `db_cache_mb`)** | `260,692 KB` (`254 MB`) | **`6,551,884 KB` (`6,398 MB`)** | **`6.25 GiB` B-Tree (`579.8 B/blk` incl. accounts/pending/indices)** |
| **12.00 GB Buffer Pool / NVMe Read Misses** | `173` reads (`1` BPM miss) | **`173` reads (`1` BPM miss)** | **`0` NVMe read misses over `11,112,000` blocks (`100%` RAM hit)** |
| **Dual-Area NVMe WAL Checkpoints (`wal_checkpoints`)** | `74` (`276,075` pages) | **`6,254` (`24,948,225` pages)** | **`+6,180` checkpoints (`100%` of `24.67M` WAL pages applied)** |

### B. 1-Hour Throughput Stability Timeline (Sampled Every 5 Minutes)

Across all 120 thirty-second telemetry intervals (`0s → 3,600s`), commit rate remained completely flat with zero degradation as the 64-shard B-Tree grew from **`254 MB` (`460k` blocks)** to **`6.40 GB` (`11.57M` blocks)**:

| Elapsed Time | Blocks Sent (`total_sent`) | Ledger Stored (`blocks_stored`) | Unchecked Queue | 30s Window Commit Rate | Cumulative Average Rate |
| :---: | :---: | :---: | :---: | :---: | :---: |
| `t = 30 s` | `93,000` | `553,001` | `0` | `3,082.0 BPS` | `3,082.0 BPS` |
| `t = 301 s` (5 min) | `930,000` | `1,390,001` | `0` | `3,081.8 BPS` | `3,085.4 BPS` |
| `t = 602 s` (10 min) | `1,860,000` | `2,320,001` | `0` | `3,081.8 BPS` | `3,085.0 BPS` |
| `t = 904 s` (15 min) | `2,790,000` | `3,250,001` | `0` | `3,088.8 BPS` | `3,085.9 BPS` |
| `t = 1,205 s` (20 min) | `3,720,000` | `4,180,001` | `0` | `3,083.0 BPS` | `3,085.8 BPS` |
| `t = 1,506 s` (25 min) | `4,650,000` | `5,110,001` | `0` | `3,085.3 BPS` | `3,085.9 BPS` |
| `t = 1,808 s` (30 min) | `5,580,000` | `6,040,001` | `0` | `3,077.7 BPS` | `3,085.6 BPS` |
| `t = 2,109 s` (35 min) | `6,510,000` | `6,970,001` | `0` | `3,087.3 BPS` | `3,085.5 BPS` |
| `t = 2,411 s` (40 min) | `7,440,000` | `7,900,001` | `0` | `3,083.8 BPS` | `3,085.3 BPS` |
| `t = 2,712 s` (45 min) | `8,370,000` | `8,830,001` | `0` | `3,089.0 BPS` | `3,085.5 BPS` |
| `t = 3,014 s` (50 min) | `9,300,000` | `9,760,001` | `0` | `3,080.2 BPS` | `3,085.5 BPS` |
| `t = 3,314 s` (55 min) | `10,230,000` | `10,690,001` | `0` | `3,090.7 BPS` | `3,086.0 BPS` |
| `t = 3,585 s` (59.8 min) | `11,068,000` | `11,528,001` | `0` | **`3,102.8 BPS`** | `3,086.7 BPS` |
| `t = 3,600.3 s` (60 min) | **`11,112,000`** | **`11,572,001`** | **`0`** | **`3,086.4 BPS`** | **`3,086.4 BPS`** |

### C. Key Endurance Findings

1. **Zero Packet Loss, Zero Orphans & Zero Memory Leaks Over `11.57 Million` Blocks:**
   - Every single block of the `11,112,000` blocks streamed during the 1-hour endurance run (`+460,000` prior burst blocks = `11,572,000` blocks total) was verified and committed with `unchecked = 0`, `bpq_len = 0`, and `0` TCP reconnections.
   - Heap usage in the `3.00 GB` allocator stabilized at **`388 MB` (`2,683 MB` free, `90 MB` slab cache)**—growing by only `+20 MB` while committing `11.11 million` blocks.
2. **12.00 GB High-DRAM Buffer Pool Scaling to `11.57M` Blocks (`6.40 GB` B-Tree):**
   - As the 64-shard B-Tree grew to **`6,551,884 KB` (`6.25 GiB`)**, the `12.00 GB` High-DRAM Buffer Pool (`0x1_E000_0000 .. 0x4_F000_0000`) cached all **`1,637,971` allocated 4 KB B-Tree pages** (`6,398 MB`) in LPDDR5 RAM with **`0` NVMe read misses** (`io_read_n = 173` unchanged for the entire hour).
   - Even at `11.57 million` blocks (`~180,800` blocks per shard), pure 3-core X100 64-shard B-Tree ledger processing sustained **`63,455.8 BPS` (`15.76 µs / block`)** average across the full hour (`3.38 µs/blk` validator setup, `1.83 µs/blk` 14-rule consensus validation, and `10.54 µs/blk` 3-stripe parallel sort + B-Tree + WAL insertion).
3. **Continuous Asynchronous Dual-Area NVMe WAL Integrity:**
   - Hart 7 completed **`6,180` dual-area WAL checkpoints** during the 1-hour run (`24,672,150` WAL pages = `24,672,150` applied home pages, `24,948,225` cumulative), sustaining **`~1.15 GiB/s` effective NVMe PRP DMA write bandwidth** (`395,237,440` sectors = `188.5 GiB` written in `163.38 s` cumulative device time, with only `391 ms` total I/O wait across the entire hour).

