set shell := ["zsh", "-cu"]

default:
    @just --list

fmt:
    cargo fmt --all --check

lint:
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo test --workspace

arch-check:
    @echo "Checking strict crate dependency DAG (zero grammars in cutline-tia, isolated adapters)..."
    @if cargo tree -p cutline-tia --edges normal 2>/dev/null | grep -E "tree-sitter|cutline-adapter-"; then \
        echo "ERROR: cutline-tia must never depend on Tree-sitter grammars or language adapters"; \
        exit 1; \
    fi
    @for crate in cutline-adapter-rust cutline-adapter-ts cutline-adapter-python cutline-adapter-go cutline-adapter-generic; do \
        if cargo tree -p "$crate" --edges normal 2>/dev/null | grep -E "cutline-tia|cutline-cli"; then \
            echo "ERROR: $crate must depend only on cutline-core"; \
            exit 1; \
        fi; \
    done
    @echo "Architecture DAG check passed."

verify: fmt lint test arch-check

build:
    cargo build --release -p cutline-cli
