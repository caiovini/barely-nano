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

## Vote Propagation Bandwidth Reduction Proposals (`develop`)

While bare-metal hardware such as the SpacemiT K3 can already verify and commit `40k–155k BPS` locally, **P2P vote propagation (`ConfirmAck`)** becomes the primary network bottleneck for small-bandwidth node operators under mass adoption:
- A `Publish(StateBlock)` frame is `224 B` (of which `~74%` is incompressible hashes, keys, and signatures; keeping fixed-size 216 B wire blocks preserves 16-way SIMD ingress while `SHARDSH5` compacts blocks locally on disk).
- By contrast, with `~80–100` active Principal Representatives (PRs) each emitting 2 Confirm V2 votes (non-final + final) batched at up to 255 hashes (`~32.4 B/hash`), unique vote traffic is **`~5.2–6.5 KB` per block** (`~25×–30×` larger than block traffic, before duplicate gossip or rebroadcast egress).

Two vote-only proposals are included on `develop` without touching block formats or ledger storage:

### 1. Short-Hash Ed25519 `ConfirmAck` Relaying + Fallback *(Implemented, Opt-In)*
- **Negotiation & Compatibility:** Peers advertise `NodeIdHandshake::SHORT_VOTE_FLAG` (header extension bit 3, `0x0008`), which legacy C++ Nano and RSNano peers ignore. Standard 32-byte-hash `ConfirmAck` is always used for non-negotiated peers.
- **Wire Format (`ConfirmAck::SHORT_HASH_FLAG`, `0x0002`):** Replaces each 32-byte block hash with its 8-byte prefix while preserving the **exact original Ed25519 signature** (`8,272 B → 2,152 B` at 255 hashes, **`−74.0%`** per vote).
- **Resolution & Automatic Fallback:** Incoming `Publish` batches and full `ConfirmAck`s populate a fixed `512 KiB` 2-way `ShortHashCache` (`node/src/transport/short_vote_cache.rs`) for `O(1)` prefix resolution prior to standard Ed25519 verification. On any prefix miss, the receiver clears the duplicate digest and sends a `104 B` `SHORT_HASH_FALLBACK_FLAG` (`0x0008`) request; the sender immediately resends the cached full 32-byte-hash `ConfirmAck`.

