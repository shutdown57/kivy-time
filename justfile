default: ci

ci: lint test deny

lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p loop-core --all-targets --features failpoints -- -D warnings

test:
    cargo nextest run --workspace --no-tests=pass
    cargo test --workspace --doc
    cargo test -p loop-core --features failpoints --test store_failpoints

deny:
    cargo deny check
