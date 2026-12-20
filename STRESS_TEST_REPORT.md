# SpacemiT K3 Pico-ITX 10GbE SFP+ Stress Test & Endurance Report

## 1. Executive Summary

This report documents the hardware stress test and endurance benchmarks for **`barely-nano`** (`RsNano V3.0.0-no_std-k3`), a bare-metal `no_std` RISC-V Nano node running directly on the **SpacemiT K3 Pico-ITX** (`16 GB LPDDR5`, 16 RISC-V harts, 1 TB PCIe Gen3 ×4 M.2 NVMe SSD) over its onboard **Realtek RTL8127ATF 10GbE SFP+** network interface (`eth1: eth_rtl8169`).

All benchmarks preserve **100% Nano protocol integrity and RSNano consensus compatibility**:
- Every inbound `Publish` message is framed and deserialized from the TCP stream (`MessageDeserializer`).
- Every block's 32-byte Blake2b hash is computed from its raw wire fields (`StateBlock::finish_batch_16`) and validated against the network Proof-of-Work entry threshold.
- Every non-local block undergoes full Ed25519 curve decompression, S-scalar malleability enforcement (`s[31] & 0xE0 == 0` matching RSNano `ed25519-dalek-blake2b`), and signature verification (`verify_batch_16` on `VLEN=1024` A100 cores / `verify_batch_4` on `VLEN=256` X100 cores).
- Every block is validated in causal DAG order through all 14 `BlockValidator` consensus rules (`duplicate`, `account existence`, `frontier continuity`, `burn account`, `pending receive existence & amount`, `balance underflow`, `epoch rules`, `work threshold`, and `signature status`) via lock-free 3-stripe parallel account execution across Harts 6, 5, and 7 (`BatchCommitSlot` `Release`/`Acquire` cross-stripe `send → receive` handoff).
- Every committed block is persisted via the **`SHARDSH5` Hybrid Storage Engine**: immutable compact `SavedBlock` bodies (`<= 240 B`) are streamed sequentially into a **3-stripe append-only Block Value Log (`VLOG`)**, while the **64-shard `MAX_KEYS = 128` slotted-page B-Tree** (`blocks` `9 B`/`41 B` `VLOG` pointers, `accounts`, compact `33..=48 B` `pending`, `rep_weights`) is buffered in the **`11.26 GiB` High-DRAM Buffer Pool** (`75%` = `8.25 GiB` dirty coalescing window) and committed crash-safely to the 1 TB PCIe Gen3 ×4 NVMe SSD via **8 hardware NVMe queues (`QD=64`)** and a **dedicated `Hart 14` asynchronous `256 MB` (`65,536`-page) zero-copy `FUA` + inline RVV `vle64.v` (`WAL_CMT2`) Write-Ahead Log**.

### Headline Performance Highlights

