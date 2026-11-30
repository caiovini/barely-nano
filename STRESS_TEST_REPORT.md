# SpacemiT K3 Pico-ITX 10GbE SFP+ Stress Test & Endurance Report

## 1. Executive Summary

This report documents the hardware stress test and endurance benchmarks for **`barely-nano`** (`RsNano V3.0.0-no_std-k3`), a bare-metal `no_std` RISC-V Nano node running directly on the **SpacemiT K3 Pico-ITX** (`16 GB LPDDR5`, 16 RISC-V harts, 1 TB PCIe Gen3 ×4 M.2 NVMe SSD) over its onboard **Realtek RTL8127ATF 10GbE SFP+** network interface (`eth1: eth_rtl8169`).

All benchmarks preserve **100% Nano protocol integrity and RSNano consensus compatibility**:
- Every inbound `Publish` message is framed and deserialized from the TCP stream (`MessageDeserializer`).
- Every block's 32-byte Blake2b hash is computed from its raw wire fields (`StateBlock::finish_batch_16`) and validated against the network Proof-of-Work entry threshold.
- Every non-local block undergoes full Ed25519 curve decompression, S-scalar malleability enforcement (`s[31] & 0xE0 == 0` matching RSNano `ed25519-dalek-blake2b`), and signature verification (`verify_batch_16` on `VLEN=1024` A100 cores / `verify_batch_4` on `VLEN=256` X100 cores).
- Every block is validated in causal DAG order through all 14 `BlockValidator` consensus rules (`duplicate`, `account existence`, `frontier continuity`, `burn account`, `pending receive existence & amount`, `balance underflow`, `epoch rules`, `work threshold`, and `signature status`) via lock-free 3-stripe parallel account execution across Harts 6, 5, and 7 (`BatchCommitSlot` `Release`/`Acquire` cross-stripe `send → receive` handoff).
- Every committed block is persisted into the 64-shard slotted-page B-Tree (`blocks`, `accounts`, `pending`, `successors`, `rep_weights`), buffered in the 12.00 GB High-DRAM Buffer Pool, and flushed to the 1 TB NVMe SSD via the dual-area checksummed Write-Ahead Log (WAL).

### Headline Performance Highlights

