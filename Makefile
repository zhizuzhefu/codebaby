.PHONY: help build test lint fmt check mac-app mac-release install-mac release

CARGO ?= $(if $(shell command -v cargo-ramremote 2>/dev/null),cargo ramremote,cargo)

help:
	@echo "make build         编译整个 workspace"
	@echo "make test          运行全部测试"
	@echo "make lint          clippy（-D warnings）"
	@echo "make fmt           格式化代码（cargo fmt --all）"
	@echo "make check         先 lint 再 test"
	@echo "make mac-app       只构建签名的 .app（不公证、不出 DMG，本机自用）"
	@echo "make mac-release   构建签名 + 公证的 codebaby.app 与 DMG（build/mac/）"
	@echo "make install-mac   安装 build/mac/codebaby.app 到 /Applications"
	@echo "make release       发版：测试 → 本机签名公证 DMG → GitHub Release（见 docs/RELEASING.md）"

build:
	$(CARGO) build --workspace

test:
	nice -n 10 $(CARGO) test --workspace

lint:
	nice -n 10 $(CARGO) clippy --workspace --all-targets -- -D warnings

fmt:
	cargo fmt --all

check: lint test

mac-app:
	SKIP_NOTARIZE=1 SKIP_DMG=1 MAC_ARCH=$${MAC_ARCH:-arm64} scripts/build-mac-release.sh

mac-release:
	scripts/build-mac-release.sh

install-mac:
	scripts/install-mac.sh

release:
	scripts/release.sh
