CARGO ?= cargo
OBJCOPY ?= $(or $(shell which llvm-objcopy 2>/dev/null),$(shell find $(HOME)/.rustup -name llvm-objcopy 2>/dev/null | head -n1),riscv64-linux-gnu-objcopy)
QEMU ?= qemu-system-riscv64
QEMU_MEM ?= 8G
QEMU_DISK ?= qemu-ledger.img
QEMU_DISK_SIZE ?= 4G

.PHONY: build build-smode build-qemu build-block-test build-spammer build-openapi run-qemu run-qemu-block-test run-common-tests run-common-soak run-crypto-tests run-core-tests run-ledger-tests run-messages-tests run-node-tests run-rpc-messages-tests run-rpc-handler-tests run-websocket-messages-tests run-websocket-client-tests run-websocket-server-tests run-tests run-stress build-stress build-stress-wasm build-lmdb-to-nvme build-nvme-snapshot stress clean

RUST_LIB_VENDOR := $(shell $(CARGO) --version >/dev/null 2>&1 && rustc --print sysroot)/lib/rustlib/src/rust/library/vendor

build-stress-wasm:
	RUSTC_BOOTSTRAP=1 RUSTFLAGS="-C target-feature=+simd128" $(CARGO) build -Z build-std=core --offline \
		--config 'source.crates-io.replace-with="vendored-sources"' \
		--config 'source.vendored-sources.directory="$(RUST_LIB_VENDOR)"' \
		--manifest-path tools/nano-stress/wasm/Cargo.toml --release --target wasm32-unknown-unknown
	gzip -9 -n -f -c tools/nano-stress/wasm/target/wasm32-unknown-unknown/release/nano_stress_wasm.wasm \
		> tools/nano-stress/wasm/target/wasm32-unknown-unknown/release/nano_stress_wasm.wasm.gz

build-openapi: docs/openapi.json
	gzip -9 -n -f -c docs/openapi.json > docs/openapi.json.gz

# ── Generic RISC-V 64-bit S-mode (QEMU virt, 8 harts, 16 shards) ──────────────
# OpenSBI runs in M-mode (`-bios default`); Barely-Nano boots directly in S-mode.
RISCV_RUSTFLAGS := -C target-feature=+v,+zvl256b,+zba,+zbb,+zbc,+zbs,+zicbom,+zicboz,+zicond,+zihintpause
QEMU_CPU := rv64,v=true,vlen=256,zba=true,zbb=true,zbc=true,zbs=true,zicbom=true,zicboz=true,zicond=true,zihintpause=true

build-smode: build-stress-wasm build-openapi
	RUSTFLAGS="$(RISCV_RUSTFLAGS)" \
	$(CARGO) build -p barely-nano --release --target riscv64gc-unknown-none-elf --features simd
	$(OBJCOPY) -O binary target/riscv64gc-unknown-none-elf/release/barely-nano barely-nano.bin

build-qemu: build-smode

# ── S-mode + deterministic block generation & pipeline test ──────────────────
build-block-test: build-stress-wasm build-openapi
	RUSTFLAGS="$(RISCV_RUSTFLAGS)" \
	$(CARGO) build -p barely-nano --release --target riscv64gc-unknown-none-elf --features simd,block-test
	$(OBJCOPY) -O binary target/riscv64gc-unknown-none-elf/release/barely-nano barely-nano.bin

build-spammer: build-block-test

# ── Run Barely-Nano in QEMU virt (8 cores, VirtIO-blk, VirtIO-net) ───────────
# Override RAM with `make run-qemu QEMU_MEM=2G` on memory-constrained hosts.
# Host-forwarded ports: 7075 (peering), 7076 (RPC), 7078 (WebSocket), 7080 (Dashboard).
$(QEMU_DISK):
	truncate -s $(QEMU_DISK_SIZE) $(QEMU_DISK)

