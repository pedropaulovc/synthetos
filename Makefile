TARGET   := x86_64-unknown-none
OUT      := target/$(TARGET)/release
GUEST    := $(CURDIR)/$(OUT)/synthetos-guest
HV       := $(OUT)/synthetos-hv

.PHONY: all test unit emulate prove clean lint image

all: image

image:
	cargo build --release --target $(TARGET) -p synthetos-guest
	GUEST_ELF=$(GUEST) cargo build --release --target $(TARGET) -p synthetos-hv
	grub-file --is-x86-multiboot2 $(HV)

unit:
	cargo test --release

emulate: image
	python3 scripts/emulate.py $(HV)

# Needs: cargo install --locked kani-verifier && cargo kani setup
prove:
	cargo kani -p synthetos-ring -p synthetos-plan

test: unit emulate

# hv embeds the guest image, so it has to exist before clippy can look at hv.
lint: image
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings
	cargo clippy --release --target $(TARGET) -p synthetos-guest -- -D warnings
	GUEST_ELF=$(GUEST) cargo clippy --release --target $(TARGET) -p synthetos-hv -- -D warnings

clean:
	cargo clean
