CARGO ?= cargo

.PHONY: build run clean

build:
	RUSTFLAGS="" $(CARGO) build --release --target x86_64-unknown-linux-gnu

run: build
	target/x86_64-unknown-linux-gnu/release/nano-flasher

clean:
	$(CARGO) clean