| Metric | Measured Result | Notes |
| :--- | :---: | :--- |
| **Firmware Binary Size (`barely-nano.bin`)** | **`4.1 MB`** | All 8-way `.bss` L2 hot caches & canonicalized Ed25519 comb tables in `.bss` |
| **10GbE SFP+ Peak Wire Ingress (`10k` / `50k` / `100k`)** | **`8,220,263.6`** (`1.22 ms`) / **`3,207,659.8`** (`15.59 ms`) / **`2,736,495.7 BPS`** (`36.54 ms`) | `2.19 MB` / `10.94 MB` / `21.88 MB` TCP payload ingested with `0` packet drops |
| **Peak End-to-End Node Commit Rate (`256` accounts, `100k` blks)** | **`155,227.6 BPS`** (`644.22 ms`) | **`+93.4%`** over initial `80,265.7 BPS` baseline (`+110.0%` vs earliest `73.9k` baseline; `0` orphans) |
| **Peak End-to-End Node Commit Rate (`256` accounts, `50k` blks)** | **`154,135.5 BPS`** (`324.39 ms`) | **`+78.8%`** over initial `86,206.2 BPS` baseline (`0` orphans, `0` mid-burst WAL ckpts) |
| **Peak End-to-End Node Commit Rate (`10` accounts, `50k` blks)** | **`147,732.3 BPS`** (`338.45 ms`, `suite13`) / **`142,452.5 BPS`** (`350.99 ms`, `suite16`) | **`+61.0%`** over initial `91,780.2 BPS` baseline (`500,000 BPS` paced stream, `0` orphans) |
| **Peak Cold-Start Commit Rate (`256` accounts, `10k` blks)** | **`124,139.8 BPS`** (`80.55 ms`) | **`+46.6%`** over initial `84,653.8 BPS` cold start from Genesis (`1 → 10,001` blocks) |
| **Sustained `200k` Steady-State / `210k` Full-Suite Commit Rate** | **`151,561.1 BPS`** (`1,319.60 ms`) / **`149,983.9 BPS`** (`1,400.15 ms`) | **`+77.8%`** over initial `84,378.8 BPS` (`2,488.77 ms`) full-suite aggregate (`0` orphans) |
| **Heterogeneous Ed25519 Throughput (`X100` / `A100`)** | **`57.5 – 68.9 µs / sig`** (`X100`) / **`81.6 – 85.6 µs / sig`** (`A100`) | 4-limb `X100` comb + fused `VLEN=1024` `Fe51x16` (`-62%` stack vector load/stores, `2.8×` vs baseline) |
| **Pure Hart 6 Core Throughput (`ledger + post`, cycle-normalized)** | **`8,910 – 9,256 cycles / block`** (**`237,687 – 246,908 BPS`** @ `2.20 GHz`) | **`223,642 BPS`** (`4.47 µs/blk` = `939 ms`) measured across `210,000` blocks @ `2.07 GHz` (`suite16`) |
| **Pure Validator Pre-Scan + Parallel Inserter (`cre + insr`)** | **`734,265.7 BPS`** (`1.36 µs / block` = `2,819 cyc/blk`) | `0.82 µs/blk` Loop 1 + **`0.10 µs/blk`** (`20 ms`) Loop 2 + **`0.36 µs/blk`** (`76 ms`) 3-stripe inserter |
| **Pure 14-Rule 3-Stripe Consensus Validation (`lprof_validate_ms`)** | **`1,590,909.1 BPS`** (`0.63 µs / block` = `1,301 cyc/blk`) | Lock-free DAG-ordered 3-stripe validation across Harts 6, 5 & 7 (`-56.6%` vs single-hart `304 ms`) |
| **Pure 3-Stripe B-Tree + WAL Insertion Rate (`lprof_insert_ms`)** | **`477,272.7 BPS`** (`2.10 µs / block` = `4,337 cyc/blk`) | Zero-copy `put_batch_indexed_multi` + 16-byte `BlockSortEntry` & `PendingSortEntry` |
| **Post-Commit Event & Defer-Drop Stage (`prof_post_ms`)** | **`2,592,592.6 BPS`** (`0.39 µs / block` = `798 cyc/blk`) | Deduplicated `ProcessedBlock` (`-33%` size) + off-Hart-6 `Arc<BlockContext>` drops |
| **Cross-Hart 64-Shard Lock Contention (`shard_wait_ms`)** | **`0 ms / 0 ms / 0 ms`** | Zero lock wait across Harts 5, 6, and 7 over all `210,000` blocks (`350 / 351 / 347 ms` hold) |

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

### Summary Across All 4 High-Throughput Runs (`1 → 210,001` Blocks, `suite16`)

