PREFIX ?= $(HOME)/.local
ACCOUNTS ?= 3

.PHONY: build install

build:
	cargo build --release --locked

install:
	cargo install --path . --locked --force --root $(PREFIX)
	$(PREFIX)/bin/agy-accounts link --count $(ACCOUNTS) --dir $(PREFIX)/bin