| Metric | Measured Result | Notes |
| :--- | :---: | :--- |
| **Firmware Binary Size (`barely-nano.bin`)** | **`4.1 MB`** | All 8-way `.bss` L2 hot caches & canonicalized Ed25519 comb tables in `.bss` |
| **10GbE SFP+ Peak Wire Ingress (`10k` / `50k` / `100k`)** | **`8,220,263.6`** (`1.22 ms`) / **`3,207,659.8`** (`15.59 ms`) / **`2,736,495.7 BPS`** (`36.54 ms`) | `2.19 MB` / `10.94 MB` / `21.88 MB` TCP payload ingested with `0` packet drops |
| **Peak In-DRAM Node Commit Rate (`256` acc, `100k` / `50k` blks)** | **`155,227.6 BPS`** (`644.22 ms`) / **`154,135.5 BPS`** (`324.39 ms`) | **`135k–155k BPS`** across cold-boot & steady-state bursts (`+93.4%` vs `80.3k` baseline; `0` orphans) |
| **Peak In-DRAM Node Commit Rate (`10` acc, `50k` blks)** | **`147,732.3 BPS`** (`338.45 ms`, `suite13`) / **`142,452.5 BPS`** (`350.99 ms`, `suite16`) | **`+61.0%`** over initial `91,780.2 BPS` baseline (`500,000 BPS` paced stream, `0` orphans) |
| **Peak Cold-Start Commit Rate (`256` accounts, `10k` blks)** | **`124,139.8 BPS`** (`80.55 ms`) | **`+46.6%`** over initial `84,653.8 BPS` cold start from Genesis (`1 → 10,001` blocks) |
| **Sustained `200k` Steady-State / `210k` Full-Suite Commit Rate** | **`151,561.1 BPS`** (`1,319.60 ms`) / **`149,983.9 BPS`** (`1,400.15 ms`) | **`+77.8%`** over initial `84,378.8 BPS` (`2,488.77 ms`) full-suite aggregate (`0` orphans) |
| **Out-of-Core Burst Commit Rate @ `116.7M` Blocks (`51.85 GiB` DB)** | **`39,839.0 BPS`** (`50,000` blks in `1.26 s`, `116,686,001 → 116,736,001`) | **`4.6×` larger than RAM** (`30.65 GiB` B-Tree + `21.20 GiB` `VLOG`; `3 × QD=63` NVMe 4 KB reads, `0` orphans) |
| **Out-of-Core Continuous Rate @ `65.5M` Blocks (`28.96 GiB` DB)** | **`66,079.0 BPS`** (`t = 20m`, `9.67M` NVMe leaf misses) | Concurrent `Queues 0..2` NVMe reads + `Queue 3` (`Hart 14`) **`450 ms` / `256 MB` `vle64.v`+`FUA` WAL** |
| **1-Hour Unthrottled Out-of-Core Endurance (`1 → 116,686,001` blks)** | **`116,686,000` blocks (`32,412.8 BPS` 1-hr avg)** | **`+53.7%` (`+40.75M` blks)** vs `75.93M` inline B-Tree baseline; `51.85 GiB` NVMe ledger, `0` orphans |
| **Live Ledger Pruning (`enable_pruning = true`, `1 → 62.99M` blks)** | **`84,799.9 BPS` (`100k` in-DRAM)** / **`77,620.3 BPS` (`100k` @ `62.99M`)** | **`55,846.6 BPS`** 15-min E2E avg (`+50.29M` blks cemented across `11.00 GiB` crossing to `21.83 GiB`, `vlog_kb = 0`, **`0 MB` `db_kb` growth** over `+700k` `Change` blks) |
| **Live Mainnet Multi-Day Soak (`4d 21h 44m`, `227.17M` blks)** | **`423,831 s` uptime (`0` stalls/panics)** / **`1.78 GiB/day` SSD writes** | **`73.90 GiB`** unpruned live ledger (`6.56×` RAM), `227,171,458 / 227,171,508` confirmed (`99.99998%`), `864 MB` flat heap, `2.68 ms` avg WAL ckpt, `0` drift on `/api/recount_repair` |
| **256 MB Zero-Copy `FUA` + RVV `vle64.v` WAL Checkpoint (`Hart 14`)** | **`450 ms / 256 MB`** (`65,536` pages; `6.37 s` total NVMe flush in 1 hr) | **`7.4×` faster** than LLVM `vlseg8e8.v` (`3,343 ms`); **`98.94%`** full 3-stripe execution on Harts `5, 6, 7` |
| **Heterogeneous Ed25519 Throughput (`X100` / `A100`)** | **`57.5 – 68.9 µs / sig`** (`X100`) / **`81.6 – 85.6 µs / sig`** (`A100`) | 4-limb `X100` comb + fused `VLEN=1024` `Fe51x16` (`-62%` stack vector load/stores, `2.8×` vs baseline) |
| **Pure Hart 6 Core Throughput (`ledger + post`, cycle-normalized)** | **`8,910 – 9,256 cycles / block`** (**`237,687 – 246,908 BPS`** @ `2.20 GHz`) | **`223,642 BPS`** (`4.47 µs/blk` = `939 ms`) measured across `210,000` blocks @ `2.07 GHz` (`suite16`) |
| **Pure Validator Pre-Scan + Parallel Inserter (`cre + insr`)** | **`734,265.7 BPS`** (`1.36 µs / block` = `2,819 cyc/blk`) | `0.82 µs/blk` Loop 1 + **`0.10 µs/blk`** (`20 ms`) Loop 2 + **`0.36 µs/blk`** (`76 ms`) 3-stripe inserter |
| **Pure 14-Rule 3-Stripe Consensus Validation (`lprof_validate_ms`)** | **`1,590,909.1 BPS`** (`0.63 µs / block` = `1,301 cyc/blk`) | Lock-free DAG-ordered 3-stripe validation across Harts 6, 5 & 7 (`-56.6%` vs single-hart `304 ms`) |
| **Pure 3-Stripe B-Tree + WAL Insertion Rate (`lprof_insert_ms`)** | **`477,272.7 BPS`** (`2.10 µs / block` = `4,337 cyc/blk`) | Zero-copy `put_batch_indexed_multi` + 16-byte `BlockSortEntry` & `PendingSortEntry` |
| **Post-Commit Event & Defer-Drop Stage (`prof_post_ms`)** | **`2,592,592.6 BPS`** (`0.39 µs / block` = `798 cyc/blk`) | Deduplicated `ProcessedBlock` (`-33%` size) + off-Hart-6 `Arc<BlockContext>` drops |
| **Cross-Hart 64-Shard Lock Contention (`shard_wait_ms`)** | **`0 ms / 0 ms / 0 ms`** (`210k` in-RAM) / **`< 1.85%`** (`116.7M` 1-hr) | Zero lock wait in-RAM; `17.0×` reduction in `Hart 14` WAL shard-lock hold (`504.8 s → 29.8 s`) |

---

## 2. Hardware & Software Testbed

| Component | Specification |
| :--- | :--- |
| **Target Board** | **SpacemiT K3 Pico-ITX** (`16 GB` dual-channel LPDDR5 `2 × MT62F2G32D4DS` @ `0x1_0000_0000 .. 0x5_0000_0000`) |
| **CPU Clusters (16 Harts)** | **Cluster 0 & 1:** `8× X100 @ 2.4 GHz` (4-issue OoO, `VLEN=256`, `Zvkb`, `2 MB` L2 per cluster)<br>**Cluster 2 & 3:** `8× A100 @ 2.0 GHz` (`VLEN=1024`, `Zvkb`, 16-way SIMD crypto workers) |
| **Target Compilation Flags** | `riscv64gc-unknown-none-elf`, `-C target-feature=+v,+zvl256b,+zba,+zbb,+zbc,+zbs,+zicbom,+zicboz,+zicond,+zihintpause,+zvbb,+zvbc,+zvkb` |
| **Target 10GbE NIC** | Onboard **Realtek RTL8127ATF 10GbE SFP+** (`pcie@80800000` `PCIE-2` Gen3 ×2, `eth1: eth_rtl8169`, `10.10.10.2/24`, `1024` TX / `512` RX descriptors) |
| **Target NVMe Storage** | **1 TB M.2 2280 PCIe Gen3 ×4 NVMe SSD** (`pcie@80000000` `PCIE-0`, **8 I/O Queues × `QD=64`** per-hart lock-free PRP1/PRP2 zero-copy DMA: `Queues 0..2` = Harts `6, 5, 7` Ledger Stripes + `VLOG`, `Queue 3` = `Hart 14` async `256 MB` WAL + scatter home writes, `Queues 4..7` = reader harts; `16 × 128 KB` = `2 MB`/doorbell pipelined sequential writes, `QD <= 63` 4 KB scatter I/O, native NVMe `FUA` commit writes) |
| **Host Load Generator** | x86_64 Linux workstation with **Mellanox MT27710 ConnectX-4 Lx 10GbE SFP+** (`enp5s0f1np1`, `10.10.10.1/24`) via 10GbE SFP+ DAC cable (`OEM SFP-H10GB-CU1M`) |
| **Memory & Storage Layout** | **`3.00 GB` Heap** (`0x1_1800_0000 .. 0x1_D800_0000`), **`11.26 GiB` (`11,520 MB`) 64-Shard Buffer Pool** (`0x1_E000_0000 .. 0x4_B000_0000`, `75%` = `8.25 GiB` dirty coalescing watermark) + **`2 × 256 MB` Page-Aligned Zero-Copy WAL Buffers** + **`3 × 4 MB` 3-Stripe `VLOG` Rings**, **8-Way `#[repr(C, align(64))]` `VLEN=256` `.bss` L2 Hot Caches** (`HOT_BLOCKS` 65,536 slots, `HOT_PENDING` 32,768 slots, `HOT_ACCOUNTS` 8,192 slots, `HOT_CONF_HEIGHT` 8,192 slots, `HOT_REP_WEIGHTS` 1,024 slots, `COMB_CACHE` 2,048 slots) |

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