| Test Stage | Blocks Sent | Active Accounts | Target Send Rate | 10GbE TCP Stream Time | Wire Send Rate | Initial Baseline Rate | **Optimized Commit Time (`suite16`)** | **Optimized Commit Rate** | Gain vs Baseline | Unchecked Orphans |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **1. Cold Open Burst (`256` Acc, `10k`)** | `10,000` | `256` | `UNLIMITED` (`--rate 0`) | **`1.22 ms`** | **`8,220,263.6 BPS`** | `84,653.8 BPS` (`118.13 ms`) | **`80.55 ms`** | **`124,139.8 BPS`** | **`+46.6%`** *(+90.9% vs `65.0k`)* | `0` |
| **2. Unlimited Burst (`256` Acc, `50k`)** | `50,000` | `256` | `UNLIMITED` (`--rate 0`) | **`15.59 ms`** | **`3,207,659.8 BPS`** | `86,206.2 BPS` (`580.00 ms`) | **`324.39 ms`** (`0` mid-burst WAL ckpts) | **`154,135.5 BPS`** | **`+78.8%`** *(+115.3% vs `71.6k`)* | `0` |
| **3. High-Rate Stream (`10` Acc, `50k`)** | `50,000` | `10` | `500,000 BPS` | `312.31 ms` | `160,097.8 BPS` | `91,780.2 BPS` (`544.78 ms`) | **`350.99 ms`** *(peak **`338.45 ms`** in `suite13`)* | **`142,452.5 BPS`** *(peak **`147,732.3 BPS`**)* | **`+55.2%`** *(peak **`+61.0%`**)* | `0` |
| **4. Unlimited Burst (`256` Acc, `100k`)** | `100,000` | `256` | `UNLIMITED` (`--rate 0`) | `250.24 ms` *(peak **`36.54 ms`** in `suite15`)* | `399,613.9 BPS` *(peak **`2,736,495.7 BPS`**)* | `80,265.7 BPS` (`1,245.86 ms`) | **`644.22 ms`** (`0` mid-burst WAL ckpts) | **`155,227.6 BPS`** | **`+93.4%`** *(+110.0% vs `73.9k`)* | `0` |
| **Steady-State (`t2 + t3 + t4`, `200k`)** | **`200,000`** | `10–256` | Mixed | — | — | `84,361.9 BPS` (`2,370.64 ms`) | **`1,319.60 ms`** | **`151,561.1 BPS`** | **`+79.7%`** *(+106.4% vs `73.4k`)* | **`0`** |
| **Aggregate (`1 → 210,001` Blocks)** | **`210,000`** | `10–256` | Mixed | — | — | `84,378.8 BPS` (`2,488.77 ms`) | **`1,400.15 ms`** | **`149,983.9 BPS`** | **`+77.8%`** *(+105.5% vs `73.0k`)* | **`0`** |

*(Note on PMIC DVFS clock scaling: `hart_mhz` hardware cycle counters recorded OpenSBI/PMIC thermal frequency stepping on the X100 cluster across boots (`2,200 MHz` $\rightarrow$ `2,070 MHz` in `suite16` $\rightarrow$ `1,931 MHz` in `suite12`), while A100 cores stayed pinned at `1,799 MHz`. Paced rate-tracking verification runs at `5,000 BPS` and `15,000 BPS` across `256` accounts tracked the generator rate with `< 0.02%` delta and `0` orphans.)*

---

## 4. Pipeline Stage & Hardware Telemetry Breakdown

Hardware CSR (`rdtime` @ 24 MHz and per-hart `mcycle`/`add`-chain calibration) counters collected via `GET http://10.10.10.2:7080/api/metrics` provide cycle-accurate timing across every stage of the block processing pipeline:

### A. Per-Test Pipeline Stage Deltas (`suite16`, `1 → 210,001` Blocks @ `2,070 MHz` X100 / `1,799 MHz` A100)

