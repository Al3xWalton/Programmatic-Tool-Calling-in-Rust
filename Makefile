.PHONY: install build test lint fmt

# Installs ptc into cargo's bin folder (~/.cargo/bin unless CARGO_HOME or CARGO_INSTALL_ROOT is set).
install:
	cargo install --locked --path .

build:
	cargo build

test:
	cargo test

lint:
	cargo clippy --all-targets -- -D warnings

fmt:
	cargo fmt