---

## 6. 1-Hour Unthrottled Out-of-Core Endurance Benchmark (`116,686,001` Blocks / `51.85 GiB` NVMe Ledger)

While Section 5 validated paced endurance (`10.95M` blocks / `5.90 GiB` B-Tree fitting `100%` inside LPDDR5 DRAM), true bare-metal production readiness requires sustaining maximum unthrottled ingestion **far beyond physical RAM capacity** (`4.6×` larger than the `11.26 GiB` Buffer Pool) without database bloat, SSD cache-flush stalls, or stripe serialization.

To push the SpacemiT K3 Pico-ITX and its 1 TB PCIe Gen3 ×4 NVMe SSD to their physical limits, `tools/nano-stress` was executed **completely unthrottled** (`--duration 3600 --accounts 256 --rate 0 --batch-size 2000`) for **1 full hour (`3,600 seconds`)**, followed immediately by a pre-generated **`50,000`-block out-of-core burst** on top of the resulting **`116.7 million`-block (`51.85 GiB`) NVMe ledger**.

### A. `SHARDSH5` Out-of-Core Storage & NVMe Architecture

Six targeted systems optimizations transformed out-of-core endurance from **`75.93M` blocks (`21,083.3 BPS`)** to **`116.69M` blocks (`32,412.8 BPS` 1-hr average, `39,839.0 BPS` out-of-core burst)** while preserving `100%` Nano protocol and crash-recovery semantics:

1. **8-Queue (`QD=64`) Per-Hart Zero-Copy PCIe Gen3 NVMe PRP Driver (`common/src/nvme.rs`):**
   - Replaced U-Boot's single-queue bounce-buffered driver with a bare-metal 8-queue (`NVME_Q_DEPTH = 64`) PCIe Gen3 ×4 driver performing direct 64-bit `PRP1`/`PRP2` DMA into High-DRAM (`0x1_0000_0000 .. 0x4_D000_0000`).
   - Isolates `Queues 0..2` for Ledger Stripe Harts `6, 5, 7` (`QD <= 63` parallel 4 KB leaf reads + `256 KB` sequential `VLOG` bursts), `Queue 3` exclusively for `Hart 14` background WAL + scatter home writes (`16 × 128 KB` = `2 MB`/doorbell pipelined writes), and `Queues 4..7` for RPC/network readers.
   - Uses NVMe **`Force Unit Access` (`FUA`, `CDW12` bit 30)** on the 4 KB `WAL_CMT2` commit sector (with automatic `NVMe Flush` fallback if unsupported), avoiding global volatile write-cache stalls across concurrent queues.
2. **`SHARDSH5` 3-Stripe Append-Only Block Value Log (`VLOG`, `common/src/storage/vlog.rs`):**
   - Separates immutable compact `SavedBlock` payloads (`<= 240 B`, padded so records never cross a 4 KB NVMe sector boundary) into 3 lock-free sequential stripes (`4 MB` in-RAM ring per stripe, flushed in `256 KB` sequential DMA bursts to a `512 GiB` NVMe `VLOG` region before WAL commit).
   - Shrinks `TABLE_BLOCKS` B-Tree leaf values from `~217 B` inline blocks down to **`9 B`** (`[0x80, vlog_addr_le]` when `successor == 0`, true for all frontier sends/receives) or **`41 B`** (`[0xC0, vlog_addr_le, successor_32]` once superseded), with full `SHARDSH4` inline backward compatibility.
3. **Compact Variable-Length `PendingInfo` (`33..=48 B`) & Dense `MAX_KEYS = 128` B-Tree Leaves (`common/src/storage/btree.rs`):**
   - Encodes decimal-scaled / zero-trimmed `Amount` payloads in `35 B` (vs fixed `49 B`) and raises slotted B-Tree leaf capacity from `MAX_KEYS = 64` to **`128`** (`page_is_full_for_insert` exact leaf byte-headroom check), packing up to **`78–80` block index entries per 4 KB leaf** and cutting total B-Tree footprint per block by **`> 51%`** (`~552.7 B/blk` inline $\rightarrow$ **`~263.6 – 282.1 B/blk`** across `blocks` + `pending` + `accounts` + internal nodes).
   - Doubles the number of block/pending index entries cached inside the **`11.26 GiB` LPDDR5 Buffer Pool** from `~21M` blocks to **`~45M` blocks** before the first NVMe random read miss occurs.
4. **Dedicated `Hart 14` Asynchronous `256 MB` (`65,536`-Page) Zero-Copy WAL (`common/src/storage/wal.rs`):**
   - Moved `try_run_wal_bg_flush()` off `Hart 7` (`Ledger-C`) onto dedicated A100 `Hart 14` (`set_wal_bg_dedicated_hart(true)`), keeping Harts `5, 6, 7` in **`98.94%` full 3-stripe execution** (`286,076 / 289,129` batches) while `Hart 14` still contributes **`6,952,866` Ed25519 signature verifications** during its `30%` idle WAL headroom.
   - `PageAlignedVec` (`align(4096)`) buffers + `BufferPool::mark_clean_batch` + lock-free `SHARD_WATERMARK` atomic refresh cut `Hart 14`'s 64-shard lock hold **`17.0×`** (`504.8 s` $\rightarrow$ **`29.8 s`** across the full hour).
5. **Explicit Inline RVV 1.0 `vle64.v` (`e64, m4`) WAL Checksum (`WAL_CMT2`):**
   - Replaced LLVM's auto-vectorized microcoded `vlseg8e8.v` byte-gather in `checksum_v2_update` (and bypassed Rust's unstable `#[cfg(target_feature = "v")]` gate on `no_std` stable/nightly builds by gating on `#[cfg(target_arch = "riscv64")]`) with 6 lines of explicit unit-stride RVV 1.0 `vle64.v` (`e64, m4`, `256 B`/loop), accelerating `256 MB` (`65,536`-page) WAL checkpoints **`7.4×`** from `3,343 ms` down to **`450 ms`** (`> 568 MB/s` end-to-end checksum + NVMe DMA + `FUA` commit).
