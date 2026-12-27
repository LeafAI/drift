CARGO ?= cargo
CARGO_TARGET_DIR ?= target
VERSION ?= $(shell awk -F '"' '/^version = / {print $$2; exit}' crates/drift/Cargo.toml)
PKG := $(CARGO_TARGET_DIR)/drift-$(VERSION)-macos-$(shell uname -m).pkg

.PHONY: build pkg pkg-test

build:
	$(CARGO) build $(RELEASE_FLAGS)

# The web database dependency branches 0.4.6 fails on recent nightly Rust.
# Scope stable to the installer build, including its recursive make invocation.
pkg: export RUSTUP_TOOLCHAIN ?= stable
pkg:
	@test "$$(uname -s)" = Darwin || { echo 'make pkg requires macOS' >&2; exit 1; }
	$(MAKE) build
	sh packaging/macos/build-pkg.sh "$(CARGO_TARGET_DIR)/release/drift" "$(VERSION)" "$(PKG)"

pkg-test: pkg
	python3 packaging/macos/test-pkg.py "$(PKG)"

# Release jobs can pass the exact binary they already built and smoke-tested.
OUT_DIR ?= $(CARGO_TARGET_DIR)
LINUX_TARGET ?= $(shell uname -m)-unknown-linux-musl
WINDOWS_TARGET := x86_64-pc-windows-msvc
RELEASE_FEATURES = chat,headless-browser,web,web-auth,zulip,vault
MACOS_RELEASE_FEATURES = chat,headless-browser,web,web-auth,zulip,vault,mac
RELEASE_FLAGS = --locked --release -p drift --features $(if $(filter Darwin,$(shell uname -s)),$(MACOS_RELEASE_FEATURES),$(RELEASE_FEATURES)) --target-dir "$(CARGO_TARGET_DIR)"
CROSS_RELEASE_FLAGS = --locked --release -p drift --features $(RELEASE_FEATURES) --target-dir "$(CARGO_TARGET_DIR)"

.PHONY: deb rpm linux-build linux-test exe msi windows-build

ifndef LINUX_BIN
LINUX_BIN := $(CARGO_TARGET_DIR)/$(LINUX_TARGET)/release/drift
linux-build:
	$(CARGO) build $(CROSS_RELEASE_FLAGS) --target $(LINUX_TARGET)
endif

deb rpm: linux-build
	sh packaging/linux/build.sh $@ "$(LINUX_BIN)" "$(VERSION)" "$(OUT_DIR)"

linux-test: deb rpm
	sh packaging/linux/test.sh "$(LINUX_BIN)" "$(OUT_DIR)" "$(VERSION)"

ifndef WINDOWS_BIN
WINDOWS_BIN := $(CARGO_TARGET_DIR)/$(WINDOWS_TARGET)/release/drift.exe
windows-build:
	$(CARGO) xwin build $(CROSS_RELEASE_FLAGS) --target $(WINDOWS_TARGET)
endif

# The EXE setup embeds the MSI. A single invocation emits both and the portable CLI.
exe: msi

msi: windows-build
	sh packaging/windows/build.sh "$(WINDOWS_BIN)" "$(VERSION)" "$(OUT_DIR)"