| Pipeline Metric | Test 1 (`10k @ Burst`, 256 acc) | Test 2 (`50k @ Burst`, 256 acc) | Test 3 (`50k @ 500k`, 10 acc) | Test 4 (`100k @ Burst`, 256 acc) | Cumulative (`210,000` Blocks) |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **Ledger Block Count** | `1 → 10,001` | `10,001 → 60,001` | `60,001 → 110,001` | `110,001 → 210,001` | **`210,001`** (`+210,000`) |
| **Batches Processed (`prof_batches`)** | `8` (`1,250.0` blk/b) | **`27` (`1,851.9` blk/b)** | **`32` (`1,562.5` blk/b)** | **`52` (`1,923.1` blk/b)** | **`119` (`1,764.7` blk/b)** |
| **3-Stripe Completion (`stripe1 / stripe2`)** | **`15 / 15`** (`100%`) | **`53 / 53`** (`100%`) | **`63 / 63`** (`100%`) | **`103 / 103`** (`100%`) | **`234 / 234` (`100.0%` 3-stripe)** |
| **`prof_prescan_ms` + `prof_sigwait_ms`** | `2 ms` + `18 ms` | `11 ms` + `64 ms` | `13 ms` + `109 ms` | `18 ms` + `99 ms` | **`44 ms` (`0.21 µs/blk`) + `290 ms` (`1.38 µs/blk`)** *(`98%+` active 4-lane self-help)* |
| **`prof_ledger_ms` (Total 64-Shard Ledger)** | **`49 ms` (`204,082 BPS`)** | **`200 ms` (`250,000 BPS`)** | **`178 ms` (`280,899 BPS`)** | **`431 ms` (`232,019 BPS`)** | **`858 ms` (`244,755 BPS` / `4.09 µs/blk`)** *(down **`-39.5%`** from `1,417 ms`)* |
| ↳ **`lprof_loop1_ms` (Pre-Scan + DRAM Prefetch)** | `8 ms` (`0.80 µs/blk`) | `44 ms` (`0.88 µs/blk`) | `35 ms` (`0.70 µs/blk`) | `86 ms` (`0.86 µs/blk`) | **`173 ms` (`0.82 µs/blk` = `1,705 cyc/blk`)** |
| ↳ **`lprof_loop2_ms` (3-Stripe Validator Lookup)** | **`1 ms` (`0.10 µs/blk`)** | **`5 ms` (`0.10 µs/blk`)** | **`3 ms` (`0.06 µs/blk`)** | **`11 ms` (`0.11 µs/blk`)** | **`20 ms` (`0.10 µs/blk` = `197 cyc/blk`, `-83.2%`)** |
| ↳ **`lprof_inserter_ms` (3-Stripe `BlockInserter`)** | `3 ms` (`0.30 µs/blk`) | `19 ms` (`0.38 µs/blk`) | `16 ms` (`0.32 µs/blk`) | `38 ms` (`0.38 µs/blk`) | **`76 ms` (`0.36 µs/blk` = `749 cyc/blk`, `-68.5%`)** |
| **`lprof_validate_ms` (3-Stripe 14 Rules)** | **`17 ms` (`1.70 µs/blk`)** | **`32 ms` (`0.64 µs/blk`)** | **`24 ms` (`0.48 µs/blk`)** | **`59 ms` (`0.59 µs/blk`)** | **`132 ms` (`0.63 µs/blk` = `1,301 cyc/blk`, `-56.6%`)** |
| **`lprof_insert_ms` (3-Stripe Sort + B-Tree + WAL)** | **`17 ms` (`588,235 BPS`)** | **`98 ms` (`510,204 BPS`)** | **`95 ms` (`526,316 BPS`)** | **`230 ms` (`434,783 BPS`)** | **`440 ms` (`2.10 µs/blk` = `4,337 cyc/blk`, `477,273 BPS`)** |
| ↳ **Pending Partition + 3-Stripe Shard Sorts** | `1 ms` + `2 ms` | `5 ms` + `11 ms` | `3 ms` + `7 ms` | `11 ms` + `22 ms` | **`20 ms` (`0.10 µs/blk`) + `42 ms` (`0.20 µs/blk`)** |
| **`prof_post_ms` (Events + Deferred Batch Drop)** | **`4 ms` (`0.40 µs/blk`)** | **`18 ms` (`0.36 µs/blk`)** | **`22 ms` (`0.44 µs/blk`)** | **`37 ms` (`0.37 µs/blk`)** | **`81 ms` (`0.39 µs/blk` = `798 cyc/blk`, `2.59M BPS`)** |
| **`shard_hold_ms_h5 / h6 / h7` (Parallel Lock Hold)** | `12 / 12 / 12 ms` | **`73 / 73 / 74 ms`** | **`78 / 79 / 78 ms`** | **`186 / 186 / 183 ms`** | **`350 / 351 / 347 ms`** (`< 1.2%` stripe imbalance) |
| **`shard_wait_ms_h5 / h6 / h7` (Lock Contention)** | `0 / 0 / 0 ms` | **`0 / 0 / 0 ms`** | **`0 / 0 / 0 ms`** | **`0 / 0 / 0 ms`** | **`0 / 0 / 0 ms`** |
| **NVMe Read Misses (`io_read_n` Delta)** | `0` | **`0`** | **`0`** | **`0`** | **`0`** (`144 → 144`) |
| **WAL Checkpoints (`wal_checkpoints`, Idle-Drained)** | `1` (`1,556` pages) | `0` (`0` pages) | `3` (`8,519` pages) | `4` (`15,505` pages) | **`8` (`25,580` pages = `99.9 MiB` WAL applied in `317 ms`)** |

