# Release 1.0.0

UnBox 1.0.0 is the first release gate for the Rust implementation.

## Artifacts

Build the source release and the binary release with:

```sh
cargo build --release --workspace --locked
cd ..
tar --exclude=UnBox/target --exclude=UnBox/.git \
  --transform 's,^UnBox,UnBox-1.0.0,' \
  -czf UnBox-1.0.0-src.tar.gz UnBox
tar -czf UnBox-1.0.0-x86_64-linux.tar.gz \
  -C UnBox/target/release unbox unbox-approval
sha256sum UnBox-1.0.0-src.tar.gz UnBox-1.0.0-x86_64-linux.tar.gz
```

Release checksums:

```text
85af6110f0c44c1b4c85e1c8121bf93266db4d2cd64205895989c0615a0bae18  UnBox-1.0.0-src.tar.gz
a202b5203e1d5440457f7b1a4a5fea5a9af1d5ad31f055d376934a04de57f37b  UnBox-1.0.0-x86_64-linux.tar.gz
```

The binary archive contains:

- `unbox`
- `unbox-approval`

Install both in the same directory.

## Supported

- Headless Sway sandbox on Linux x86_64.
- `start`, `stop`, `status`, `exec`, `windows`, `shot`, `grant`, `doctor`,
  `mcp`.
- Static and live `read`, `write`, and `tmpfs` grants.
- User-only approval through `unbox-approval` or zenity.
- AX observation and refs through the Python AT-SPI sidecar.
- Rust virtual pointer and keyboard.
- Clipboard, file staging, copy-out from app namespaces, screenshots, regions,
  batching, and waits.
- Seccomp deny-list with `--allow-32bit` for i386 only.
- Default root hide list `/mnt`, `/media`, `/run/media`; opt-in
  `/srv`, `/root`, `/var/log`.
- MIT OR Apache-2.0.

## Unsupported or unverified

- same-UID approval isolation from an agent with a host shell.
- GPU mode beyond the code path; no GPU was tested.
- Flatpak, Firefox, Chromium, Electron, Blender.
- Multi-monitor, multi-seat, and aarch64.
- x32 binaries. x32 is always killed.
- Controller crash recovery during an active grant.
- A physical second machine or a second distribution outside CI.

## Upgrade from the Python implementation

See `MIGRATION.md`. The MCP surface is a superset of the 24-tool Python
surface, with seven added tools and compatibility aliases for the old state
keys. The Python repository remains the oracle and is archived for reference.
