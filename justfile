default: ci

ci: lint test deny

lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo nextest run --workspace --no-tests=pass
    cargo test --workspace --doc

deny:
    cargo deny check
