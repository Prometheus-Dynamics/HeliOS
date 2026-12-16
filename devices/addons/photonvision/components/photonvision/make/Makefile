# The PhotonVision add-on's tree, $(OUT)/tree (component.toml). Two targets, one per step:
#   fetch  the prefetch, the only step with the network: upstream's release jar, checked against
#          packaging/upstream.toml, and the crates both Cargo.locks name, vendored.
#   build  offline: the stripped jar, checked (payload.py verify and scan); the adapter, the start program and its
#          library; our one class; the Java runtime.
SHELL := /bin/bash
.SHELLFLAGS := -euo pipefail -c
W := /work/build
BOARD := aarch64-unknown-linux-gnu
KIND := linuxarm64
PY := python3 -I -B
PAYLOAD := $(PY) $(DEPS)/packaging/payload.py
TREE := $(OUT)/tree

# Gaia's step may use every core; this one keeps to six.
export CARGO_BUILD_JOBS ?= 6
export CARGO_HOME := $(W)/cargo-home
export PATH := $(W)/rust/bin:$(DEPS)/zig:$(DEPS)/jdk/bin:$(PATH)
export ZIG_TARGET := aarch64-linux-gnu.2.36
export ZIG_GLOBAL_CACHE_DIR := $(W)/zig-cache
export ZIG_LOCAL_CACHE_DIR := $(W)/zig-cache
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER := $(W)/zigcc

# The URLs Cargo.lock names, from the repositories beside their sources (Gaia's docs/git-sources.md).
GITHUB := https://github.com/Prometheus-Dynamics
FROM_HERE := GIT_CONFIG_COUNT=3 \
	GIT_CONFIG_KEY_0=url.file://$(DEPS)/eidos.git.insteadOf GIT_CONFIG_VALUE_0=$(GITHUB)/Eidos.git \
	GIT_CONFIG_KEY_1=url.file://$(DEPS)/styx.git.insteadOf GIT_CONFIG_VALUE_1=$(GITHUB)/Styx.git \
	GIT_CONFIG_KEY_2=url.file://$(DEPS)/lemnos.git.insteadOf GIT_CONFIG_VALUE_2=$(GITHUB)/Lemnos.git \
	CARGO_NET_GIT_FETCH_WITH_CLI=true

toolchain:
	mkdir -p $(W)/rust $(CARGO_HOME)
	cp -r $(DEPS)/rustc/rustc/. $(DEPS)/cargo/cargo/. $(DEPS)/std-host/rust-std-x86_64-unknown-linux-gnu/. \
	    $(DEPS)/std-board/rust-std-$(BOARD)/. $(W)/rust/
	install -m 0755 $(DEPS)/zigcc/zigcc-aarch64-gnu $(W)/zigcc

fetch: toolchain
	read -r tag file sha < <($(PY) -c 'import sys, tomllib; p = tomllib.load(open(sys.argv[1], "rb"))["photonvision"]; j = p["$(KIND)"]; print(p["version"], j["file"], j["sha256"])' $(DEPS)/packaging/upstream.toml); \
	    curl -fsSL -o $(OUT)/photonvision.jar "https://github.com/PhotonVision/photonvision/releases/download/$$tag/$$file"; \
	    echo "$$sha  $(OUT)/photonvision.jar" | sha256sum -c
	$(FROM_HERE) cargo vendor --locked --versioned-dirs --manifest-path $(DEPS)/adapter/Cargo.toml \
	    -s $(DEPS)/start/Cargo.toml $(OUT)/vendor > $(W)/cargo.toml
	sed 's|$(OUT)/vendor|$(DEPS)/prefetch/vendor|' $(W)/cargo.toml > $(OUT)/cargo.toml

build: toolchain
	cp $(DEPS)/prefetch/cargo.toml $(CARGO_HOME)/config.toml
	for c in adapter start; do \
	    cargo build --offline --locked --release --target $(BOARD) --manifest-path $(DEPS)/$$c/Cargo.toml --target-dir $(W)/target; \
	done
	mkdir -p $(TREE)/{bin,shell,lib,jar} $(W)/cls
	install -m 0755 $(W)/target/$(BOARD)/release/start $(TREE)/bin/start
	install -m 0644 $(W)/target/$(BOARD)/release/libpvport.so $(TREE)/lib/libpvport.so
	ln -s ../bin/start $(TREE)/shell/bash
	$(PAYLOAD) strip --kind $(KIND) --pinned $(DEPS)/prefetch/photonvision.jar --out $(TREE)/jar/photonvision.jar
	$(PAYLOAD) verify --kind $(KIND) --pinned $(DEPS)/prefetch/photonvision.jar --stripped $(TREE)/jar/photonvision.jar
	$(PAYLOAD) overlay --kind $(KIND) --stripped $(TREE)/jar/photonvision.jar \
	    --adapter $(W)/target/$(BOARD)/release/libpvadapter.so --out $(TREE)/jar/overlay.jar
	javac -Xlint:all -Werror --release 25 -cp $(TREE)/jar/photonvision.jar -d $(W)/cls \
	    $(DEPS)/start/java/org/photonvision/addon/*.java
	jar --create --date=1980-02-01T00:00:00Z --file $(TREE)/jar/start.jar -C $(W)/cls .
	$(PAYLOAD) scan --kind $(KIND) $(TREE)/jar
	cp -r $(DEPS)/jre $(TREE)/jre
	chmod -R u+w $(TREE)/jre
# The shared class archives of the modes this Java is not run in (the board's is classes.jsa): 46 MB.
	rm $(TREE)/jre/lib/server/classes_{nocoops,coh,nocoops_coh}.jsa
# Java's windows, fonts, sound and picture arithmetic. PhotonVision has no window: of java.desktop it uses colours, and
# JPEG and PNG for its saved pictures (libawt, libawt_headless, libjavajpeg).
	rm $(TREE)/jre/lib/lib{awt_xawt,jawt,fontmanager,freetype,lcms,mlib_image,splashscreen,jsound}.so
	chmod 0644 $(TREE)/jar/*

.PHONY: toolchain fetch build
