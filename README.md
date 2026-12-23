# Barely-Nano — Generic Bare-Metal RISC-V 64-bit Nano Node (QEMU `virt`)

`barely-nano` is a bare-metal `no_std` RISC-V 64-bit fork of [RsNano (`rsnano-node/rsnano-node`)](https://github.com/rsnano-node/rsnano-node).

This **`develop`** branch provides a **generic, hardware-independent QEMU `virt` port** so developers can build, boot, test, and debug the full 8-core, 16-shard bare-metal Nano node without physical RISC-V hardware. Board-specific hardware ports are maintained on dedicated branches:
- `orangepi-rv2` — Orange Pi RV2 (SpacemiT K1 / Ky X1, 8 GB LPDDR4X, NVMe + U-Boot)
- `pico-itx-k3` — SpacemiT K3 Pico-ITX (32 GB LPDDR5, 64-shard NVMe + 10GbE)

---

## Quick Start (QEMU `virt`)

### 1. Install Prerequisites

```bash
# Rust RISC-V bare-metal & WASM targets
rustup target add riscv64gc-unknown-none-elf wasm32-unknown-unknown
rustup component add rust-src llvm-tools-preview

# QEMU RISC-V 64-bit emulator (Ubuntu / Debian)
sudo apt-get update && sudo apt-get install -y qemu-system-misc
```

### 2. Build & Run in QEMU

```bash
# Build the RISC-V S-mode ELF & binary (plus dashboard WASM stress module)
make build

# Boot Barely-Nano on 8 virtual RISC-V harts with VirtIO-blk + VirtIO-net
make run-qemu
```

On memory-constrained hosts, you can boot with 2 GB RAM (automatically falls back to the 640 MB heap sector cache):

```bash
make run-qemu QEMU_MEM=2G
```

To run the deterministic bare-metal block generation & pipeline benchmark in QEMU:

```bash
make run-qemu-block-test
```

### 3. Access Node Services (Host-Forwarded Ports)

`make run-qemu` forwards the guest's ports directly to `127.0.0.1` on the host:

| Service | Host URL / Port | Notes |
| --- | --- | --- |
| **Nano P2P Peering** | `127.0.0.1:7075` | Live/dev P2P peering & bootstrap |
| **JSON-RPC API** | `http://127.0.0.1:7076` | Nault / Natrium compatible (8-socket pool) |
| **WebSocket Server** | `ws://127.0.0.1:7078` | Live confirmations, votes, telemetry |
| **Web Dashboard** | `http://127.0.0.1:7080` | Real-time metrics, wallet, PoS, WASM stress test, interactive API Docs |
| **OpenAPI 3.1 Spec** | `http://127.0.0.1:7080/openapi.json` | Gzipped OpenAPI 3.1 + WebSocket spec (105 RPC actions, HTTP routes, 9 WS topics) |

Press `Ctrl-A` then `X` to exit QEMU's `-nographic` serial console.

---

## Architecture Overview

`develop` preserves the full **8-hart SMP / 16-shard B-Tree + WAL** architecture on standard RISC-V S-mode (`OpenSBI -bios default`) with **VirtIO MMIO v2** drivers:

| Layer | Implementation (`develop`) |
| --- | --- |
| **Boot & Firmware** | Direct OpenSBI S-mode (`-bios default -kernel`), standard SBI v0.2+ (`HSM`, `TIME`, `sPI`, `RFNC`) |
| **Memory Map** | `0x8020_0000` kernel, `256 MB` stacks (`32 MB/hart × 8`), `1.45 GB` `BuddySlabAllocator` heap (`0x9200_0000..0xED00_0000`), optional `5.00 GB` High DRAM Buffer Pool at `0x1_0000_0000` when `-m 8G` |
| **Console** | NS16550A UART (`0x1000_0000`, 1-byte register stride) |
| **Timer** | RISC-V `rdtime` (10 MHz QEMU `virt` timebase) + peer-telemetry-calibrated Unix wall clock |
| **Block Storage** | VirtIO MMIO v2 `virtio-blk` ([`common/src/virtio/blk.rs`](common/src/virtio/blk.rs)) backed by `qemu-ledger.img` (auto-falls back to 128 MB RAM disk if no drive is attached) |
| **Networking** | VirtIO MMIO v2 `virtio-net` ([`common/src/virtio/net.rs`](common/src/virtio/net.rs)) + `smoltcp 0.13` TCP/IPv4/IPv6 SLAAC/DNS/ICMP |
| **Storage Engine** | 16-shard slotted-page B-Tree + 4 KB Buffer Pool + atomic Write-Ahead Log (WAL) + isolated `WALLET_SHARD` |
| **Cryptography** | RVV 1.0 (`+v,+zvl256b`) + Zbb/Zba/Zbs/Zbc Blake2b, 4-way batch PoW, and Ed25519 verification (`nullables/sha`) |
| **Watchdog / Telemetry** | Lock-free software heartbeat, per-hart stage, panic, and trap diagnostics (`common/src/watchdog.rs`) |

### 8-Hart Logical Role Assignment

Regardless of which physical hart OpenSBI boots on, `main/src/entry.S` and `main/src/bin.rs` map all 8 harts deterministically to the same logical roles:

- **Logical Hart 0:** Vote Processing & Async Task Executor
- **Logical Hart 1 (Boot Hart):** Network Polling (`smoltcp` + `virtio-net`), RPC, WebSocket, Dashboard, Maintenance
- **Logical Harts 2–4:** Parallel Ed25519 Signature Verification, Blake2b Hashing, 3-Stripe RVV Pipeline, PoW
- **Logical Hart 5:** Consensus, Active Elections, Bootstrap Requester/Server, WAL Helper
- **Logical Hart 6:** Ledger Writer, Block Cementation, Bootstrap Processing, Pruning, Recount/Repair
- **Logical Hart 7:** Background WAL Flush, Buffer Pool Trimming, Telemetry & Monitoring

---

## Build & Test Targets

Always invoke builds and tests through the `Makefile`:

```bash
make build                # Build generic RISC-V 64-bit QEMU ELF + barely-nano.bin
make run-qemu             # Build and launch 8-core QEMU virt with VirtIO-blk + VirtIO-net
make run-qemu-block-test  # Build and run deterministic block pipeline benchmark in QEMU
make run-tests            # Run all host x86_64 unit test suites (common, crypto, core, ledger, messages, node, rpc, ws)
make build-stress         # Build tools/nano-stress load generator
make run-stress           # Run nano-stress against localhost:7075 / localhost:7076
make build-lmdb-to-nvme   # Build LMDB -> raw disk image converter
make build-nvme-snapshot  # Build raw ledger snapshot/restore tool
make clean                # Clean build artifacts
```

---

## Configuration (`config.toml`)

`config.toml` is compiled directly into the binary via `include_str!("../../config.toml")`. Default networking values match QEMU's user-mode SLIRP network (`10.0.2.15/24`, gateway `10.0.2.2`, DNS `10.0.2.3`, MAC `52:54:00:12:34:56`). Edit [`config.toml`](config.toml) and run `make run-qemu` to switch between `"live"`, `"beta"`, `"dev"`, or `"test"` networks, toggle pruning (`enable_pruning`), or adjust peering/RPC/dashboard settings.

---

## Workspace Structure

- `common/` — `no_std` platform HAL (`soc`, `uart`, `clint`, `sbi`, `trap`, `watchdog`), VirtIO MMIO v2 drivers (`virtio/{mod,blk,net}`), `BuddySlabAllocator`, `smoltcp` networking (`net/`), and 16-shard B-Tree + Buffer Pool + WAL storage engine (`storage/`)
- `main/` — RISC-V S-mode entry (`entry.S`), 8-hart dispatcher, HTTP dashboard, and node bootstrap (`bin.rs`)
- `core/`, `ledger/`, `ledger_store/`, `messages/`, `network/`, `network_protocol/`, `node/`, `rpc_*`, `websocket_*`, `work/`, `stats/`, `nullables/` — `no_std` RsNano protocol crates
- `tools/` — `nano-stress` (load generator + dashboard WASM), `lmdb-to-nvme`, `nvme-snapshot`, `ws_subscribe.py`
- `docs/` — OpenAPI 3.1 & WebSocket specification ([`docs/openapi.json`](docs/openapi.json)), compressed at build time and served at `/openapi.json`

---

## Authors & Credits

Forked from [RsNano (`rsnano-node/rsnano-node`)](https://github.com/rsnano-node/rsnano-node) with gratitude to the RsNano and Nano protocol contributors.
