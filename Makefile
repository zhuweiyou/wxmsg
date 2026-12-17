.PHONY: build test check

build:
	cargo build --release --workspace

test:
	cargo test --workspace

check:
	cargo check --workspace --all-targets
