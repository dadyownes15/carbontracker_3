# Development commands. CI runs the same targets; see CONTRIBUTING.md.

.DEFAULT_GOAL := help
SHELL := /bin/sh

# The repo's own virtualenv, made by `make setup` (uv), holds maturin and pytest.
# Named by full path too: make 3.81, which macOS ships, runs a plain command
# without looking at a PATH the Makefile exports.
MATURIN ?= maturin
PYTEST ?= pytest
ifneq ($(wildcard .venv/bin),)
export PATH := $(CURDIR)/.venv/bin:$(PATH)
MATURIN := $(CURDIR)/.venv/bin/maturin
PYTEST := $(CURDIR)/.venv/bin/pytest
endif

QUICKCHECK_CASES ?= 200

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
test: no-bless ## Rust tests, and the QuickCheck counterexamples replayed
	cargo test --workspace
	cargo test -p carbontracker --features replay --test replay_cases

.PHONY: setup
setup: ## Make .venv with the package and the dev tools (needs uv)
	uv sync

.PHONY: setup-docs
setup-docs: ## Add the docs tools to .venv (Python 3.11 or later)
	uv sync --group docs

.PHONY: build-dev
build-dev: ## Build the Python package into the active environment
	$(MATURIN) develop -m crates/python/Cargo.toml --quiet

.PHONY: wheel
wheel: ## Build the Python wheel into dist/
	$(MATURIN) build --release -m crates/python/Cargo.toml -o dist

# From inside tests/ so the installed package is imported, not the source tree.
.PHONY: test-python
test-python: no-bless ## Python tests against the installed package
	cd crates/python/tests && $(PYTEST) -q

.PHONY: quickcheck
quickcheck: ## Generated programs through the engine (needs cabal)
	@if ! command -v cabal >/dev/null 2>&1; then echo "quickcheck: skipped (no cabal)"; exit 0; fi; \
	cargo build -q -p carbontracker --features replay --bins && \
	cd quickcheck && QUICKCHECK_CASES=$(QUICKCHECK_CASES) cabal test -v0 --test-show-details=direct

.PHONY: review
review: ## Every printout, for a person to read
	cargo review-printouts >/dev/null
	@echo "read: target/review/printouts.html"

.PHONY: live
live: ## Tests that need network; Electricity Maps ones need keys
	cargo test -p carbontracker-providers --test live_location -- --ignored
	@if [ -n "$${CARBONTRACKER_EM_FREE_KEY:-}" ]; then \
		cargo test -p carbontracker-providers --test live_intensity -- --ignored free_key; \
	else echo "CARBONTRACKER_EM_FREE_KEY unset: free_key skipped"; fi
	@if [ -n "$${CARBONTRACKER_EM_PAID_KEY:-}" ]; then \
		cargo test -p carbontracker-providers --test live_intensity -- --ignored paid_key; \
	else echo "CARBONTRACKER_EM_PAID_KEY unset: paid_key skipped"; fi

.PHONY: python
python:
	@if command -v $(MATURIN) >/dev/null 2>&1; then $(MAKE) --no-print-directory build-dev test-python; \
	else echo "python: skipped (no maturin)"; fi

.PHONY: all
all: lint test python quickcheck review ## Everything offline and deterministic
