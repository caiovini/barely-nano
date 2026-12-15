# Bare-Metal RISC-V Nano Node (`barely-nano`)

`barely-nano` is a bare-metal `no_std` RISC-V fork and hardware port of [RsNano (`rsnano-node/rsnano-node`)](https://github.com/rsnano-node/rsnano-node), designed to run a full Nano cryptocurrency node directly in RISC-V Supervisor Mode (`S-mode`) on top of OpenSBI without an operating system, filesystem, or traditional database engine.

---

## Target Branches

Because bare-metal memory maps, SMP cluster topologies, cache hierarchies, and peripheral MMIO layouts are tightly coupled to each SoC and board, active code and build toolchains are maintained in target-specific branches—plus a generic QEMU `virt` port on `develop` for hardware-free development and testing:

| Branch | Target Platform & SoC | CPU / Harts | Memory & Storage | Description |
| :--- | :--- | :--- | :--- | :--- |
| **[`develop`](https://github.com/caiovini/barely-nano/tree/develop)** | **QEMU `virt`** (Generic RISC-V 64-bit, no hardware needed) | 8× RV64GC (`V` `VLEN=256` + `Zba/Zbb/Zbc/Zbs/Zicbom/Zicboz/Zicond/Zihintpause`) | 2–8 GB RAM (`5 GB` High DRAM Buffer Pool at `-m 8G`) + VirtIO-blk / RAM disk | Hardware-independent 8-hart / 16-shard QEMU port booting directly under OpenSBI (`-bios default`) with VirtIO MMIO v2 block & network drivers (`make run-qemu`) |
| **[`orangepi-rv2`](https://github.com/caiovini/barely-nano/tree/orangepi-rv2)** | **Orange Pi RV2** (`SpacemiT K1 / Ky X1`) | 8× RISC-V X60 (`RV64GC` + `V` + `Zba/Zbb/Zbc/Zbs`) | 8 GB LPDDR4X (`5 GB` Bank 1 Buffer Pool) + 1 TB NVMe SSD | Full bare-metal node for Orange Pi RV2 with custom `u-boot-orangepi-k1` (`CONFIG_API=y`), native 4-queue PCIe NVMe driver, 8-hart / 16-shard SMP pipeline, and I2C OLED telemetry |
| **[`pico-itx-k3`](https://github.com/caiovini/barely-nano/tree/pico-itx-k3)** | **SpacemiT Pico-ITX K3** (`SpacemiT K3`) | 8× RISC-V X100 (`RVA23` + `V` + `Zvkb`) | 32 GB LPDDR5 (`25 GB` Bank 1 Buffer Pool) + NVMe SSD | High-throughput bare-metal node tailored for SpacemiT K3 with 64-shard `SHARDSH5` + 3-stripe VLog storage and GbE / 10GbE SFP+ networking |

### Switching to a Target Branch

```bash
# For local development & testing in QEMU (no physical RISC-V hardware required):
git checkout develop && make run-qemu

# For Orange Pi RV2 (SpacemiT K1 / Ky X1, 8 GB RAM):
git checkout orangepi-rv2

# For SpacemiT Pico-ITX K3 (SpacemiT K3, 32 GB RAM):
git checkout pico-itx-k3
```

---

## Core Architecture Overview

Each target branch implements a self-contained bare-metal operating environment tailored to its RISC-V platform:

1. **S-Mode Bare-Metal Execution (OpenSBI, VirtIO & U-Boot):**
   - Runs in RISC-V Supervisor Mode (`S-mode`) on top of OpenSBI firmware, using SBI `ecall`s for Hart State Management (HSM) and inter-processor interrupts (IPIs).
   - Hardware branches boot via custom U-Boot (`CONFIG_API=y`) plus native PCIe NVMe drivers; `develop` boots directly under OpenSBI (`-bios default -kernel`) using VirtIO MMIO v2 block and network drivers.
2. **RISC-V Hardware-Accelerated Cryptography & Memory Allocator:**
   - Leverages the RISC-V Vector Extension (`RVV 1.0`, `Zvl256b`) and Bit-Manipulation extensions (`Zba`, `Zbb`, `Zbc`, `Zbs`, `Zvkb`) for vectorized `Blake2b` hashing, 4-way batch Proof-of-Work validation, and SIMD `Ed25519` signature verification.
   - Uses RISC-V Cache-Block Management and Prefetch extensions (`Zicbom`, `Zicboz`, `Zicbop`, `Zihintpause`) for multi-cluster cache coherency and low-latency B-Tree traversal, paired with an $O(1)$ lock-free-fast-path `BuddySlabAllocator`.
3. **Multi-Hart SMP Pipeline:**
   - All 8 hardware threads (harts) are pinned to dedicated roles: network/RPC/dashboard polling, lock-free SIMD Ed25519 signature verification workers, active election consensus & voting, vote processing, single-writer ledger commits, and background WAL flushing / monitoring.
4. **Bare-Metal Sector B-Tree + High-DRAM Buffer Pool + Atomic WAL Storage Engine:**
   - Replaces LMDB/RocksDB with a custom prefix-partitioned B-Tree engine (**16 shards** on `develop` & `orangepi-rv2`; **64 shards** + 3-stripe VLog on `pico-itx-k3`) operating directly on raw block sectors.
   - Pairs a multi-gigabyte **High-DRAM Buffer Pool** (Clock second-chance eviction) and a 64 MB persistent **Bloom filter** with a **dual-area atomic Write-Ahead Log (WAL)**, live ledger pruning, and idle structural auto-repair for power-loss crash recovery and minimal SSD write amplification.
   - Includes a bit-packed compact on-disk block format and Top-256 representative table to maximize DRAM cache residency.
5. **Wallet & Representative Key Security (`wallet_crypto`):**
   - Stores wallet seeds and representative private keys in a physically isolated B-Tree partition with its own atomic redo journal.
   - Encrypts keys on disk using 4,096 rounds of iterated `Blake2b-256` mixed with a hardware root key (derived from on-chip SoC eFuse / Die ID registers on physical boards, or a generic platform root key on QEMU `develop`).
6. **Embedded Networking, JSON-RPC, WebSocket & Web Dashboard Stack:**
   - Full `no_std` TCP/IPv4/IPv6 SLAAC/DNS/ICMP stack (`smoltcp`) driving:
     - **Port `7075`:** Live Nano P2P peering and bootstrap.
     - **Port `7076`:** Nault / Natrium compatible HTTP JSON-RPC server (`rsnano_rpc_messages`, `rsnano_rpc_handler`, `rsnano_rpc_server`).
     - **Port `7078`:** Real-time WebSocket event broadcast server (`rsnano_websocket_server`).
     - **Port `7080`:** Embedded single-page Web Dashboard with live node metrics, representative wallet management, Point-of-Sale (PoS) stealth QR code generation, and an in-browser WebAssembly (`nano-stress-wasm`) block generator and stress tester.

---

## Authors & Credits

`barely-nano` is a bare-metal `no_std` RISC-V fork and hardware port of [RsNano (`rsnano-node/rsnano-node`)](https://github.com/rsnano-node/rsnano-node).

- **Caio Vinicius** (`<cvini@proton.me>`) — Bare-metal `no_std` RISC-V architecture, SMP kernel, RVV 1.0 / Zbb hardware-accelerated cryptography, sharded NVMe B-Tree + DRAM Buffer Pool + WAL storage engine, VirtIO & U-Boot `smoltcp` networking, and embedded RPC/WebSocket/PoS stack.
- **Gustav Schauwecker** (`<service@simpago.com>`) — Creator and lead author of the original [RsNano](https://github.com/rsnano-node/rsnano-node) Rust implementation of the Nano node.
- **Gemini 4 Carbon** — Co-author on the `no_std` migration, storage engine, and RISC-V systems engineering.
