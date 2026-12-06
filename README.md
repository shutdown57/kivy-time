# loop

A temporal key/value database: each key maps to a time (plus an optional typed value), with a reverse `time → keys` index, repeats (simple and cron), and due-time events. Written in Rust.

Status: pre-alpha, scaffolding only. See [plan.md](plan.md) for the roadmap.

## Build

```sh
cargo build --workspace
just ci   # fmt, clippy, tests, cargo-deny
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