### B. Cycle-Normalized Optimization Progression (`210,000` Blocks)

| Optimization Milestone | X100 Clock | `create + inserter` | `validate` | `insert` (`pend_part` / `sorts`) | `post` | **Total Hart 6 Core** | **`@ 2.20 GHz` Core Ceiling** |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Round 1 (`suite7`)** — In-place RVV `Fe51x16` + `BlockSortEntry` + 3-stripe `rep_weights` | `2,200 MHz` | `5,668 cyc/blk` | `3,646 cyc/blk` | `5,238 cyc/blk` (`450` / `660`) | `2,053 cyc/blk` | `16,605 cyc/blk` | `132,492 BPS` |
| **Round 2a (`suite8`)** — `PreScanMeta` + `PendingSortEntry` + `ProcessedBlock` + `512 B` `BlockContext` | `2,070 MHz` | `5,944 cyc/blk` | `3,006 cyc/blk` | `4,653 cyc/blk` (`207` / `394`) | `858 cyc/blk` | `14,460 cyc/blk` | `152,139 BPS` |
| **Round 2b (`suite9`)** — Dedicated Hart 5 barrier + DRAM prefetches + zero-clone `SavedBlock` drain | `1,931 MHz` | `5,591 cyc/blk` | `2,860 cyc/blk` | `4,579 cyc/blk` (`175` / `368`) | **`680 cyc/blk`** | `13,710 cyc/blk` | `160,466 BPS` |
| **Round 3 (`suite11`)** — Ahead-prefetched `put_batch_indexed` (`-18.4%`) + zero-clone `validate_owned` + X100 4-limb comb | `1,931 MHz` | `5,057 cyc/blk` | `2,795 cyc/blk` | `4,414 cyc/blk` (`184` / `349`) | `763 cyc/blk` | `13,030 cyc/blk` | `168,846 BPS` |
| **Round 4A (`suite12`)** — Fused RVV `VLEN=1024` `Fe51x16` (`81.6 µs/sig`) + DAG-ordered 3-stripe validation across Harts 6, 5 & 7 (`-66%` val+inserter) | `1,931 MHz` | **`2,814 cyc/blk`** | **`1,195 cyc/blk`** | **`4,257 cyc/blk`** (`202` / `395`) | **`644 cyc/blk`** | **`8,910 cyc/blk`** | **`246,908 BPS`** (`269,360` @ `2.4 GHz`) |
| **Round 4B–D (`suite16`)** — Idle-drained `WAL_MORE_DIRTY` + FIFO sync sigs + Cluster 0 L2 `[0, 3]` executor + L1-hot 8×A100 (`85.6 µs/sig`) + `300 µs` Hart 1 wire hysteresis (**`155,227.6 BPS` e2e**) | `2,070 MHz` | **`2,819 cyc/blk`** | **`1,301 cyc/blk`** | **`4,337 cyc/blk`** (`197` / `414`) | `798 cyc/blk` | **`9,256 cyc/blk`** | **`237,687 BPS`** (**`155,228 BPS`** measured e2e) |

### C. Crypto Worker Distribution, Memory & NVMe I/O Health After `210,000` Blocks (`suite16`)

