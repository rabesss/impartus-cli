.PHONY: help build build-release build-gui config-init test test-gui lint lint-gui fmt policy run-api clean install pre-commit-install pre-commit security security-gitleaks security-audit security-deny security-trivy

CONFIG_FILE ?= config.json
SAMPLE_CONFIG ?= sample.config.json
CARGO ?= cargo
PYTHON ?= python3

help:
	@echo "Targets:"
	@echo "  build               Debug build of the impartus CLI"
	@echo "  build-release       Release build of the impartus CLI (target/release/impartus)"
	@echo "  build-gui           Release build of the native GUI (gui/target/release/impartus-gui)"
	@echo "  install             cargo install the impartus CLI"
	@echo "  config-init         Create or secure $(CONFIG_FILE) (mode 0600)"
	@echo "  test                cargo test for the CLI and core, default and all features"
	@echo "  test-gui            cargo test for the GUI workspace"
	@echo "  lint                cargo fmt --check and clippy for the CLI and core"
	@echo "  lint-gui            cargo fmt --check and clippy for the GUI workspace"
	@echo "  fmt                 cargo fmt for both workspaces"
	@echo "  policy              Repository policy tests (needs PyYAML)"
	@echo "  run-api             Start the loopback API server on port 8080"
	@echo "  security            gitleaks, cargo-audit, cargo-deny and trivy, when installed"
	@echo "  pre-commit-install  Install the pre-commit hooks"
	@echo "  pre-commit          Run the pre-commit hooks on every file"
	@echo "  clean               cargo clean for both workspaces"

build:
	$(CARGO) build --locked -p impartus-cli --features server

build-release:
	$(CARGO) build --release --locked -p impartus-cli --features server

build-gui:
	cd gui && $(CARGO) build --release --locked

# Create a private config file, or secure an existing one without overwriting it.
config-init:
	@if [ -e "$(CONFIG_FILE)" ]; then \
		chmod 600 "$(CONFIG_FILE)" && \
		echo "Secured existing $(CONFIG_FILE) (mode 0600)."; \
	else \
		install -m 600 "$(SAMPLE_CONFIG)" "$(CONFIG_FILE)" && \
		echo "Created $(CONFIG_FILE) from $(SAMPLE_CONFIG) (mode 0600)."; \
	fi

test:
	$(CARGO) test --workspace --locked
	$(CARGO) test --workspace --all-features --locked

test-gui:
	cd gui && $(CARGO) test --workspace --locked

fmt:
	$(CARGO) fmt --all
	cd gui && $(CARGO) fmt --all

lint:
	$(CARGO) fmt --all --check
	$(CARGO) clippy --all-targets --workspace --locked -- -D warnings
	$(CARGO) clippy --all-targets --workspace --all-features --locked -- -D warnings

lint-gui:
	cd gui && $(CARGO) fmt --all --check
	cd gui && $(CARGO) clippy --all-targets --workspace --locked -- -D warnings

policy:
	$(PYTHON) -m unittest discover -s tests/policy -v

run-api:
	$(CARGO) run --locked -p impartus-cli --features server -- serve --port 8080

install:
	$(CARGO) install --locked --path crates/impartus-cli --features server

clean:
	$(CARGO) clean
	cd gui && $(CARGO) clean

pre-commit-install:
	@command -v pre-commit >/dev/null 2>&1 || { echo "pre-commit not found. Install with: pip install pre-commit"; exit 1; }
	pre-commit install

pre-commit:
	pre-commit run --all-files

security: security-gitleaks security-audit security-deny security-trivy

security-gitleaks:
	@command -v gitleaks >/dev/null 2>&1 || { echo "gitleaks not found, skipping"; exit 0; }; \
	gitleaks detect --config .gitleaks.toml --redact -v

security-audit:
	@$(CARGO) audit --version >/dev/null 2>&1 || { echo "cargo-audit not found, skipping (cargo install --locked cargo-audit)"; exit 0; }; \
	$(CARGO) audit --file Cargo.lock && $(CARGO) audit --file gui/Cargo.lock

security-deny:
	@$(CARGO) deny --version >/dev/null 2>&1 || { echo "cargo-deny not found, skipping (cargo install --locked cargo-deny)"; exit 0; }; \
	$(CARGO) deny --locked check bans sources && cd gui && $(CARGO) deny --locked check bans sources

security-trivy:
	@command -v trivy >/dev/null 2>&1 || { echo "trivy not found, skipping"; exit 0; }; \
	trivy fs --scanners vuln,secret,misconfig --severity CRITICAL,HIGH,MEDIUM .
