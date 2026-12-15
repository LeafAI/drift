CARGO ?= cargo
CARGO_TARGET_DIR ?= target
VERSION ?= $(shell awk -F '"' '/^version = / {print $$2; exit}' crates/drift/Cargo.toml)
PKG := $(CARGO_TARGET_DIR)/drift-$(VERSION)-macos-$(shell uname -m).pkg

.PHONY: build pkg pkg-test

build:
	$(CARGO) build --locked --release -p drift --features web,web-auth --target-dir "$(CARGO_TARGET_DIR)"

pkg:
	@test "$$(uname -s)" = Darwin || { echo 'make pkg requires macOS' >&2; exit 1; }
	$(MAKE) build
	sh packaging/macos/build-pkg.sh "$(CARGO_TARGET_DIR)/release/drift" "$(VERSION)" "$(PKG)"

pkg-test: pkg
	python3 packaging/macos/test-pkg.py "$(PKG)"
