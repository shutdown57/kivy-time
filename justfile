default: ci

ci: lint test deny hygiene

lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p kivy-time-core --all-targets --features failpoints -- -D warnings
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p kivy-time-client -p kivy-time-proto

test:
    cargo nextest run --workspace --no-tests=pass
    cargo test --workspace --doc
    cargo test -p kivy-time-core --features failpoints --test store_failpoints --test wal_warnings

deny:
    cargo deny check

# Each fuzz target for SECS seconds (needs nightly and cargo-fuzz).
fuzz secs="60":
    cd fuzz && for t in frame handshake resp wal snapshot cron time_parse http_json; do \
        cargo +nightly fuzz run $t -- -max_total_time={{secs}} -rss_limit_mb=2048 || exit 1; done

# typos, unused dependencies.
hygiene:
    typos
    cargo shear
