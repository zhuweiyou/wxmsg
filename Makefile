.PHONY: build test check

build:
	cargo build --release --workspace
	powershell -NoProfile -Command "Copy-Item -Force target/release/wxhook.exe bin/wxhook.exe"

test:
	cargo test --workspace

check:
	cargo check --workspace --all-targets
