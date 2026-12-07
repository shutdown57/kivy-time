# Installing loop

One binary, `loop`, is both the server (`loop serve`) and the client. Pick
one of the ways below, then [check the install](#check-the-install).

## Release binaries

Each `v<version>` tag publishes a GitHub release for
[shutdown57/kv-time](https://github.com/shutdown57/kv-time/releases). It is
built by `dist` (`dist-workspace.toml`) and contains:

| Target | Notes |
|---|---|
| `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | glibc |
| `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` | static |

Every archive comes with a `sha256` checksum, a CycloneDX SBOM and a GitHub
build attestation. The binaries are built with `cargo auditable` and the
`mimalloc` allocator. Unpack the archive and put `loop` on your `PATH`.

## From source

Needs Rust 1.90 or newer (`rust-toolchain.toml` pins stable):

```sh
cargo install --locked --path crates/loop-cli
cargo install --locked --path crates/loop-cli --features mimalloc   # 4–10% faster (docs/benchmarks.md)
```

Optional feature `io-uring`: WAL writes through io_uring
(`storage.io_uring`). It shows no gain in the benchmarks.

## Arch Linux

`packaging/arch/PKGBUILD` follows the Arch Rust package guidelines. It builds
a release tag, runs the test suite in `check()`, and installs:

```sh
cd packaging/arch && makepkg -si
```

## Debian, Ubuntu, Fedora (.deb, .rpm)

`packaging/nfpm.yaml` builds both formats from a release build with
[nfpm](https://nfpm.goreleaser.com/):

```sh
cargo build --release -p loop-cli
target/release/loop man --dir target/man
for s in bash zsh fish; do target/release/loop completions $s > target/loop.$s; done
VERSION=0.1.0 ARCH=amd64 nfpm pkg -f packaging/nfpm.yaml -p deb -t target/   # or -p rpm
```

## What the packages install

| Path | Arch | .deb / .rpm |
|---|---|---|
| binary | `/usr/bin/loop` | `/usr/bin/loop` |
| system unit | `/usr/lib/systemd/system/loop.service` | same |
| user unit | `/usr/lib/systemd/user/loop.service` | same |
| man pages (one per command) | `/usr/share/man/man1/` | same |
| bash completion | `/usr/share/bash-completion/completions/loop` | same |
| zsh completion | `/usr/share/zsh/site-functions/_loop` | `/usr/share/zsh/vendor-completions/_loop` |
| fish completion | `/usr/share/fish/vendor_completions.d/loop.fish` | same |
| config | `/etc/loop/loop.toml` (empty, kept on upgrade) | `/etc/loop/` (directory) |
| licenses | `/usr/share/licenses/loop/` | `/usr/share/doc/loop/` |

Without a package, `loop man --dir DIR` writes the man pages and
`loop completions <bash|zsh|fish|elvish|powershell>` prints a completion
script.

## systemd

| Unit | Runs as | Data | Socket |
|---|---|---|---|
| `loop.service` (system) | `DynamicUser`, no capabilities | `/var/lib/loop` | `/run/loop/loop.sock` |
| `loop.service` (user, from `loop-user.service`) | you | `~/.local/state/loop` | `$XDG_RUNTIME_DIR/loop/loop.sock` |

```sh
sudo systemctl enable --now loop            # system
systemctl --user enable --now loop          # user
```

Both are `Type=notify`: `start` returns once every shard has recovered and the
listeners are up. `reload` sends SIGHUP (log filter, tokens). Hardening, the
io_uring syscall filter and the `systemd-analyze security` score are in
[operations.md](operations.md#systemd).

## Docker

```sh
docker run -v loop-data:/data -p 127.0.0.1:7170:7170 ghcr.io/shutdown57/kv-time
```

The image is a static musl build on `distroless/static`, running as non-root.
Data and the socket live in the `/data` volume. A mounted
`/etc/loop/loop.toml` is read. To publish the HTTP port, the server must
listen on `0.0.0.0` inside the container. loop refuses a non-loopback
listener without at least one token.

`packaging/compose/` runs loop with Prometheus and Grafana:

```sh
cd packaging/compose
loop token create --name admin --scopes admin     # keep the printed token
cp loop.toml.example loop.toml                    # paste the [[auth.tokens]] lines into it
docker compose up -d
```

The HTTP API is then on `127.0.0.1:7170`, RESP on `:6380`, Prometheus on
`:9090` and Grafana on `:3000` (dashboard "loop"). See
[operations.md](operations.md#docker).

## Configuration files

The server reads, lowest priority first:

1. `/etc/loop/loop.toml`
2. `$XDG_CONFIG_HOME/loop/loop.toml` (default `~/.config/loop/loop.toml`)
3. `--config FILE`
4. `LOOP_<SECTION>_<KEY>` environment variables
5. `--set section.key=value`

Every setting has a default, so no file is needed to start.
`loop config print-default > loop.toml` gives a complete file to edit, and
`loop config check loop.toml` validates it. See [config.md](config.md).

Client defaults (output format, socket, token file) go in
`~/.config/loop/cli.toml` profiles ([cli.md](cli.md#profiles)).

## Check the install

```sh
loop --version
loop serve &          # unless systemd or Docker runs it
loop health           # ok (loop <version>)
curl -s localhost:7170/health
```

`loop health` exits 0 when the server answers. Exit codes are in
[cli.md](cli.md). Next: [getting-started.md](getting-started.md).
