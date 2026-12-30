BIN_DIR := $(HOME)/.local/bin
BINARY := target/release/edgee
# Reflex is a default feature; on Apple silicon it runs on the GPU.
FEATURES := $(if $(filter Darwin-arm64,$(shell uname -s)-$(shell uname -m)),--features reflex-metal,)

.PHONY: build install update-playground

build:
	cargo build --release $(FEATURES)

install: build
	mkdir -p $(BIN_DIR)
	ln -sf $(CURDIR)/$(BINARY) $(BIN_DIR)/edgee

update-playground:
	python3 -B scripts/test_update_playground.py
	python3 scripts/update-playground.py
	cargo test --locked -p edgee-cli --lib commands::reflex::playground
