# Landscape Kit

Landscape Kit provides the `lkit` terminal console and CLI for installing and operating a [Landscape](https://github.com/ThisSeanZhang/landscape) instance. It covers first-time deployment, migrations, updates, version switching, repair, backups, network takeover, and service lifecycle management.

The workspace also includes `lflare`, a separate client for the Landscape Terrain L2 recovery channel. Use it when the normal IP path to a router is unavailable.

## Quick Start

`lkit` supports Linux only: Landscape relies on Linux kernel-exclusive eBPF capabilities, so non-Linux operating systems (such as macOS, FreeBSD, and Windows) are not supported. Linux releases are fully static musl binaries for `x86_64`, `aarch64`, `riscv64`, and `loongarch64`, named `lkit-<arch>` without a libc suffix. They run on glibc and musl hosts; Landscape services and optional software retain their own platform requirements. The installer needs `curl` or `wget`, plus `sudo` access:

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/landscape-router/landscape-kit/releases/latest/download/install.sh | sudo sh
```

Or:

```sh
wget -qO- https://github.com/landscape-router/landscape-kit/releases/latest/download/install.sh | sudo sh
```

Start the interactive management console from a terminal:

```sh
sudo lkit
```

The bare `lkit` command opens the Ratatui console. Automation should use an explicit subcommand and `--non-interactive`, for example:

```sh
sudo lkit --non-interactive check
sudo lkit --non-interactive self install
sudo lkit --non-interactive install --password-file /root/lkit-password
```

Deploying the daemon is required before installing Landscape. The console provides a
deployment action. CLI users run `self install` first. Flare defaults to public access.
Use `self install --flare-psk-file PATH` to require a shared key from first startup.
The password file must be root-owned with mode `0400` or `0600`.

To use a specific Landscape repository after deploying the daemon:

```sh
sudo lkit install --repository https://l1s3.whileaway.dev/landscape/
```

The interface follows the system locale and supports English and simplified Chinese. Override it with `--lang en`, `--lang zh`, or `LKIT_LANG`.

The installer verifies release assets against `SHA256SUMS` and atomically installs `lkit` at `/usr/local/bin/lkit`. See the [release and installation specification](docs/release/lkit.md) for supported targets, upgrade behavior, and security details.

## Common Commands

Use the command-specific documentation for all options, confirmation rules, and failure recovery.

| Area | Commands |
| --- | --- |
| Inspect and install | [`check`](docs/check.md), [`install`](docs/commands/install.md), [`migrate`](docs/commands/migrate.md) |
| Accounts | [`auth reset-password`](docs/commands/auth.md) |
| Versions and repair | [`update`](docs/commands/update.md), [`switch`](docs/commands/switch.md), [`repair`](docs/commands/repair.md), [`reinit`](docs/commands/reinit.md) |
| Backups and state | [`backup`](docs/commands/backup.md), [`restore`](docs/commands/restore.md), [`reconcile`](docs/commands/reconcile.md) |
| Network and host setup | [`network`](docs/commands/network.md), [`set-mirror`](docs/commands/mirror.md), [`software`](docs/commands/software.md) |
| Removal and lkit service | [`uninstall`](docs/commands/uninstall.md), [`self`](docs/commands/self.md) |

## Terrain Recovery Channel

Terrain is an encrypted Layer 2 recovery path between a host and a Landscape router. The `lkit` daemon hosts the router endpoint. Use `lkit flare setup` on the router to inspect its device fingerprint and discovery settings.

`lflare` lists devices on the selected interface. Confirm the router fingerprint and select a port to forward. Flare does not ask for account credentials. In public mode, anyone on a listening Layer 2 segment can reach the allowed ports. Restrict interfaces or set a PSK on shared networks. SSH and web services handle their own logins.

```sh
lflare discover --dev eth0 --json
lflare cli --target "$FINGERPRINT" --dev eth0 --forward 2222:22
```

Linux clients use fully static musl builds on the four supported architectures. Windows clients require Npcap. Read the [Terrain documentation](docs/flare/README.md) for protocol details, configuration, and end-to-end scenarios.

## Workspace

| Crate | Role |
| --- | --- |
| `lkit-cli` | The `lkit` binary: console, commands, workflows, and daemon |
| `landscape-flare` | The `lflare` Terrain recovery client |
| `landscape-terrain-proto` | Terrain L2 protocol and transport library |
| `crates/lkit-hostnet` | Host network adaptation and rollback library |
| `crates/lkit-publish` | `lkit-publish`, the release repository publisher |
| `crates/lkit-repository` | Repository protocol types shared by the CLI and publisher |
| `crates/lkit-test-fixture` | Isolated fixture binaries used by tests; not a runtime dependency |

## Building and Testing

With `just` installed, run `just build` to compile `lkit` and `lflare` for the host using Cargo’s release profile. The binaries are in `target/release/` by default. Run `just` to list all commands.

Run `just push root@192.0.2.10` to install the existing release build at `/usr/local/bin/lkit` on a test host. The SSH user needs write access to that directory.

Build the Linux distribution binaries (defaults to the host architecture, musl static linking):

```sh
python3 -m pip install --user ziglang==0.16.0
cargo install --locked cargo-zigbuild --version 0.23.4
bash scripts/build-musl-static.sh
```

Artifacts are `dist/lkit-<arch>` and `dist/lflare-linux-<arch>`, with `dist/SHA256SUMS`.
See the [release guide](docs/release/lkit.md) for cross-compilation targets.
For development only, `cargo build --locked --workspace` uses the host toolchain.

For a focused local check, run formatting, Clippy, and the unit tests for the module you changed:

```sh
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test -p lkit-cli --features test-support --bin lkit <module-filter>
```

The test suite is layered. Docker, systemd, QEMU, publishing, and Terrain scenarios have dedicated environments and CI workflows; see the [testing guide](docs/testing/README.md) before running them locally.

## Documentation and Contributing

- [Documentation index](docs/README.md)
- [Release and installation](docs/release/lkit.md)
- [Testing guide](docs/testing/README.md)
- [Contributing guide](CONTRIBUTING.md) · [中文贡献指南](CONTRIBUTING.zh.md)

Issues are optional. For code changes, follow the repository contribution and testing workflow described in the contributing guide.
