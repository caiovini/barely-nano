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

## Quick Start: Flashing a GitHub Release (`nano-flasher` GUI)

If you downloaded a prebuilt archive from [GitHub Releases](https://github.com/caiovini/barely-nano/releases) (no cross-compilation required), use the included **`nano-flasher`** desktop GUI (`tools/nano-flasher`) to format and flash your board safely.

[![Barely-Nano Flasher GUI](docs/flasher.png)](docs/flasher.png)

### Host Prerequisites (Linux x86_64)

```bash
sudo apt update
sudo apt install -y dosfstools util-linux parted fastboot zenity policykit-1
```

Launch the flasher either from the downloaded release binary (`./nano-flasher`) or by building from source:

```bash
# From master:
make -C tools/nano-flasher run

# Or from orangepi-rv2 / pico-itx-k3:
make run-flasher
```

---

### Option A — Orange Pi RV2 (`SpacemiT K1`, MicroSD Card)

**Release files required:**
| File | Destination on MicroSD Card |
| :--- | :--- |
| `bootinfo_sd.bin` | Raw sector `0` (`80 B`; preserves MBR partition table at bytes `446..511`) |
| `FSBL.bin` | Raw sector `256` (`128 KiB` offset, U-Boot SPL) |
| `u-boot-opensbi.itb` | Raw sector `1664` (`832 KiB` offset, OpenSBI + U-Boot + DTB FIT) |
| `barely-nano.bin` | Partition 1 (`NANO_NODE` FAT32, starting at sector `8192` / `4 MiB`) |
| `boot.scr` | Partition 1 (`NANO_NODE` FAT32 — initializes Ethernet Port 1 & NVMe 1) |
| `config.toml` | Partition 1 (`NANO_NODE` FAT32 — edit IPv4/gateway/DNS/MAC for your LAN) |

**Steps:**
1. Insert a MicroSD card ($\ge 2\text{ GB}$) into your Linux PC and open **`nano-flasher`**.
2. Select the **`Orange Pi RV2 (SD Card)`** tab and pick your MicroSD card under **Target Disk** (host system disks are automatically hidden and protected).
3. Select the release files (`bootinfo_sd.bin`, `FSBL.bin`, `u-boot-opensbi.itb`, `barely-nano.bin`, `boot.scr`, `config.toml`).
4. Keep **Format & Partition SD Card**, **Flash Raw U-Boot Sectors**, and **Copy Firmware to NANO_NODE** checked.
5. Check the overwrite confirmation box and click **Format & Flash** (enter your password in the `pkexec` prompt).
6. Insert the MicroSD card into the Orange Pi RV2 (with your NVMe SSD installed in **M.2 NVMe 1 underneath the board** and LAN cable in **Ethernet Port 1**) and power on.
   - *(First-time board setup: if the factory SPI NOR U-Boot boots instead of the SD card, open UART0 at `115200 8N1` and run `env default -a; setenv boot_targets "mmc0"; saveenv; reset`, or erase the factory SPI NOR header with `sf probe; sf erase 0 0x100000; reset`.)*

---

### Option B — SpacemiT Pico-ITX K3 (`SpacemiT K3`, SPI NOR + NVMe SSD)

The Pico-ITX K3 boots custom `u-boot.itb` from onboard **8 MB SPI NOR (`mtd6` @ `0x210000`)** and loads `barely-nano.bin`, `boot.scr`, and `config.toml` from a **`255 MiB` FAT32 `NANO_NODE` partition (`nvme 0:1`, `LBA 2048..524,287`)** strictly below the raw ledger regions (`BLOOM_HEADER_LBA = 524,288` / `256 MiB`).

**Release files required:**
| File | Destination |
| :--- | :--- |
| `fsbl.bin` | Staged to K3 BootROM over USB Fastboot (DDR5 init) |
| `usb_stage_factory.itb` | Staged to SPL over USB Fastboot (starts U-Boot `fastboot 0` gadget) |
| `u-boot.itb` | Onboard SPI NOR `mtd6` @ `0x210000` (byte-for-byte verified) + `nvme 0:1` |
| `barely-nano.bin` | NVMe Partition 1 (`nvme 0:1`, FAT32 `NANO_NODE`) |
| `boot.scr` | NVMe Partition 1 (`nvme 0:1`, FAT32 `NANO_NODE`) |
| `config.toml` | NVMe Partition 1 (`nvme 0:1`, FAT32 `NANO_NODE` — edit for your LAN) |

**Method 1 — USB Type-C `fastboot` (No need to remove the NVMe SSD):**
1. Connect the Pico-ITX K3 to your Linux PC via **USB Type-C** and power on into USB BootROM / Fastboot mode (the GUI status bar shows **`USB Status: Connected — [361c:1001]`**).
2. Select the **`Pico-ITX K3 (USB Fastboot)`** tab in **`nano-flasher`**.
3. Select the release files (`fsbl.bin`, `usb_stage_factory.itb`, `u-boot.itb`, `barely-nano.bin`, `boot.scr`, `config.toml`).
4. Choose your operations:
   - **Flash custom `u-boot.itb` to Onboard SPI NOR (`mtd6` @ `0x210000`) + Verify Readback** *(required once or when updating U-Boot)*.
   - **Format & Partition NVMe SSD over Fastboot (`255 MiB` FAT32 `NANO_NODE` @ `LBA 2048..524,287`)** *(check this on a blank/new NVMe SSD; leave unchecked when updating firmware on an existing `NANO_NODE` partition)*.
   - **Write Firmware Files to NVMe Partition 1 (`nvme 0:1`)** *(writes `barely-nano.bin`, `boot.scr`, and `config.toml`)*.
   - **Reboot board after flashing** *(reboots directly into standalone SPI NOR → NVMe boot)*.
5. Check the overwrite confirmation box and click **Format & Flash**.

**Method 2 — Direct NVMe via USB-C NVMe Enclosure (Optional):**
- If you prefer to format the M.2 NVMe SSD directly on your host PC before installing it in the Pico-ITX K3, connect the SSD via a USB-C NVMe enclosure, select the **`Pico-ITX K3 (Direct NVMe / USB)`** tab, choose the external disk, and click **Format & Flash**. This creates the exact `255 MiB` FAT32 `NANO_NODE` partition (`LBA 2048..524,287`) and copies all boot files while leaving `>= 256 MiB` untouched for the bare-metal ledger.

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