- **13-Hart Hybrid Signature Verification (`5 × X100 + 8 × A100`, `210,000` blocks):** `8,013` fused 16-lane RVV `VLEN=1024` batches (`127,977` lanes = `15.97 / 16` lane fill, `85.6 µs/sig` across dedicated L1-hot A100 Harts `8..15`) + `20,500` 4-lane `VLEN=256` / 4-limb comb batches across X100 Harts `0..4` (`68.9 µs/sig` overall; `57.5–64.8 µs/sig` during `t2` & `t4`) and Hart 6 self-help, with only `23` scalar fallbacks (`0.011%`).
- **Heap Utilization (`3.00 GB` Pool):** `312 MB` used / `2,759 MB` free (`27 MB` cache-line-aligned slab cache) — flat and bounded across all runs, with `BlockContext` halved to `512 B` and `FastBatchMap` slot arrays heap-boxed (`< 3 KB` stack frame).
- **64-Shard NVMe B-Tree Footprint:** `62,132 KB` (`60.7 MB` across 64 shards in the `12.00 GB` High-DRAM Buffer Pool; `243,978,387` free 4 KB pages on the 1 TB NVMe SSD).
- **NVMe DMA Write Bandwidth & Wear Reduction:** `1,734` batched NVMe PRP DMA write operations (`-69.6%` fewer write commands via burst-deferred `WAL_MORE_DIRTY` idle draining) transferring `409,800` sectors (`200.1 MiB`) in `131 ms` cumulative NVMe device time (**`~1.53 GiB/s` effective NVMe write throughput**, `0 ms` I/O wait).

---

## 5. Endurance Test Results (1-Hour Continuous Stress Run — `10,947,000` Blocks)

To validate long-term thermal, memory, 12.00 GB High-DRAM Buffer Pool, 64-shard B-Tree page split, and dual-area NVMe WAL checkpoint stability under continuous load on the Round 4 (`suite16`) firmware, [`tools/nano-stress`](tools/nano-stress) was executed in continuous duration mode (`--duration 3600 --accounts 256 --rate 5000 --batch-size 1000`) for **1 hour (`3,600.4 seconds`)** starting from a fresh Genesis boot (`1 → 10,947,001` blocks).

### A. 1-Hour Endurance Summary (`suite16` Build)

| Endurance Metric | Start of 1-Hour Run | End of 1-Hour Run | 1-Hour Delta / Rate |
| :--- | :---: | :---: | :---: |
| **Elapsed Duration** | `t = 0.0 s` (`uptime = 214 s`) | `t = 3,600.4 s` (`uptime = 3,820 s`) | **`3,600.4 s` (`1.00 hour`)** |
| **Total Blocks Sent by Host (`nano-stress`)** | `0` | `10,947,000` | **`+10,947,000` blocks (`2.29 GiB` wire data)** |
| **Ledger Stored Blocks (`blocks_stored`)** | `1` | **`10,947,001`** | **`+10,947,000` blocks (`100.000%` committed)** |
| **Unchecked Orphans / Dropped Blocks** | `0` / `0` | **`0` / `0`** | **`0` orphans, `0` drops, `0` reconnects** |
| **Sustained Continuous Commit Rate** | `3,034.7 BPS` (`t = 30s`) | **`3,042.8 BPS` (`t = 3,569s`)** | **`3,040.5 BPS` avg** (host generator-paced; zero slowdown at `10.95M` blks) |
| **Pure 64-Shard B-Tree Ledger Time (`prof_ledger_ms`)** | `0 ms` | `131,467 ms` | **`131,467 ms` (`12.01 µs/blk` = `83,268.0 BPS`, `+31.2%` vs pre-Round-4 `63,456 BPS`)** |
| **`lprof_create_validator_ms` + `lprof_inserter_ms`** | `0 ms` + `0 ms` | `23,160 ms` + `6,369 ms` | **`23,160 ms` (`2.12 µs/blk` = `472,668 BPS`) + `6,369 ms` (`0.58 µs/blk` = `1.72M BPS`)** |
| **`lprof_validate_ms` (3-Stripe 14 Consensus Rules)** | `0 ms` | `11,325 ms` | **`11,325 ms` (`1.03 µs / block` = `966,622.5 BPS`, `+77.3%` vs `545,348 BPS`)** |
| **`lprof_insert_ms` (3-Stripe Sort + B-Tree + WAL)** | `0 ms` | `88,266 ms` | **`88,266 ms` (`8.06 µs / block` = `124,022.8 BPS`, `+30.7%` vs `94,865 BPS`)** |
| **`prof_post_ms` (Events + Deferred Batch Drop)** | `0 ms` | `4,999 ms` | **`4,999 ms` (`0.46 µs / block` = `2,189,838 BPS`, `+64.1%` faster)** |
| **3-Stripe Parallel Shard Lock Hold (`h5 / h6 / h7`)** | `0 / 0 / 0 ms` | `76,987 / 76,584 / 57,073 ms` | **`76.99 s / 76.58 s / 57.07 s`** parallel B-Tree hold |
| **Cross-Hart 64-Shard Lock Wait (`h5 / h6 / h7`)** | `0 / 0 / 0 ms` | `309 / 386 / 282 ms` | **`309 / 386 / 282 ms` over `3,600.4 s` (`< 0.011%` wall time)** |
| **Heap Memory Usage (`3.00 GB` Allocator)** | `281 MB` (`2,790 MB` free) | **`322 MB` (`2,749 MB` free)** | **`320 MB → 322 MB` (`+2 MB` across last `9.12M` blocks, `5 MB` slab, `0` leaks)** |
| **64-Shard B-Tree Size (`db_kb` / `db_cache_mb`)** | `528 KB` (`0 MB`) | **`6,189,116 KB` (`6,044 MB`)** | **`5.90 GiB` B-Tree (`578.9 B/blk` incl. accounts/pending/indices)** |
| **12.00 GB Buffer Pool / NVMe Read Misses** | `176` reads (`1` BPM miss) | **`176` reads (`1` BPM miss)** | **`0` NVMe read misses over `10,947,000` blocks (`100%` RAM hit)** |
| **Dual-Area NVMe WAL Checkpoints (`wal_checkpoints`)** | `3` (`11` pages) | **`4,225` (`17,290,337` pages)** | **`+4,222` checkpoints (`-31.7%` fewer ckpts; `100%` of `17.29M` WAL pages applied)** |