run-qemu: build-smode $(QEMU_DISK)
	$(QEMU) \
		-machine virt \
		-bios default \
		-cpu $(QEMU_CPU) \
		-smp 8 \
		-m $(QEMU_MEM) \
		-nographic \
		-global virtio-mmio.force-legacy=false \
		-drive file=$(QEMU_DISK),format=raw,if=none,id=hd0 \
		-device virtio-blk-device,drive=hd0 \
		-netdev user,id=net0,hostfwd=tcp::7075-:7075,hostfwd=tcp::7076-:7076,hostfwd=tcp::7078-:7078,hostfwd=tcp::7080-:7080 \
		-device virtio-net-device,netdev=net0,mac=52:54:00:12:34:56 \
		-kernel target/riscv64gc-unknown-none-elf/release/barely-nano

run-qemu-block-test: build-block-test
	$(QEMU) \
		-machine virt \
		-bios default \
		-cpu $(QEMU_CPU) \
		-smp 8 \
		-m $(QEMU_MEM) \
		-nographic \
		-global virtio-mmio.force-legacy=false \
		-netdev user,id=net0 \
		-device virtio-net-device,netdev=net0,mac=52:54:00:12:34:56 \
		-kernel target/riscv64gc-unknown-none-elf/release/barely-nano

run-common-tests:
	RUSTFLAGS="" $(CARGO) test -p kernel-common --target x86_64-unknown-linux-gnu

run-common-soak:
	RUSTFLAGS="" $(CARGO) test -p kernel-common --release --target x86_64-unknown-linux-gnu -- --ignored --nocapture

run-crypto-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_sha --target x86_64-unknown-linux-gnu --features simd

run-core-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_core --target x86_64-unknown-linux-gnu

run-ledger-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_ledger --target x86_64-unknown-linux-gnu

run-messages-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_messages --target x86_64-unknown-linux-gnu

run-node-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_node --target x86_64-unknown-linux-gnu

run-rpc-messages-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_rpc_messages --target x86_64-unknown-linux-gnu

run-rpc-handler-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_rpc_handler --target x86_64-unknown-linux-gnu

run-websocket-messages-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_websocket_messages --target x86_64-unknown-linux-gnu

run-websocket-client-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_websocket_client --target x86_64-unknown-linux-gnu

run-websocket-server-tests:
	RUSTFLAGS="" $(CARGO) test -p rsnano_websocket_server --target x86_64-unknown-linux-gnu

run-tests: run-common-tests run-crypto-tests run-core-tests run-ledger-tests run-messages-tests run-node-tests run-rpc-messages-tests run-rpc-handler-tests run-websocket-messages-tests run-websocket-client-tests run-websocket-server-tests

# ── Network Stress Testing (sends blocks to port 7075) ────────────────────────
build-stress:
	RUSTFLAGS="" $(CARGO) build --release --manifest-path tools/nano-stress/Cargo.toml --target x86_64-unknown-linux-gnu

# ── Direct LMDB (data.ldb) -> Disk Image Migration Tool ──────────────────────
build-lmdb-to-nvme:
	RUSTFLAGS="" $(CARGO) build --release --manifest-path tools/lmdb-to-nvme/Cargo.toml --target x86_64-unknown-linux-gnu

# ── Direct Disk Image <-> Raw Ledger Snapshot Tool ───────────────────────────
build-nvme-snapshot:
	RUSTFLAGS="" $(CARGO) build --release --manifest-path tools/nvme-snapshot/Cargo.toml --target x86_64-unknown-linux-gnu

run-stress: build-stress
	tools/nano-stress/target/x86_64-unknown-linux-gnu/release/nano-stress $(if $(ARGS),$(ARGS),--target 127.0.0.1:7075 --rpc http://127.0.0.1:7076 --network dev)

stress: run-stress

# ── Aliases ──────────────────────────────────────────────────────────────────
build: build-smode

clean:
	$(CARGO) clean
