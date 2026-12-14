PREFIX ?= $(HOME)/.local
ACCOUNTS ?= 3
MOUNT_HELPER := /usr/local/libexec/agy-mount-$(shell id -u)

.PHONY: build install install-helper uninstall-helper

build:
	cargo build --release --locked

install-helper:
	@set -eu; test "$$(id -u)" != 0; \
	stage=$$(mktemp -d); \
	trap 'rm -rf "$$stage"' EXIT; \
	cargo install --path . --bin agy-mount --locked --no-track --root "$$stage"; \
	test -d /usr/local/libexec || sudo install -d -o root -g root -m 0755 /usr/local/libexec; \
	tmp=$$(sudo mktemp /usr/local/libexec/.agy-mount.XXXXXXXX); \
	trap 'rm -rf "$$stage"; sudo rm -f "$$tmp"' EXIT; \
	sudo install -o root -g root -m 0700 "$$stage/bin/agy-mount" "$$tmp"; \
	sudo setfacl -m "u:$$(id -u):rx" "$$tmp"; \
	sudo setcap cap_sys_admin=ep "$$tmp"; \
	sudo mv -Tf "$$tmp" "$(MOUNT_HELPER)"

uninstall-helper:
	sudo rm -f "$(MOUNT_HELPER)"

install:
	cargo install --path . --bin agy-accounts --locked --force --root $(PREFIX)
	$(PREFIX)/bin/agy-accounts link --count $(ACCOUNTS) --dir $(PREFIX)/bin
	$(MAKE) install-helper