6. **`75%` (`8.25 GiB`) Dirty Buffer Pool Watermark Coalescing (`common/src/storage/bpm.rs`):**
   - Raised `needs_checkpoint_watermark()` from `25%` (`2.75 GiB`) to **`75%` (`8.25 GiB`)** so repeated block/account/pending updates coalesce in LPDDR5 RAM before flushing (`1.75×` total NVMe write amplification across the first `35.27M` blocks; `-34.2%` fewer WAL checkpoints than Run 2 while committing `+6.12M` more blocks).

### B. 3-Way 1-Hour (`3,600 s`) Unthrottled Endurance Progression

All three runs started from a wiped Genesis ledger (`1` block) under identical power (`200W` PSU) and load-generator parameters (`--duration 3600 --accounts 256 --rate 0 --batch-size 2000`):

| 1-Hour Endurance Metric | **Run 1: Inline `SHARDSH4` Baseline** (`64`-Key Inline B-Tree, `64 MB` WAL) | **Run 2: `SHARDSH5` + 3-Stripe `VLOG`** (`128 MB` WAL on `Hart 14`, `MAX_KEYS=64`) | **Run 3: Final `SHARDSH5` Production** (`MAX_KEYS=128` + `256 MB FUA` + `vle64.v` + `75%` WM) | **Total Gain (Run 3 vs Run 1)** |
| :--- | :---: | :---: | :---: | :---: |
| **Ledger Blocks Committed (`3,600 s`)** | `75,932,001` (`+75.93M`) | `110,568,001` (`+110.57M`) | **`116,686,001` (`+116.69M`)** | **`+53.7%` (`+40,754,000` blks)** |
| **1-Hour Sustained Average Commit Rate** | `21,083.3 BPS` | `30,713.3 BPS` | **`32,412.8 BPS`** | **`+53.7%` (`+11,329.5 BPS`)** |
| **Unchecked Orphans / Recount Drift** | `0` / `0` | `0` / `0` | **`0` / `0` (`sum == 116,686,001`)** | **`100.000%` exact convergence** |
| **64-Shard B-Tree Footprint (`db_kb`)** | `41,967,900 KB` (`40.02 GiB`) | `30,478,492 KB` (`29.07 GiB`) | **`32,139,560 KB` (`30.65 GiB`)** | **`-49.9%` B-Tree bytes / block** (`566 B → 282 B`) |
| **3-Stripe `VLOG` Footprint (`vlog_kb`)** | — *(inline in B-Tree)* | `21,060,563 KB` (`20.09 GiB`) | **`22,225,897 KB` (`21.20 GiB`)** | **`51.85 GiB` total NVMe ledger (`4.6×` RAM)** |
| **WAL Checkpoints (`wal_checkpoints`)** | `8,854` (`73.88M` pages) | `2,342` (`76.64M` pages) | **`1,541` (`100.79M` pages)** | **`5.75×` fewer checkpoints** |
| **NVMe Flush Calls / Time (`io_flush_n` / `ms`)** | `18,040` flushes | `9,368` flushes (`58.78 s`) | **`3,082` flushes (`6.37 s` total!)** | **`5.85×` fewer flushes (`9.2×` less flush wait)** |
| **WAL Checkpoint Time (`wal_ckpt_ms`)** | `2,044,000 ms` | `3,475,307 ms` (`96.5%` `Hart 14`) | **`2,531,516 ms` (`70.3%` `Hart 14`)** | **`450 ms / 256 MB` (`30%` spare `Hart 14` duty)** |
| **`Hart 14` Shard-Lock Hold (`shard_hold_ms`)** | — *(ran on `Hart 7`)* | `504,769 ms` | **`29,758 ms`** | **`17.0×` lower WAL lock hold** |
| **`Hart 6` Active Block Processing Duty** | — | `1,926,100 ms` (`53.5%`) | **`3,245,770 ms` (`90.2%`)** | **`+68.5%` active ledger compute utilization** |
| **3-Stripe Full Concurrency (`stripe2/stripe1`)** | degraded during `Hart 7` WAL | `99.9%+` | **`98.94%` (`286,076 / 289,129`)** | Lock-free 3-stripe execution preserved |
| **Heap Memory Usage (`3.00 GB` Pool)** | `421 MB` (`2,650 MB` free) | `651 MB` (`2,420 MB` free) | **`651 MB` (`2,420 MB` free, `61 MB` slab)** | Flat & bounded (`+256 MB` = zero-copy WAL) |

### C. Run 3 (`116,686,001` Blocks) Timeline & Hardware Telemetry Breakdown

