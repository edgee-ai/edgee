BIN_DIR := $(HOME)/.local/bin
BINARY := target/release/edgee
# Reflex is a default feature; on Apple silicon it runs on the GPU.
FEATURES := $(if $(filter Darwin-arm64,$(shell uname -s)-$(shell uname -m)),--features reflex-metal,)

.PHONY: build install

build:
	cargo build --release $(FEATURES)

install: build
	mkdir -p $(BIN_DIR)
	ln -sf $(CURDIR)/$(BINARY) $(BIN_DIR)/edgee