### B. 1-Hour Throughput & Heap Stability Timeline (Sampled Every 5 Minutes)

Across all 120 thirty-second telemetry intervals (`0s → 3,600s`), commit rate and heap footprint remained flat (`320–322 MB` heap) with zero degradation as the 64-shard B-Tree grew from **`528 KB` (`1` block)** to **`6.19 GB` (`10.95M` blocks)**:

| Elapsed Time | Blocks Sent (`total_sent`) | Ledger Stored (`blocks_stored`) | Unchecked Queue | Heap / B-Tree Cache | 30s Window Rate | Cumulative Avg Rate |
| :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `t = 30 s` | `92,000` | `92,001` | `0` | — | `3,034.7 BPS` | `3,034.7 BPS` |
| `t = 302 s` (5 min) | `920,000` | `920,001` | `0` | `317 MB` / `494 MB` | `3,043.7 BPS` | `3,038.8 BPS` |
| `t = 605 s` (10 min) | `1,840,000` | `1,840,001` | `0` | `320 MB` / `998 MB` | `3,049.2 BPS` | `3,040.9 BPS` |
| `t = 907 s` (15 min) | `2,760,000` | `2,760,001` | `0` | `320 MB` / `1,507 MB` | `3,039.9 BPS` | `3,041.0 BPS` |
| `t = 1,210 s` (20 min) | `3,680,000` | `3,680,001` | `0` | `320 MB` / `2,006 MB` | `3,037.7 BPS` | `3,040.9 BPS` |
| `t = 1,512 s` (25 min) | `4,600,000` | `4,600,001` | `0` | `320 MB` / `2,511 MB` | `3,037.6 BPS` | `3,040.9 BPS` |
| `t = 1,815 s` (30 min) | `5,520,000` | `5,520,001` | `0` | `320 MB` / `3,018 MB` | `3,036.1 BPS` | `3,041.2 BPS` |
| `t = 2,087 s` (35 min) | `6,348,000` | `6,348,001` | `0` | `320 MB` / `3,522 MB` | `3,039.8 BPS` | `3,041.4 BPS` |
| `t = 2,389 s` (40 min) | `7,268,000` | `7,268,001` | `0` | `320 MB` / `4,024 MB` | `3,037.0 BPS` | `3,041.1 BPS` |
| `t = 2,691 s` (45 min) | `8,186,000` | `8,186,001` | `0` | `320 MB` / `4,526 MB` | `3,038.1 BPS` | `3,040.9 BPS` |
| `t = 2,994 s` (50 min) | `9,106,000` | `9,106,001` | `0` | `321 MB` / `5,032 MB` | `3,034.1 BPS` | `3,040.9 BPS` |
| `t = 3,296 s` (55 min) | `10,025,000` | `10,025,001` | `0` | `321 MB` / `5,537 MB` | `3,028.7 BPS` | `3,040.9 BPS` |
| `t = 3,569 s` (59.5 min) | `10,853,000` | `10,853,001` | `0` | — | **`3,042.8 BPS`** | `3,040.8 BPS` |
| `t = 3,600.4 s` (60 min) | **`10,947,000`** | **`10,947,001`** | **`0`** | **`322 MB` / `6,044 MB`** | **`3,031.6 BPS`** | **`3,040.5 BPS`** |

