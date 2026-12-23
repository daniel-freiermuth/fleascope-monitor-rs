# FleaScope Live Oscilloscope Makefile
.PHONY: build run clean release help dev-check watch fmt-check ci mutants

# Default target
all: build

# Build the application in debug mode
build:
	cargo build

# Run the application
run:
	cargo run

# Build and run in one command
dev: build run

# Development workflow: format, lint, build, then run
dev-check: fmt lint build run

# Watch for changes and rebuild (requires cargo-watch: cargo install cargo-watch)
watch:
	cargo watch -x build

# Build and run in one command
dev: build run

# Build for release (optimized)
release:
	cargo build --release

# Run the release version
run-release: release
	./target/release/fleascope-live-rs

# Clean build artifacts
clean:
	cargo clean

# Check code without building
check:
	cargo check

# Run tests
test:
	cargo test

# Format code
fmt:
	cargo fmt

# Run clippy linter
lint:
	cargo clippy

# Check formatting without rewriting files (fails on unformatted code)
fmt-check:
	cargo fmt --all -- --check

# Run the same checks as .github/workflows/ci.yml; fails on any violation.
# clippy fails on any warning, including the pedantic group in Cargo.toml's [lints] tables.
ci: fmt-check
	cargo clippy --locked --all-targets -- -D warnings
	cargo nextest run --locked --profile ci

# Mutation-test the lines changed since the merge base with MUTANTS_BASE, committed or
# not (untracked files are not in the diff), like .github/workflows/mutants.yml does for
# a pull request. Settings and exclusions live in .cargo/mutants.toml; results go to
# mutants.out/. Fails on any missed mutant or timeout.
# Mutates the working tree while it runs (--in-place, to reuse target/): do not edit files
# until it finishes. Requires cargo-mutants: cargo install --locked cargo-mutants@27.1.0
MUTANTS_BASE ?= origin/master
mutants:
	@base=$$(git merge-base $(MUTANTS_BASE) HEAD) && diff=$$(mktemp) && \
	git diff --relative $$base > $$diff && \
	cargo mutants --no-shuffle --in-place --in-diff $$diff; \
	status=$$?; rm -f $$diff; exit $$status

# Install dependencies
deps:
	cargo fetch

# Show help
help:
	@echo "Available targets:"
	@echo "  build        - Build the application in debug mode"
	@echo "  run          - Run the application"
	@echo "  dev          - Build and run in development mode"
	@echo "  dev-check    - Format, lint, build, and run (full dev workflow)"
	@echo "  watch        - Watch for changes and rebuild (requires cargo-watch)"
	@echo "  release      - Build optimized release version"
	@echo "  run-release  - Run the release version"
	@echo "  clean        - Clean build artifacts"
	@echo "  check        - Check code without building"
	@echo "  test         - Run tests"
	@echo "  fmt          - Format code"
	@echo "  fmt-check    - Check formatting without modifying files"
	@echo "  lint         - Run clippy linter"
	@echo "  ci           - Run the CI checks (fmt-check, clippy, test) locally"
	@echo "  mutants      - Mutation-test lines changed since MUTANTS_BASE (default origin/master)"
	@echo "  deps         - Install dependencies"
	@echo "  help         - Show this help message"
