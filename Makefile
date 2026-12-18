# Development commands. CI runs the same targets; see CONTRIBUTING.md.

.DEFAULT_GOAL := help
SHELL := /bin/sh

# The repo's own virtualenv, if there is one, holds maturin and pytest.
ifneq ($(wildcard .venv/bin),)
export PATH := $(CURDIR)/.venv/bin:$(PATH)
endif

.PHONY: help
help: ## Show the targets
	@grep -E '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "  %-12s %s\n", $$1, $$2}'

.PHONY: no-bless
no-bless:
	@if [ -n "$${CARBONTRACKER_BLESS:-}" ]; then \
		echo "CARBONTRACKER_BLESS is set: format tests would rewrite their own expectations." >&2; exit 2; \
	fi

.PHONY: lint
lint: ## Clippy over the workspace, warnings as errors
	cargo clippy --workspace --all-targets -- -D warnings

.PHONY: test
test: no-bless ## Rust tests, the generated sessions included
	cargo test --workspace

.PHONY: build-dev
build-dev: ## Build the Python package into the active environment
	maturin develop -m crates/python/Cargo.toml --quiet

.PHONY: wheel
wheel: ## Build the Python wheel into dist/
	maturin build --release -m crates/python/Cargo.toml -o dist

# From inside tests/ so the installed package is imported, not the source tree.
.PHONY: test-python
test-python: no-bless ## Python tests against the installed package
	cd crates/python/tests && pytest -q

.PHONY: model
model: ## Many more generated sessions through the tracker state
	PROPTEST_CASES=100000 cargo test --release -p carbontracker --lib state::model

.PHONY: review
review: ## Every printout, for a person to read
	cargo review-printouts >/dev/null
	@echo "read: target/review/printouts.html"

.PHONY: live
live: ## Tests that need network; Electricity Maps ones need keys
	cargo test -p carbontracker-providers --test live_location -- --ignored
	cargo test -p carbontracker-providers --test live_open_intensity -- --ignored --test-threads=1
	@if [ -n "$${CARBONTRACKER_EM_FREE_KEY:-}" ]; then \
		cargo test -p carbontracker-providers --test live_intensity -- --ignored free_key; \
	else echo "CARBONTRACKER_EM_FREE_KEY unset: free_key skipped"; fi
	@if [ -n "$${CARBONTRACKER_EM_PAID_KEY:-}" ]; then \
		cargo test -p carbontracker-providers --test live_intensity -- --ignored paid_key; \
	else echo "CARBONTRACKER_EM_PAID_KEY unset: paid_key skipped"; fi

.PHONY: python
python:
	@if command -v maturin >/dev/null 2>&1; then $(MAKE) --no-print-directory build-dev test-python; \
	else echo "python: skipped (no maturin)"; fi

.PHONY: all
all: lint test python review ## Everything offline and deterministic