### C. Key Endurance Findings

1. **Zero Packet Loss, Zero Orphans, Zero Thermal Resets & Flat `320–322 MB` Heap Over `10.95 Million` Blocks:**
   - Every single block of the `10,947,000` blocks streamed during the 1-hour endurance run was cryptographically verified and committed with `unchecked = 0`, `bpq_len = 0`, and `0` TCP reconnections.
   - Heap usage in the `3.00 GB` allocator reached `320 MB` by minute 10 (`1.84M` blocks) and finished at **`322 MB` (`2,749 MB` free, `5 MB` slab cache)** at minute 60 (`10.95M` blocks) — a `+2 MB` delta across `9.12 million` blocks (`66 MB` lower peak heap than pre-Round-4's `388 MB`).
2. **12.00 GB High-DRAM Buffer Pool & `+31.2%` Higher Ledger Efficiency at `6.04 GB` B-Tree Depth:**
   - As the 64-shard B-Tree grew to **`6,189,116 KB` (`5.90 GiB`)**, the `12.00 GB` High-DRAM Buffer Pool (`0x1_E000_0000 .. 0x4_F000_0000`) cached all **`1,547,279` allocated 4 KB B-Tree pages** (`6,044 MB`) in LPDDR5 RAM with **`0` NVMe read misses** (`io_read_n = 176` unchanged for the entire hour).
   - Even across `322,504` small paced mini-batches (`~33.9` blocks/batch) reaching `~171,000` blocks per shard, pure 3-stripe 64-shard B-Tree ledger processing sustained **`83,268.0 BPS` (`12.01 µs / block`)** average across the full hour (`+31.2%` over pre-Round-4's `63,455.8 BPS`), with 3-stripe 14-rule consensus validation averaging **`966,622.5 BPS` (`1.03 µs/blk`, `+77.3%`)** and `< 0.011%` cross-hart shard lock wait (`309 / 386 / 282 ms` over `3,600.4 s`).
3. **30.0% Lower NVMe SSD Write Amplification & Continuous Dual-Area WAL Integrity:**
   - Burst-deferred `WAL_MORE_DIRTY` checkpointing reduced 1-hour dual-area WAL checkpoints by **`31.7%`** (`6,180` $\rightarrow$ **`4,222` checkpoints**, `17,290,326` WAL pages = `17,290,326` applied home pages) and cut total NVMe sectors written by **`30.0%`** (`188.5 GiB` $\rightarrow$ **`132.1 GiB`** = `276,982,928` sectors in `108.81 s` cumulative NVMe device time, **`~1.21 GiB/s`** effective NVMe PRP DMA write bandwidth, and only `329 ms` total I/O wait across the entire hour).

