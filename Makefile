# The host program builds with any cargo: `make`. The Windows helper needs a Windows
# target, which Arch's rust package does not have. `make guest` therefore keeps a
# toolchain of its own in .toolchain; nothing is installed system-wide.
ROOT        := $(CURDIR)/.toolchain
MINGW       := $(ROOT)/mingw
GUEST_CARGO := $(ROOT)/cargo/bin/cargo
MINGW_GCC   := $(MINGW)/usr/bin/x86_64-w64-mingw32-gcc
TARGET      := x86_64-pc-windows-gnu
GUEST_ENV   := RUSTUP_HOME=$(ROOT)/rustup CARGO_HOME=$(ROOT)/cargo PATH=$(MINGW)/usr/bin:$(PATH) \
               CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
PREFIX      ?= /usr/local
DESTDIR     ?=

.PHONY: all host guest guest-clippy guest-test toolchain completions install

all: host

host:
	cargo build --release --locked

toolchain: $(GUEST_CARGO) $(MINGW_GCC)

$(GUEST_CARGO):
	mkdir -p $(ROOT)
	curl -sSf -o $(ROOT)/rustup-init https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init
	chmod +x $(ROOT)/rustup-init
	RUSTUP_HOME=$(ROOT)/rustup CARGO_HOME=$(ROOT)/cargo $(ROOT)/rustup-init -y --no-modify-path \
	    --profile minimal --component clippy --default-toolchain stable --target $(TARGET)

# Downloads the packages pacman would install, checks their signatures and extracts them.
$(MINGW_GCC):
	mkdir -p $(MINGW)/pkg
	cd $(MINGW)/pkg && pacman -Sp mingw-w64-crt mingw-w64-headers mingw-w64-binutils mingw-w64-gcc mingw-w64-winpthreads \
	    | grep -E 'mingw-w64-(crt|headers|binutils|gcc|winpthreads)-' \
	    | while read -r url; do \
	        file=$${url##*/}; \
	        curl -sSfLO "$$url" && curl -sSfLO "$$url.sig" \
	        && pacman-key --verify "$$file.sig" "$$file" \
	        && tar -xf "$$file" -C .. --exclude='.*' || exit 1; \
	    done

guest: toolchain
	$(GUEST_ENV) $(GUEST_CARGO) build --release --locked --target $(TARGET) -p qemu-mcp-guest

guest-clippy: toolchain
	$(GUEST_ENV) $(GUEST_CARGO) clippy --release --locked --target $(TARGET) -p qemu-mcp-guest

# Runs the helper under Wine on an invisible display. Needs wine and gamescope.
guest-test: toolchain
	$(GUEST_ENV) $(GUEST_CARGO) build --release --locked --target $(TARGET) -p qemu-mcp-guest --bins --examples
	cargo test --locked -p qemu-mcp-core --test guest_wine -- --ignored --nocapture

completions: host
	target/release/qemu-mcp completions bash > completions/qemu-mcp.bash
	target/release/qemu-mcp completions zsh > completions/_qemu-mcp
	target/release/qemu-mcp completions fish > completions/qemu-mcp.fish

install:
	install -Dm755 target/release/qemu-mcp $(DESTDIR)$(PREFIX)/bin/qemu-mcp
	install -Dm644 target/$(TARGET)/release/qemu-mcp-guest.exe $(DESTDIR)$(PREFIX)/lib/qemu-mcp/qemu-mcp-guest.exe
	install -Dm644 data/config.example.toml $(DESTDIR)$(PREFIX)/share/qemu-mcp/config.example.toml
	install -Dm644 packaging/60-qemu-mcp-usbmon.rules $(DESTDIR)$(PREFIX)/share/qemu-mcp/60-qemu-mcp-usbmon.rules
	install -Dm644 skill/qemu-mcp/SKILL.md $(DESTDIR)$(PREFIX)/share/qemu-mcp/skill/qemu-mcp/SKILL.md
	install -Dm644 completions/qemu-mcp.bash $(DESTDIR)$(PREFIX)/share/bash-completion/completions/qemu-mcp
	install -Dm644 completions/_qemu-mcp $(DESTDIR)$(PREFIX)/share/zsh/site-functions/_qemu-mcp
	install -Dm644 completions/qemu-mcp.fish $(DESTDIR)$(PREFIX)/share/fish/vendor_completions.d/qemu-mcp.fish