*Note on host generator mode:* In `--duration 3600` mode, `tools/nano-stress` executes `generate_batch(2000)` $\rightarrow$ TCP send $\rightarrow$ `block_count` RPC serially on a single thread (`~29 ms`/batch), capping the host sender at **`~68,400 BPS`** while the ledger fits in RAM (`K3`'s internal processing rate at `35.27M` blocks was **`106,685 BPS`** = `330.6 s` active `Hart 6` time). Pre-generated `--blocks` bursts bypass host generation overhead and measure true K3 speed (**`135k–155k BPS`** in-RAM; **`39,839.0 BPS`** out-of-core at `116.7M` blocks).

| Elapsed Point | Stored Blocks | B-Tree + `VLOG` (`Total DB`) | Buffer Pool Misses (`bpm_miss_n`) | WAL Checkpoints (`NVMe Written`) | Measured Window / Cumulative Rate | Operational Regime |
| :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| **`t ~ 8.5 min`** (`u=523s`) | `35,271,252` | `9.04 + 6.41 GiB` (**`15.45 GiB`**) | **`0`** (`100%` RAM hit) | **`44`** (`27.12 GiB` = **`1.75×` WA**) | **`68,368 BPS`** *(internal K3: **`106,685 BPS`**)* | In-DRAM B-Tree + sequential `VLOG` (`450 ms`/ckpt) |
| **`t ~ 20 min`** (`u=1,228s`) | `65,532,636` | `17.05 + 11.90 GiB` (**`28.96 GiB`**) | `9,671,164` (`2.6×` RAM) | `428` (`221.3 GiB` written) | **`66,079 BPS`** *(cumul. `54.5k BPS`)* | True out-of-core inside NVMe SSD pSLC cache |
| **`t ~ 41 min`** (`u=2,486s`) | `98,990,966` | `25.81 + 18.21 GiB` (**`44.02 GiB`**) | `38,412,910` (`3.9×` RAM) | `1,089` (`558.4 GiB` written) | **`26,596 BPS`** *(21m out-of-core avg)* | Deep out-of-core (`Hart 6` `87.8%` active duty) |
| **`t = 60.0 min`** (`u=3,715s`) | **`116,686,001`** | **`30.65 + 21.20 GiB` (`51.85 GiB`)** | **`64,336,902`** (`4.6×` RAM) | **`1,541`** (`791.0 GiB` written) | **`32,412.8 BPS` 1-hr avg** | Past `~600 GiB` nonstop TLC folding; `0` orphans |
| **Post-Run `50k` Burst** | **`116,736,001`** | **`30.66 + 21.21 GiB` (`51.87 GiB`)** | `+~28,000` leaf reads | `0` mid-burst (`8.25 GiB` window) | **`39,839.0 BPS`** (`50,000` in `1.26 s`) | **True out-of-core burst speed @ `116.7M` blks** |

#### Final 1-Hour Hardware Telemetry Counters (`GET /api/metrics` @ `116,686,001` Blocks)

- **Hart 6 Pipeline Breakdown (`90.2%` Active Block Processing Duty = `3,245,770 ms` / `3,600,000 ms`):**
  - `prof_sig_ms = 90,140 ms` (`0.77 µs/blk`) | `prof_ledger_ms = 3,114,709 ms` (`26.69 µs/blk` incl. out-of-core NVMe 4 KB leaf reads) | `prof_post_ms = 40,921 ms` (`0.35 µs/blk` = `2.85M BPS`).
  - Inside `prof_ledger_ms`: `lprof_create_validator_ms = 483,771 ms` (`4.15 µs/blk`) | `lprof_inserter_ms = 50,579 ms` (`0.43 µs/blk` = `2.31M BPS`) | **`lprof_validate_ms = 60,943 ms` (`0.52 µs/blk` = `1,914,674 BPS` across `116.69M` blocks!)** | `lprof_insert_ms = 2,506,510 ms` (`21.48 µs/blk`, dominated by `64.34M` out-of-core 4 KB B-Tree leaf reads).
- **Balanced 3-Stripe Parallelism & NVMe Random Read IOPS (`Queues 0..2`):**
  - `bpm_miss_n = 64,336,902` (`249.0 GiB` across `65,275,065` NVMe 4 KB read ops, `io_read_wait_ms = 2,774 ms`), evenly balanced across Harts `5, 6, 7`: **`21,102,873` / `21,325,158` / `21,892,987` misses** (`1,987.4 s` / `2,005.2 s` / `2,053.4 s` cumulative `bpm_miss_ms`, **`~94 µs`** per 4 KB PCIe Gen3 NVMe random read across 3 parallel queues = **`~31,900` parallel 4 KB random read IOPS**).
  - 3-stripe shard-lock hold `shard_hold_ms_h5/h6/h7 = 2,440.1 s / 2,485.4 s / 2,528.1 s` (`< 3.5%` spread across 1 hour!), with cross-hart lock wait `shard_wait_ms_h5/h6/h7 = 59.8 s / 66.7 s / 53.2 s` (**`< 1.85%`** of wall time).
- **13-Hart Heterogeneous Ed25519 Verification (`116,686,000` Signatures Verified):**
  - `verify16_calls = 4,885,670` (`75,342,643` lanes verified on `VLEN=1024` A100 Harts `8..14`, including **`6,952,866` signatures verified by `Hart 14`** between WAL flushes!) + `verify4_calls = 10,313,567` (`VLEN=256` X100 Harts `0..4, 6`), with only `89,089` scalar fallbacks (`0.076%`).
- **Full 64-Shard Post-Endurance Integrity Audit (`/api/recount_start` + Cold `VLOG` RPC):**
  - Parallel 64-shard B-Tree recount completed with `done = true`, `accounts = 257` (`Genesis` + `256` stress accounts × `455,804` blocks + `257`), **`sum_block_count = 116,686,001` (`100.000%` exact match with `TABLE_META` header)**, and **`orphan_conf_entries = 0`**.
  - Cold `blocks_info` JSON-RPC queries on `VLOG` block #1 (`1403154CB4...`, written at `t = 0.01s`) and block #431,906 (`641BE54219...`) returned full 216-byte state blocks, Ed25519 signatures, PoW, balances, and dynamic `successor` pointers reconstructed seamlessly from the 3-stripe NVMe `VLOG` + compact `41 B` `TABLE_BLOCKS` cell.

### D. Post-Endurance Out-of-Core Burst (`116,686,001 → 116,736,001` Blocks) & Throughput Regimes

Immediately after the 1-hour endurance run completed, a pre-generated **`50,000`-block burst** (`--blocks 50000 --accounts 10 --rate 500000 --target 10.10.10.2:7075 --rpc http://10.10.10.2:7076 --network dev`) was executed directly against the **`51.85 GiB` (`116,686,001`-block) out-of-core ledger**:

- **10GbE TCP Stream Time:** `320.89 ms` (`10,937.50 KB` = **`155,819.0 BPS`** wire send rate)
- **Ledger Block Growth:** `116,686,001 → 116,736,001` (**`+50,000` blocks**, `unchecked = 0`)
- **End-to-End Commit Time & Rate:** **`1.26 s` (`39,839.0 BPS`)**

Together, the benchmarks characterize all four hardware operating regimes of `barely-nano` on the SpacemiT K3 Pico-ITX:

| Operating Regime | Ledger Footprint | Measured Sustained / Burst Rate | Hardware Bottleneck |
| :--- | :---: | :---: | :--- |
| **1. Cold-Boot / In-DRAM Operation** (`0 .. ~45M` blocks) | `< 11.26 GiB` B-Tree (`100%` LPDDR5) | **`135,000 – 155,228 BPS`** (`106.7k+` continuous) | Pure 16-hart CPU + LPDDR5 bandwidth (`0` NVMe reads) |
| **2. Out-of-Core Burst / Normal Network Sync** (`@ 116.7M+` blocks) | **`51.85 GiB+` (`4.6×` RAM)** | **`39,839.0 BPS`** | `3 × QD=63` PCIe Gen3 NVMe 4 KB random leaf read IOPS (`8.25 GiB` RAM absorbs dirty writes) |
| **3. Continuous Unthrottled Out-of-Core (Inside SSD pSLC Cache)** | `15.5 .. 44.0 GiB` (`45M .. 99M` blks) | **`26,596 – 66,079 BPS`** | Concurrent `Queues 0..2` NVMe 4 KB reads + `Queue 3` (`Hart 14`) `512 MB` WAL/Home DMA |
| **4. Nonstop Torture Past Consumer SSD pSLC Exhaustion** (`> 600 GiB` written) | `44.0 .. 51.85 GiB` (`99M .. 116.7M` blks) | **`15,000 – 18,000 BPS`** (**`32,412.8 BPS`** 1-hr avg) | Consumer TLC NAND internal folding under nonstop multi-hundred-GiB writes; recovers immediately to **`39.8k BPS`** once idle |

---

## 7. Live Ledger Pruning (`enable_pruning = true`) Burst, Flat-DB Recycling & Out-of-Core (`62,985,545` Blocks / `21.83 GiB`) Endurance Benchmarks

When `enable_pruning = true` is configured, `SHARDSH5` automatically disables append-only `VLOG` writes (`vlog_pages = 0` on freshly formatted drives, allocating **`~930.0 GiB`** across the 64 B-Tree shards + **`1 GiB`** `Hart 14` `WAL_CMT2` zero-copy WAL while preserving `VLOG` read access on pre-existing `SHARDSH5` ledgers). Storing blocks inline in `TABLE_BLOCKS` ensures `BtreeBlockStore::del_pruned` reclaims **100% of pruned block payloads** directly onto each shard's `first_free_page` freelist (`vlog_kb = 0` permanently), leaving only `42 B` `TABLE_PRUNED` tombstones (`BlockBloom` negative-lookup guarded).

To validate concurrent 16-hart block ingestion, real-time `ConfirmAck` vote verification + `ConfirmingSet` cementation, cooperative `256`-block background pruning (`step_ongoing_pruning`), B-Tree `first_free_page` leaf recycling, and out-of-core Clock eviction past K3's **`11.00 GiB` (`11,264 MB`)** LPDDR5 Buffer Pool, the node was booted on `NanoDevNetwork` with:

```toml
[node.experimental]
enable_pruning = true
max_pruning_age = 5
max_pruning_depth = 1
```

and stressed from Genesis (`Block 1`) up to **`62,985,545` blocks (`22,887,296 KB` / `21.83 GiB` DB = `1.99×` the `11.00 GiB` Buffer Pool)** over the 10GbE SFP+ DAC link (`10.10.10.2:7075`) using `tools/nano-stress --confirm`.

### A. Single-Block Pruning Invariant & Free-Page Recycling Matrix (`1 → 12,393,545` Blocks)

| Phase / Workload | Blocks Streamed (`Ledger Range`) | Active Accounts | Sustained / Burst `BPS` | Post-Pass Cemented / `blocks_pruned` (`%`) | Exact Unpruned Frontiers | Storage / Free-List Notes |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| **1. Cold `10k` Warmup** (`Chained + Confirm`, `rate=0`) | `+10,000` (`1 → 10,001`) | `64` (`65` tot) | **`76,155.9 BPS`** (`131.31 ms`, `6.51M` wire) | `10,001` / **`9,935`** (`99.34%`) | **`66`** *(`65` + `1` Gen)* | `db = 6.36 MB`, `vlog = 0 KB`, `0` unchecked |
| **2. `100k` Max Burst** (`Chained + Confirm`, `rate=0`) | `+100,000` (`10,001 → 110,001`) | `256` (`321` tot) | **`84,799.9 BPS`** (`1.18s`, `1.67M` wire; `155.0k` pipe) | `110,001` / **`109,679`** (`99.71%`) | **`322`** *(`321` + `1` Gen)* | `0 / 2 / 0 ms` shard lock wait |
| **3A. `120s` Max-Rate `Change`** (`rate=0`, `--confirm`) | `+8,852,000` (`449.5k → 9.30M`) | `256` (`577` conf) | **`73,598.5 BPS`** (`74,922.1` win; `33.5k/s` prune) | `8,962,257` / **`8,961,679`** (`99.994%`) | **`578`** *(`577` + `1` Gen)* | **`+304,861` pages (`1.16 GiB`) reclaimed** (`62.4k/s` idle prune) |
| **3B. `90s` Paced `Change`** (`rate=25000`, `--confirm`) | `+1,684,000` (`9.30M → 10.99M`) | `256` (`833` conf) | **`18,649.2 BPS`** (`+0` unchecked delta) | `10,646,257` / **`10,645,423`** (`99.992%`) | **`834`** *(`833` + `1` Gen)* | `+3 MB` `db_kb` over first `+560k` blks (`2,566 → 2,569 MB`) |
| **3C. `60s` Flat-DB Proof** (`Change + Confirm`, `256` reps) | `+1,408,000` (`10.99M → 12.39M`) | `256` (`1,089` conf) | **`23,328.2 BPS`** (`+0` unchecked delta) | `12,054,257` / **`12,053,167`** (`99.991%`) | **`1,090`** *(`1,089` + `1` Gen)* | **`0 MB` `db_kb` growth** over first `+700k` blks; **`+1.40 MiB` (`+0.05%`)** over `+1.41M` blks (`~365 MB` bodies) |

- **Flat `TABLE_BLOCKS` & Zero `VLOG` Proof:** Across Phase 3C (`+1,408,000` `Change` blocks reassigning stake across 256 uniform 64-shard representatives = `~365 MB` of unpruned block bodies), `db_kb` remained **100% flat at `2,674 MB` (`0 MB` growth)** across the first `+700,000` blocks and grew by only **`+1,436 KB` (`+1.40 MiB` / `+0.05%` = `1.02 B/block`)** across all `+1,408,000` blocks as B-Tree page splits recycled reclaimed pages from `first_free_page` (`304,861` freed pages = `1.16 GiB`), while `vlog_kb` remained **`0 KB`**.

### B. 15-Minute (`900.5s`) Unthrottled Endurance Crossing the `11.00 GiB` (`11,264 MB`) Buffer Pool (`12.39M → 62.69M` Blocks)

To drive the live-pruned 64-shard B-Tree past K3's **`11,264 MB` (`11.00 GiB`)** LPDDR5 Buffer Pool under simultaneous 16-hart Ed25519 verification, 3-stripe DAG commit, live `ConfirmAck` cementation, `Hart 14` `WAL_CMT2` flushing, and cooperative pruning, `nano-stress` streamed unreceived `Chained` sends (`+35..48 B` compact `TABLE_PENDING` entry + `42 B` `TABLE_PRUNED` tombstone per block) unthrottled (`--duration 900 --accounts 256 --batch-size 4000 --rate 0 --confirm`) for 15 minutes (**`+50,292,000` blocks committed & cemented at `55,846.6 BPS` 15-min E2E average**, `+0` unchecked delta, `0` TCP reconnects, `vlog = 0 MB`):

| Regime | Elapsed (`s`) | Ledger Blocks (`Cemented`) | `blocks_pruned` | `DB` Size (`MB`) | `Cache` (`11,264 MB` Pool) | `BPM` Misses (`bpm_miss_n`) | `WAL` Ckpts | `Heap` (`MB`) | 30s Window `BPS` | Cumulative `avg BPS` |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **In-DRAM + Free-List Reuse** | `30s` | `14,457,545` (`14.11M`) | `12,899,887` | `2,682 MB` | `2,577 MB` | `223,931` | `223` | `907 MB` | **`68,794.8 BPS`** | `68,794.8 BPS` |
| **In-DRAM (`<50%` Pool)** | `180s` | `24,705,545` (`24.36M`) | `19,090,351` | `5,559 MB` | `5,401 MB` | `223,934` | `232` | `935 MB` | **`70,198.0 BPS`** | `68,336.8 BPS` |
| **In-DRAM (`75%` Dirty Mark)** | `300s` | `32,857,545` (`32.51M`) | `24,214,391` | `8,458 MB` | `8,254 MB` | `223,934` | `237` | `936 MB` | **`68,601.5 BPS`** | `68,052.1 BPS` |
| **In-DRAM (`99.7%` Pool)** | `420s` | `40,918,025` (`40.57M`) | `28,042,871` | `11,487 MB` | `11,233 MB` | `226,853` | `303` | `971 MB` | **`67,600.8 BPS`** | `67,776.3 BPS` |
| **`11.00 GiB` Pool Crossing** | **`450s`** | **`42,792,826` (`42.44M`)** | **`28,668,409`** | **`12,266 MB`** | **`11,264 MB` (`Cap`)** | **`433,789`** | **`330`** | **`971 MB`** | **`62,441.6 BPS`** *(`-7.6%`)* | **`67,421.0 BPS`** |
| **Out-of-Core (`1.29×` RAM)** | `541s` | `47,770,288` (`47.42M`) | `29,622,903` | `14,484 MB` | `11,264 MB` (`Cap`) | `2,147,638` | `408` | `974 MB` | **`50,754.6 BPS`** | `65,375.3 BPS` |
| **Out-of-Core (`1.47×` RAM)** | `631s` | `51,941,649` (`51.59M`) | `30,118,008` | `16,497 MB` | `11,264 MB` (`Cap`) | `4,655,123` | `484` | `975 MB` | **`45,685.1 BPS`** | `62,641.9 BPS` |
| **Out-of-Core (`1.68×` RAM)** | `751s` | `56,917,833` (`56.57M`) | `30,582,903` | `18,955 MB` | `11,264 MB` (`Cap`) | `8,683,178` | `585` | `982 MB` | **`40,405.6 BPS`** | `59,243.1 BPS` |
| **Out-of-Core (`1.85×` RAM)** | `841s` | `60,550,255` (`60.20M`) | `30,885,239` | `20,803 MB` | `11,264 MB` (`Cap`) | `12,214,790` | `664` | `987 MB` | **`40,894.0 BPS`** | `57,214.4 BPS` |
| **Out-of-Core (`1.95×` RAM)** | **`900.5s`** | **`62,685,545` (`62.35M`)** | **`31,054,711`** *(→`33.52M`)* | **`22,008 MB` (`21.49 GiB`)** | **`11,264 MB` (`Cap`)** | **`14,612,532`** (`43.5 µs/miss` Stripes `0..2`) | **`747`** | **`1,003 MB`** | **`35,377.2 BPS`** | **`55,846.6 BPS`** |

- **Smooth `11.00 GiB` Transition & Balanced 3-Stripe Out-of-Core Execution:** In-DRAM (`t = 0..420s`, `12.39M → 40.92M` blocks), K3 sustained **`68,000 – 70,198 BPS`** commit + cementation alongside **`~38,070` blocks/sec** of live concurrent pruning. Crossing `cache_mb = 11,264 MB` (`t = 420s → 450s`) produced only a **`-7.6%` step (`67,600.8 → 62,441.6 BPS`, zero cliff)**, settling into a **`38,860 – 45,700 BPS`** out-of-core plateau up to `21.49 GiB` (`14.61M` NVMe 4 KB reads evenly split across Harts `5, 6, 7`: `3.97M / 4.22M / 4.12M` misses at **`43.59 / 44.21 / 42.80 µs / read`**).

### C. Unlimited-Rate (`--rate 0`) `100,000`-Block Peak Bursts on Top of the `62.99M`-Block (`21.83 GiB`, `1.99×` RAM) Pruned Ledger

Executed immediately on top of the `62.69M → 62.99M` out-of-core ledger while background pruning continued advancing (`blocks_pruned` reaching `33,522,017`):

| Unlimited `100,000`-Block Peak Burst (`256` Accounts, `rate = 0`) | Ledger Range (`DB` Size) | 10GbE TCP Wire Rate | End-to-End Wall Time | **Peak Node Commit `BPS`** | Retention vs. In-DRAM `--confirm` |
| :--- | :--- | ---: | ---: | ---: | ---: |
| **In-DRAM Baseline** (`Chained + Confirm`) | `10,001 → 110,001` (`58 MB`) | `1,670,924.0 BPS` (`59.85 ms`) | `1.18s` | **`84,799.9 BPS`** | `100.0%` |
| **Out-of-Core Burst #1** (`Chained`, `@ 1.95×` RAM) | `62,685,545 → 62,785,545` (`21.49 GiB`) | **`1,520,321.5 BPS`** (`65.78 ms`) | **`1.48s`** | **`67,557.3 BPS`** | **`79.67%`** *(`+69.6%` vs `39.8k` unpruned)* |
| **Out-of-Core Burst #2** (`Chained + Confirm`, `@ 1.97×` RAM) | `62,785,545 → 62,885,545` (`21.66 GiB`) | `392,674.2 BPS` (`254.66 ms`) | **`2.18s`** *(`+100k` cemented)* | **`45,894.5 BPS`** | **`54.12%`** *(incl. live `ConfirmAck` cementing)* |
| **Out-of-Core Burst #3** (`Change`, `@ 1.99×` RAM) | `62,885,545 → 62,985,545` (`21.83 GiB`) | **`2,034,220.9 BPS`** (`49.16 ms`) | **`1.29s`** | **`77,620.3 BPS`** | **`91.53%`** |

---

## 8. Live Mainnet Multi-Day Soak Test (`4d 21h 44m` Continuous Uptime, `227.17M` Blocks / `73.90 GiB` NVMe Ledger)

To complement the synthetic 10GbE `dev`-network stress benchmarks with real-world production validation, the SpacemiT K3 Pico-ITX was run continuously on the **live Nano mainnet** (`network = "live"`, `108–112` peers, `~82M–85M` NANO online stake) on a full unpruned **`SHARDSH5` ledger (`73.90 GiB` = `33.15 GiB` B-Tree + `40.75 GiB` `VLOG`, `6.56×` the `11.00 GiB` Buffer Pool)** for nearly **5 consecutive days (`4d 21h 43m 51s` / `423,831 s`)**.

### A. Multi-Day Live Mainnet Telemetry Progression (`GET /api/metrics`)

| Snapshot (`uptime_sec`) | `blocks_stored` | `blocks_confirmed` (`Gap`) | Peers / Online Stake | Heap Used / DB Cache | Ledger Size (`B-Tree + VLOG`) | WAL Checkpoints (`Avg ms`) | Cumulative NVMe Writes (`Flush Avg`) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **`0d 03h 53m`** (`13,958 s`) | `227,009,160` | `227,008,458` (`702`) | `112` / `82.20M` NANO | `1,042 MB` / `11,159 MB` | `73.86 GiB` (`33.14 + 40.72`) | `2,361` (`2.65 ms`) | `0.32 GiB` (`0.98 ms`) |
| **`0d 21h 59m`** (`79,129 s`) | `227,031,503` | `227,031,453` (`50`) | `112` / `84.87M` NANO | `801 MB` / `11,264 MB` | `73.87 GiB` (`33.14 + 40.72`) | `12,114` (`2.67 ms`) | `1.52 GiB` (`0.99 ms`) |
| **`3d 10h 38m`** (`297,451 s`) | `227,121,361` | `227,121,312` (`49`) | `108` / `81.94M` NANO | `858 MB` / `11,264 MB` | `73.89 GiB` (`33.15 + 40.74`) | `47,840` (`2.68 ms`) | `6.20 GiB` (`0.98 ms`) |
| **`4d 21h 44m`** (`423,831 s`) | **`227,171,508`** | **`227,171,458` (`50`)** | **`112` / `82.10M` NANO** | **`864 MB` / `11,264 MB`** | **`73.90 GiB` (`33.15 + 40.75`)** | **`67,683` (`2.68 ms`)** | **`8.71 GiB` (`0.98 ms`)** |

### B. Key Live Mainnet Soak Findings

1. **Zero Crashes, Stalls, or Panics Over Nearly 5 Days Continuous Operation:**
   - `fatal_stall = false`, `panic_info = ""`, and `trap_info = ""` across the entire `423,831 s` run (`h0_age_ms = 2`, `h6_age_ms = 40`, all pipeline stages idle at `0` between live blocks).
   - Between `0d 03h 53m` and `4d 21h 44m` (`4.74` days), the node stored **`+162,348`** live mainnet blocks and confirmed **`+163,000`** blocks (shrinking the initial `702`-block unconfirmed tail down to a steady `49–50` blocks, **`99.99998%` confirmed**), with `bpq_len = 0` and `confirming_set_len = 0`. Live account-to-account transfers submitted through the node confirmed normally.
2. **Zero Ledger Drift Verified by Live 64-Shard Audit (`/api/recount_repair`):**
   - A full online 64-shard B-Tree recount and repair pass completed in `187.3 s` across all **`38,011,738` accounts** with **`0` repaired blocks**, **`0` repaired accounts**, **`0` orphan confirmation entries**, and **`0` over-confirmed entries**—confirming zero counter or storage drift under continuous live consensus.
3. **Flat Memory Footprint & Ultra-Low Daily SSD Wear (`1.78 GiB/day`):**
   - Heap usage remained flat at **`801–864 MB`** (`2,205 MB` free in the `3.00 GB` allocator; down from `1,042 MB` during initial sync), while the High-DRAM Buffer Pool remained pinned at **`11,264 MB`** (`11.00 GiB`).
   - Across **`67,683` WAL checkpoints** (`901,232 / 901,232` pages applied, `168,637` `VLOG` records appended), average checkpoint latency held flat at **`2.68 ms`** (`2.65 → 2.68 ms` across 5 days) and NVMe flush latency held at **`0.98 ms`** (`135,366` flushes, only `30 ms` cumulative `io_write_wait_ms` over 4.91 days).
   - Total physical NVMe writes over `4.91` days were **`8.71 GiB`** (**`1.78 GiB/day`** — `< 0.65 TBW/year` on a 1 TB NVMe SSD), with `743.8 GiB` read (`~151.6 GiB/day`, steady `~417` BPM misses/s across the `73.90 GiB` unpruned ledger).