### 2. BLS12-381 Vote Signature Aggregation *(Standalone Proof of Concept)*
- **Implementation:** A zero-dependency `no_std` BLS12-381 implementation with RV64IM `mul`/`mulhu` CIOS Montgomery multiplication and RVV 1.0 `vle64.v`/`vxor.vv`/`vand.vx`/`vse64.v` constant-time selection lives in [`nullables/sha/src/bls12_381.rs`](nullables/sha/src/bls12_381.rs) (Minimal-Pubkey-Size: `48 B` `G1` pubkeys, `96 B` `G2` signatures, multi-Miller loop, aggregate verification). It is **not wired into node consensus** and requires ecosystem-wide PR key adoption.
- **Mechanism:** Collapses `~80–100` separate PR votes for a block batch into a single aggregated `96 B` `G2` signature + `~16 B` PR bitmask + hash list (**`10×–50×`** vote bandwidth reduction, or up to **`~80×`** when combined with 8-byte short hash IDs). *(Note: BLS12-381 is elliptic-curve based and not post-quantum; see the [Post-Quantum Vote Bandwidth Reduction](#post-quantum-vote-bandwidth-reduction-without-bls12-381) note below for PQ-safe alternatives.)*

### Estimated Raw Vote Ingress Bandwidth (`80–100` Active PRs, 2 Votes/Block, No Duplicate Gossip)

| Sustained Rate | Current Confirm V2 (`~5.2–6.5 KB/blk`) | Proposal 1: Short-Hash Ed25519 (`−74%`, `~1.35–1.7 KB/blk`) | Proposal 2: BLS12-381 Aggregated (`~1×` PR batch, `~65–130 B/blk`) | Proposal 2 + Short Hashes (`~17–34 B/blk`) |
| :---: | :---: | :---: | :---: | :---: |
| **`100 BPS`** | `4.2 – 5.2 Mbps` | **`1.1 – 1.4 Mbps`** | **`0.05 – 0.10 Mbps`** | **`0.01 – 0.03 Mbps`** |
| **`1,000 BPS`** | `42 – 52 Mbps` | **`11 – 14 Mbps`** | **`0.5 – 1.0 Mbps`** | **`0.14 – 0.27 Mbps`** |
| **`5,000 BPS`** | `210 – 260 Mbps` | **`54 – 68 Mbps`** | **`2.6 – 5.2 Mbps`** | **`0.7 – 1.4 Mbps`** |
| **`10,000 BPS`** | `420 – 520 Mbps` | **`108 – 136 Mbps`** | **`5.2 – 10.4 Mbps`** | **`1.4 – 2.7 Mbps`** |

---

## Tiered Storage & Pruned Voting Architecture Proposal

To keep embedded RISC-V nodes (Orange Pi RV2, SpacemiT K3 Pico-ITX) lightweight and minimize NVMe write amplification—without introducing weak subjectivity or breaking Nano/RsNano wire compatibility—nodes can be separated into three roles:

### 1. Regular Nodes (Pruned)
- Keep only account frontiers (`depth == 0`), `TABLE_PENDING`, `TABLE_PRUNED`, `pruning_exempt_accounts`, and a recent retention window (`max_pruning_age` / `max_pruning_depth`) on NVMe.
- Ideal for wallets, merchants, and application backends that need low RAM, low SSD footprint, and fast catch-up after short downtime (or fast-sync from a pruned NVMe snapshot).

### 2. PR Nodes (Pruned + Pruned-Hash Final Voting)
- Maintain the **same small NVMe footprint** as regular pruned nodes, while still replying with **final votes for pruned hashes** so syncing nodes can cement historical blocks without PRs storing historical block bodies.

#### How Pruned-Hash Final Voting Works
In upstream Nano and RsNano, `enable_voting` and `enable_pruning` are mutually exclusive because pruning deletes historical block bodies from `TABLE_BLOCKS` (leaving only 32-byte hashes in `TABLE_PRUNED`). When a syncing peer sends `confirm_req(hash, root)` for an older block, `RequestAggregatorImpl` looks up `SavedBlock` in `TABLE_BLOCKS`, gets `None`, and drops the request—which would prevent new nodes from reaching 67% quorum on historical blocks if too much voting weight ran pruned.

**Pruned-Hash Final Voting** removes this limitation safely:
- **Direct final votes for pruned hashes:** Pruning only walks below `confirmation_height.frontier`, so every hash in `TABLE_PRUNED` is **guaranteed cemented and irreversible** (and all of its dependents are already cemented). When `confirm_req(hash, root)` misses `TABLE_BLOCKS` but matches `store.pruned.exists(hash)`, `RequestAggregator` and `VoteGenerator` emit a **final vote** (`Vote::TIMESTAMP_MAX`, `Vote::DURATION_MAX`) directly from `(root, hash)` without requiring a `SavedBlock`.
- **Historical fork resolution:** Because `store.block.del` preserves `TABLE_SUCCESSORS` and `AccountInfo.open_block`, a `confirm_req(fork_hash, root)` for a non-canonical historical fork can still resolve `root -> canonical_hash` and emit a final vote for the canonical hash if it exists in `TABLE_PRUNED`.
- **No `TABLE_FINAL_VOTES` write amplification:** Since pruned hashes are already cemented, final-vote replies for pruned hashes do not need to write to `TABLE_FINAL_VOTES` on NVMe.
- **Untrusted `root` safety:** Because the pruned block body is absent, `block.root() == req_root` cannot be verified from `TABLE_BLOCKS`; `LocalVoteHistory` and `VoteSpacing` deduplication for pruned final votes must key on `hash` rather than trusting the peer-supplied `root`.
- **Live unconfirmed voting:** Already compatible—`AecVoter` and `VoteVerifier` check `dependents_confirmed`, which treats `TABLE_PRUNED` entries as confirmed via `block_exists_or_pruned`. Frontiers (`depth == 0`) and unconfirmed blocks are never pruned, and a retention window (`max_pruning_age` / `max_pruning_depth >= 1`) keeps recently confirmed blocks directly in `TABLE_BLOCKS`.

### 3. Archival Nodes (NVMe Hot + NAS Cold)
- Keep active state (`TABLE_ACCOUNTS`, `TABLE_CONFIRMATION_HEIGHT`, `TABLE_PENDING`, recent `TABLE_BLOCKS`) on **NVMe** for fast live validation.
- **Watermark-based offloading:** Use remaining NVMe capacity as a deep hot history tier—flushing the oldest cemented blocks to the NAS only when NVMe usage crosses a high-water mark (e.g., `75–80%`, flushing down to `65–70%`) in immutable, append-only segment files (`64 MB–1 GB` chunks). Write + sync to the NAS first, update the cold index/`TABLE_PRUNED`, then delete from NVMe for power-loss safety. Normal peer catch-up is served directly from NVMe, leaving the NAS idle most of the time.
- **Pure block-serving observer:** Listens to live `ConfirmAck` votes only to advance local `confirmation_height` (ensuring only cemented blocks are archived), with voting and vote rebroadcasting disabled so NIC and CPU are dedicated to serving `asc_pull_req` bootstrap streams and historical RPCs.
- **Bare-metal NAS connectivity:** Connects over Gigabit/10GbE LAN via a lightweight `no_std` HTTP/1.1 client (`PUT` for sequential segment flushes, `GET` with `Range` headers for cold reads) against any standard NAS WebDAV/S3 endpoint—no Linux NFS/SMB mount or custom server daemon required. Completed immutable segments on the NAS can optionally be swept sequentially to **LTO-9 tape** for low-cost, decades-long genesis-to-tip auditability.

### Recommended Hardware Mapping & NVMe Scaling

| Role | Recommended Hardware | Storage & Workload Focus |
| --- | --- | --- |
| **PR Node (Pruned + Final Voting)** | **SpacemiT K3 Pico-ITX** (`32 GB` LPDDR5, `10GbE`, `1–2 TB` NVMe) | Dedicates CPU/RVV, large Buffer Pool RAM, and `10GbE` to high-CPS block validation and vote propagation; offloads historical bootstrap pulls to Archival Nodes via `NfPrunedNode`. |
| **Regular Node (Pruned)** | **Orange Pi RV2** (`8 GB` LPDDR4X, `1GbE`, `1 TB` NVMe) | Low-cost, low-power node for wallets, merchants (`pruning_exempt_accounts`), and RPC/WebSocket apps; supports fast-sync via pruned NVMe snapshots. |
| **Archival Node (NVMe Hot + NAS Cold)** | **Orange Pi RV2** (or low-cost SBC) + **`2–4 TB` NVMe** + NAS / LTO-9 | No voting or vote-rebroadcast CPU load; `1GbE` (`~110 MB/s`) already serves `~400k+` blocks/sec, so budget goes into a larger NVMe hot window + NAS cold storage rather than a stronger board. |

> **Long-term NVMe scaling note:** Even with `TABLE_BLOCKS` pruned or offloaded, per-block metadata (`TABLE_PRUNED` + `TABLE_SUCCESSORS`, `~130 B/block` with B-tree overhead) grows with total historical transaction count (`~130 GB` per billion blocks). As the ledger scales to multi-billion blocks, nodes can either step up to `2–8 TB` M.2 NVMe drives or drop `TABLE_SUCCESSORS` for pruned blocks (`~66%` metadata reduction; `confirm_req(hash, root)` final voting still works for all canonical hashes via `TABLE_PRUNED`).

---

## Design Note: Low-PoW & Recent-Blockhash Anti-Stockpiling *(Fork-Only, Unlikely to Be Implemented)*

> **Note:** This is a protocol design note only. Because it modifies `StateBlock` wire/hash layout and `WorkThresholds`, it requires a hard fork (incompatible with live Nano / RsNano and existing wallets) and is **not planned for implementation** on live net.

To eliminate wallet reliance on centralized 3rd-party GPU PoW services while still capping spam bursts on high-throughput bare-metal hardware:
- **Asymmetric / Split PoW:** Lower normal send and receive PoW to mobile-CPU range (e.g., `0xfffff00000000000`–`0xfffffe0000000000`, `~20–50 ms` on a phone/browser), while assigning a higher PoW threshold specifically to brand-new `open` blocks (`previous == 0`, paid once per account lifetime) to deter mass dust-account creation.
- **Recent Cemented Hash Binding:** Include a `recent_hash: BlockHash` (`+32 B`) in `StateBlock` (covered by the block hash/signature and bound into PoW as `Blake2b(work || root || recent_hash)`). On live `Publish` ingress, nodes accept `recent_hash` if it was cemented within the last **`60–90 seconds`** (long enough for hardware wallets and minor PR clock skew, short enough to cap offline PoW stockpiling) **or** is among the last `K` (e.g., `64`) cemented blocks overall (preventing deadlock when the network is idle). Historical bootstrap bypasses the TTL and verifies only `is_valid_pow` + `block_exists_or_pruned(&recent_hash)`.
- **High-BPS Memory Bound:** Requiring `recent_hash[0] == 0` (1 in 256 cemented blocks, with the idle fallback) keeps the 60-second `RecentCementedHashes` set under **`500 KB` of RAM even at `50,000 BPS`**, while still yielding `~200` fresh valid checkpoint hashes per second.

---

## Design Note: Post-Quantum Signatures (FN-DSA / Falcon-512) *(Fork-Only / Future Epoch)*

> **Note:** Migrating signatures to Post-Quantum Cryptography requires a hard fork or dual-scheme Epoch (so existing Ed25519 accounts can migrate funds to PQ addresses). **Blake2b hashing, PoW, ORV consensus, `TABLE_PRUNED`, and Balance+LRU scheduling are already quantum-resistant** and require no changes.

- **Why Falcon-512 (FN-DSA):** With an `897 B` public key and `666 B` signature, `StateBlock` grows from `216 B → ~818 B` (**`~3.8×`**), compared to `~2,572 B` (`~12×`) for ML-DSA-44. Batched `ConfirmAck` (255 hashes) grows only **`+7%`** (`8,272 B → ~8,874 B`) and still pairs with short-hash `ConfirmAck` relaying (note that BLS12-381 aggregation is elliptic-curve based and not quantum-resistant).
- **32-Byte Addresses & Pubkey Storage Mitigations:** Because Falcon-512 public keys are uniformly random mod `12289` (`512 × log₂(12289) ≈ 870 B` entropy floor, `<3%` compressible) and signatures are already Golomb-Rice compressed, space and NVMe efficiency come from layout rather than compression:
  - Keep existing 32-byte `nano_...` addresses via `AccountId = Blake2b-256(pq_pubkey)`, revealing the `897 B` public key **once** in the account's `open` block (never repeated per block).
  - Store public keys in a dedicated **`TABLE_PUBKEYS`** rather than inside `TABLE_ACCOUNTS`, keeping `TABLE_ACCOUNTS` lean (`~128 B`/account, **~8× denser per 4 KB B-tree page**) for fast frontier, balance, and cementing lookups.
  - Maintain an in-RAM LRU hot-pubkey cache of pre-NTT'd polynomials (`512 × u16 = 1,024 B` per active account) so Harts 2–4 only touch `TABLE_PUBKEYS` on cache misses and skip one forward NTT per verification; dormant accounts stay cold out of RAM.
- **RISC-V RVV 1.0 + Zbb Verification:** Falcon-512 verification is pure integer (`512` coefficients mod `q = 12289`, `1 KB` total). At `VLEN=256` (`+v,+zvl256b`), each vector register holds 16 `u16` lanes, allowing the entire 512-point NTT + pointwise multiply + inverse NTT to run register-resident with zero L1 spills (`~15–25 µs`/verify—matching or beating Ed25519). `+zbb` (`rori`/`andn`, `clz`/`ctz`) accelerates SHAKE256 hash-to-point and Golomb-Rice unpacking.
- **BPS & Storage Impact:** Raw CPU verification BPS stays at or above Ed25519, while end-to-end committed BPS drops roughly **`~2×–3×`** due to `3.8×` larger B-tree/WAL writes and the per-account pubkey lookup. `barely-nano`'s sharded in-place Buffer Pool + sequential WAL absorbs this far better than LMDB's Copy-on-Write B+Tree (which suffers ~4× more leaf splits and CoW ancestor rewrites on 4 KB pages), and the 3-tier pruning + NAS cold archival design keeps PR NVMe usage bounded.

### Post-Quantum Vote Bandwidth Reduction (Without BLS12-381)

Because BLS12-381 relies on pairing-friendly elliptic curves (broken by Shor's algorithm) and lattice signatures like Falcon-512 cannot be naively summed without blowing up vector norms, BLS12-381 aggregation and Falcon-512 are mutually exclusive. However, **redundant hash lists—not signatures—make up `~92–98%` of Confirm V2 vote traffic**, so Falcon-512 can still approach BLS-class vote bandwidth via transport and batching improvements without sacrificing PQ security:

- **Larger Vote Batches (`Confirm V3`, `1,024–2,048` Hashes):** Raising the Confirm V2 cap (`255` hashes) amortizes Falcon-512's `666 B` signature from `2.61 B/hash` down to **`0.65 B/hash`** (`1,024` hashes) or **`0.33 B/hash`** (`2,048` hashes). Time-capped flushing (e.g., `50–150 ms`) preserves sub-second finality at low BPS while filling full batches automatically at high BPS (`1,000–10,000+ BPS`), where bandwidth actually matters.
- **Per-Peer Link-Local Short IDs (`2 B`) or Sliding-Window Bitmasks (`~0.15–0.25 B/hash`):** Extending Proposal 1 (`ShortHashCache`) per TCP connection lets peers reference already-seen `Publish` hashes via rolling 16-bit link IDs or a bitmask over a recent block window, while PRs still sign the canonical 32-byte hashes.
- **Why PQ Cryptographic Aggregation Doesn't Beat This at `80–100` PRs:** Lattice aggregation (e.g., LaBRADOR over Falcon-512, `~40–60 KB` proof) and hash-based zk-STARK aggregation (e.g., Plonky3/WHIR, `~40–100 KB` proof) are roughly the same size as `80` raw Falcon-512 signatures (`53.3 KB`), while adding `100–500 ms` proving latency and heavy RAM/CPU overhead. They only win at `1,000+` validators or for multi-second light-client checkpoint proofs.

#### Estimated PQ Vote Ingress Bandwidth (`80–100` Active PRs, 2 Votes/Block, No Duplicate Gossip)

| Scheme | PQ-Safe? | Per-Block Traffic | `1,000 BPS` | `10,000 BPS` |
| --- | :---: | :---: | :---: | :---: |
| Falcon-512 + Short-Hash `8 B` (`255` hashes) | **Yes** | `1.7 – 2.2 KB/blk` | `14 – 17 Mbps` | `140 – 170 Mbps` |
| Falcon-512 + `2 B` Link-ID (`1,024` hashes) | **Yes** | `430 – 540 B/blk` | **`3.5 – 4.3 Mbps`** | **`35 – 43 Mbps`** |
| Falcon-512 + Bitmask (`1,024` hashes) | **Yes** | `144 – 180 B/blk` | **`1.2 – 1.4 Mbps`** | **`12 – 14 Mbps`** |
| Falcon-512 + Bitmask (`2,048` hashes) | **Yes** | `88 – 110 B/blk` | **`0.7 – 0.9 Mbps`** | **`7 – 9 Mbps`** |
| *Reference: BLS12-381 Aggregated (`32 B` hashes)* | *No* | *`65 – 130 B/blk`* | *`0.5 – 1.0 Mbps`* | *`5.2 – 10.4 Mbps`* |

#### Key Trade-offs
- **`Confirm V3` Format & Fallback Size:** Expanding batch counts past `255` (`u16`) requires an ecosystem-wide vote version. Any unresolved hash stalls verification for the whole batch until fallback completes, and a full `2,048`-hash fallback frame is `~66 KB` (requiring larger static/pool buffers than Confirm V2's `8.3 KB`).
- **Per-Peer State & No Zero-Copy Relay:** Unlike the shared `512 KiB` `ShortHashCache`, link-local IDs/bitmasks require per-connection hash rings (e.g., `4,096` entries × `32 B` = `128 KB/peer`, or `~16 MB` at 128 peers) and decode/re-encode on relay. Under heavy spam or packet loss, link misses trigger `+1 RTT` fallbacks.
- **Canonical Hash Ordering for Bitmasks:** Because votes sign an ordered hash list, bitmasks require votes to mandate **lexicographically sorted hashes** (whereas `2 B` link-local IDs preserve arbitrary signed order).
- **No Compact Quorum Proofs:** Unlike BLS12-381 (`~112 B` quorum proof), proving `>67%` quorum to light clients or syncing nodes still requires forwarding `~50–80` individual Falcon signatures (`~33–53 KB`/batch), and small/single-block votes remain larger (`~53–66 KB` across all PRs).
- **Consensus-Level Cuts (Avoided):** Structured vote gossip (e.g., Plumtree) can further cut duplicate mesh traffic (`2×–5×`) at the cost of slight tail latency and tree-repair complexity, whereas optimistic single-phase final voting (`−50%`) alters 2-phase ORV partition safety and is best avoided.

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
