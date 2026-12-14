# Claude Pool — development and packaging shortcuts.
#
# `make package` needs the Tauri CLI and the usual Linux WebKitGTK build
# dependencies. The frontend is plain static HTML, so no Node toolchain is
# required.

SHELL := /bin/bash
CARGO ?= cargo
TAURI ?= $(shell command -v cargo-tauri 2>/dev/null || echo $(HOME)/.cargo/bin/cargo-tauri)
PORT ?= 5173

.PHONY: help setup dev check fmt clippy test build run package package-deb package-appimage clean

help:
	@echo "Claude Pool targets:"
	@echo "  make setup           check host dependencies (rust, webkit2gtk)"
	@echo "  make dev             run the app with the static frontend server"
	@echo "  make check           fmt + clippy + tests"
	@echo "  make test            cargo test"
	@echo "  make build           build the binary without bundling"
	@echo "  make run             run the debug binary"
	@echo "  make package         build deb + AppImage"
	@echo "  make package-deb     build only the .deb"
	@echo "  make package-appimage build only the .AppImage"
	@echo "  make clean           remove build output"

setup:
	@command -v $(CARGO) >/dev/null || { echo "cargo not found"; exit 1; }
	@command -v $(TAURI) >/dev/null || { echo "tauri CLI not found (cargo install tauri-cli)"; exit 1; }
	@pkg-config --exists webkit2gtk-4.1 && echo "webkit2gtk-4.1: ok" || \
		{ echo "missing webkit2gtk-4.1 dev package"; exit 1; }
	@pkg-config --exists gtk+-3.0 && echo "gtk+-3.0: ok" || \
		{ echo "missing gtk+-3.0 dev package"; exit 1; }

dev:
	@cd frontend && python3 -m http.server $(PORT) >/tmp/claude-pool-devserver.log 2>&1 & \
	server=$$!; \
	trap 'kill $$server 2>/dev/null || true' EXIT INT TERM; \
	cd src-tauri && $(TAURI) dev

fmt:
	cd src-tauri && $(CARGO) fmt

clippy:
	cd src-tauri && $(CARGO) clippy --all-targets -- -D warnings

test:
	cd src-tauri && $(CARGO) test

check: fmt
	cd src-tauri && $(CARGO) fmt --check
	cd src-tauri && $(CARGO) clippy --all-targets -- -D warnings
	cd src-tauri && $(CARGO) test

build:
	cd src-tauri && $(TAURI) build --no-bundle

run:
	cd src-tauri && $(CARGO) run

package:
	cd src-tauri && $(TAURI) build

package-deb:
	cd src-tauri && $(TAURI) build --bundles deb

package-appimage:
	cd src-tauri && $(TAURI) build --bundles appimage

clean:
	cd src-tauri && $(CARGO) clean
	rm -rf src-tauri/target/release/bundle
