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
    @echo "Checking strict crate dependency DAG (zero grammars in core modules, zero sideways module imports, isolated adapters)..."
    @for core_mod in cutline-graph cutline-tia cutline-scope cutline-shard cutline-optimise cutline-matrix; do \
        if cargo tree -p "$core_mod" --edges normal 2>/dev/null | grep -E "tree-sitter|cutline-adapter-"; then \
            echo "ERROR: $core_mod must never depend on Tree-sitter grammars or language adapters"; \
            exit 1; \
        fi; \
    done
    @if cargo tree -p cutline-scope --edges normal 2>/dev/null | grep -E "cutline-tia|cutline-shard|cutline-optimise"; then \
        echo "ERROR: cutline-scope must never import cutline-tia, cutline-shard, or cutline-optimise"; \
        exit 1; \
    fi
    @if cargo tree -p cutline-tia --edges normal 2>/dev/null | grep -E "cutline-scope|cutline-shard|cutline-optimise"; then \
        echo "ERROR: cutline-tia must never import cutline-scope, cutline-shard, or cutline-optimise"; \
        exit 1; \
    fi
    @if cargo tree -p cutline-shard --edges normal 2>/dev/null | grep -E "cutline-graph|cutline-tia|cutline-scope|cutline-optimise"; then \
        echo "ERROR: cutline-shard must never import cutline-graph, cutline-tia, cutline-scope, or cutline-optimise"; \
        exit 1; \
    fi
    @for crate in cutline-adapter-rust cutline-adapter-ts cutline-adapter-python cutline-adapter-go cutline-adapter-generic; do \
        if cargo tree -p "$crate" --edges normal 2>/dev/null | grep -E "cutline-graph|cutline-tia|cutline-scope|cutline-shard|cutline-optimise|cutline-matrix|cutline-cli"; then \
            echo "ERROR: $crate must depend only on cutline-core"; \
            exit 1; \
        fi; \
    done
    @echo "Architecture DAG check passed."

verify: fmt lint test arch-check

build:
    cargo build --release -p cutline-cli

benchmark config="benchmarks/configs/smoke.toml": build
    python3 benchmarks/runner.py run --config "{{config}}"

benchmark-lock config="benchmarks/configs/smoke.toml":
    python3 benchmarks/runner.py lock --config "{{config}}"

benchmark-diff old new:
    python3 benchmarks/runner.py diff "{{old}}" "{{new}}"

charts snapshot="benchmarks/results/baselines/scale-50x20-v1-summary.json" config="benchmarks/configs/charts.toml" out_dir="assets" suite="readme":
    python3 benchmarks/render_charts.py --snapshot "{{snapshot}}" --config "{{config}}" --out-dir "{{out_dir}}" --suite "{{suite}}"
