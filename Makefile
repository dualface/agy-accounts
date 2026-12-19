PREFIX ?= $(HOME)/.local
ACCOUNTS ?= 3
OS := $(shell uname -s)
MOUNT_HELPER := /usr/local/libexec/agy-mount-$(shell id -u)

.PHONY: build install install-helper uninstall-helper release

build:
ifeq ($(OS),Darwin)
	cargo build --release --locked --bin agy-accounts
else
	cargo build --release --locked
endif

ifeq ($(OS),Linux)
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

else
install-helper uninstall-helper:
	@echo "The mount helper is only available on Linux." >&2; exit 1
endif

install:
	cargo install --path . --bin agy-accounts --locked $(if $(filter Linux,$(OS)),--force) --root "$(PREFIX)"
	"$(PREFIX)/bin/agy-accounts" link --count $(ACCOUNTS) --dir "$(PREFIX)/bin"
ifeq ($(OS),Linux)
	$(MAKE) install-helper
endif

release:
	@test -n "$(VERSION)" || { echo "usage: make release VERSION=X.Y.Z" >&2; exit 2; }
	scripts/release.sh "$(VERSION)"
