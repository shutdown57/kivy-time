# Installing kivy-time

One binary, `kivy-time`, is both the server (`kivy-time serve`) and the client. Pick
one of the ways below, then [check the install](#check-the-install).

## Release binaries

Each `v<version>` tag publishes a GitHub release for
[shutdown57/kivy-time](https://github.com/shutdown57/kivy-time/releases). It is
built by `dist` (`dist-workspace.toml`) and contains:

| Target | Notes |
|---|---|
| `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | glibc |
| `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` | static |

Every archive comes with a `sha256` checksum, a CycloneDX SBOM and a GitHub
build attestation. The binaries are built with `cargo auditable` and the
`mimalloc` allocator. Unpack the archive and put `kivy-time` on your `PATH`.

## From source

Needs Rust 1.95 or newer (`rust-toolchain.toml` pins stable):

```sh
cargo install --locked --path crates/kivy-time-cli
cargo install --locked --path crates/kivy-time-cli --features mimalloc   # 4–10% faster (docs/benchmarks.md)
```

Optional feature `io-uring`: WAL writes through io_uring
(`storage.io_uring`). It shows no gain in the benchmarks.

## Arch Linux

`packaging/arch/PKGBUILD` follows the Arch Rust package guidelines. It builds
a release tag, runs the test suite in `check()`, and installs:

```sh
cd packaging/arch && makepkg -si
```

The package replaces and conflicts with `loop`, the project's old name, so
installing it removes an installed `loop` package.

## Debian, Ubuntu, Fedora (.deb, .rpm)

`packaging/nfpm.yaml` builds both formats from a release build with
[nfpm](https://nfpm.goreleaser.com/):

```sh
cargo build --release -p kivy-time-cli
target/release/kivy-time man --dir target/man
for s in bash zsh fish; do target/release/kivy-time completions $s > target/kivy-time.$s; done
VERSION=0.1.0 ARCH=amd64 nfpm pkg -f packaging/nfpm.yaml -p deb -t target/   # or -p rpm
```

Both packages replace and conflict with `loop`, the project's old name
(`Replaces`/`Conflicts` in the .deb, `Obsoletes`/`Conflicts` in the .rpm).

## What the packages install

| Path | Arch | .deb / .rpm |
|---|---|---|
| binary | `/usr/bin/kivy-time` | `/usr/bin/kivy-time` |
| system unit | `/usr/lib/systemd/system/kivy-time.service` | same |
| user unit | `/usr/lib/systemd/user/kivy-time.service` | same |
| man pages (one per command) | `/usr/share/man/man1/` | same |
| bash completion | `/usr/share/bash-completion/completions/kivy-time` | same |
| zsh completion | `/usr/share/zsh/site-functions/_kivy-time` | `/usr/share/zsh/vendor-completions/_kivy-time` |
| fish completion | `/usr/share/fish/vendor_completions.d/kivy-time.fish` | same |
| config | `/etc/kivy-time/kivy-time.toml` (empty, kept on upgrade) | `/etc/kivy-time/` (directory) |
| licenses | `/usr/share/licenses/kivy-time/` | `/usr/share/doc/kivy-time/` |

Without a package, `kivy-time man --dir DIR` writes the man pages and
`kivy-time completions <bash|zsh|fish|elvish|powershell>` prints a completion
script.

## systemd

| Unit | Runs as | Data | Socket |
|---|---|---|---|
| `kivy-time.service` (system) | `DynamicUser`, no capabilities | `/var/lib/kivy-time` | `/run/kivy-time/kivy-time.sock` |
| `kivy-time.service` (user, from `kivy-time-user.service`) | you | `~/.local/state/kivy-time` | `$XDG_RUNTIME_DIR/kivy-time/kivy-time.sock` |

```sh
sudo systemctl enable --now kivy-time            # system
systemctl --user enable --now kivy-time          # user
```

Both are `Type=notify`: `start` returns once every shard has recovered and the
listeners are up. `reload` sends SIGHUP (log filter, tokens). Hardening, the
io_uring syscall filter and the `systemd-analyze security` score are in
[operations.md](operations.md#systemd).

## Docker

```sh
docker run -d --name kivy-time -v kivy-time-data:/data ghcr.io/shutdown57/kivy-time
docker exec kivy-time kivy-time set hello +1m --int 1
```

The image is a static musl build running as non-root (uid 65532), in two
variants with the same binary:

| Tags | Base | Use |
|---|---|---|
| `latest`, `X.Y.Z`, `X.Y` | `distroless/static` | The default: no shell, smallest attack surface |
| `alpine`, `X.Y.Z-alpine`, `X.Y-alpine` | Alpine | A shell and `apk`, for [hooks](events.md) that run scripts and for debugging |
| `edge`, `edge-alpine` | As above | The latest `main`, not released: for trying changes, not for data you need |

`X.Y.Z` never changes once published. `latest`, `alpine` and `X.Y` move to each
new release, and also get a rebuild of the current one when its base image has a
fixable high or critical vulnerability (checked weekly). So `X.Y` picks up
security fixes when you pull; to choose every change yourself, pin `X.Y.Z` or a
digest (`ghcr.io/shutdown57/kivy-time@sha256:…`).

Both are multi-arch (amd64, arm64), carry SBOM and provenance attestations,
and pass a smoke test and a Trivy scan before they are tagged. Data and the
socket live in the `/data` volume; the volume works with either variant. A
mounted `/etc/kivy-time/kivy-time.toml` is read.

To publish the HTTP port, the server must listen on `0.0.0.0` inside the
container, and kivy-time refuses a non-loopback listener without at least one
token in the config:

```sh
kivy-time token create --name admin --scopes admin > token.txt   # line 1 is the token; the rest goes in the config
tail -n +3 token.txt > kivy-time.toml
docker run -d -v kivy-time-data:/data -v ./kivy-time.toml:/etc/kivy-time/kivy-time.toml:ro \
  -e KIVY_TIME_HTTP_LISTEN=0.0.0.0:7170 -p 127.0.0.1:7170:7170 ghcr.io/shutdown57/kivy-time
```

`packaging/compose/` runs kivy-time with Prometheus and Grafana:

```sh
cd packaging/compose
kivy-time token create --name admin --scopes admin     # keep the printed token
cp kivy-time.toml.example kivy-time.toml                    # paste the [[auth.tokens]] lines into it
docker compose up -d
```

The HTTP API is then on `127.0.0.1:7170`, RESP on `:6380`, Prometheus on
`:9090` and Grafana on `:3000` (dashboard "kivy-time"). See
[operations.md](operations.md#docker).

## Configuration files

The server reads, lowest priority first:

1. `/etc/kivy-time/kivy-time.toml`
2. `$XDG_CONFIG_HOME/kivy-time/kivy-time.toml` (default `~/.config/kivy-time/kivy-time.toml`)
3. `--config FILE`
4. `KIVY_TIME_<SECTION>_<KEY>` environment variables
5. `--set section.key=value`

Every setting has a default, so no file is needed to start.
`kivy-time config print-default > kivy-time.toml` gives a complete file to edit, and
`kivy-time config check kivy-time.toml` validates it. See [config.md](config.md).

Client defaults (output format, socket, token file) go in
`~/.config/kivy-time/cli.toml` profiles ([cli.md](cli.md#profiles)).

## Check the install

```sh
kivy-time --version
kivy-time serve &          # unless systemd or Docker runs it
kivy-time health           # ok (kivy-time <version>)
curl -s localhost:7170/health
```

`kivy-time health` exits 0 when the server answers. Exit codes are in
[cli.md](cli.md). Next: [getting-started.md](getting-started.md).
