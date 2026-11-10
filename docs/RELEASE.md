# Release 1.1.0

UnBox 1.1.0 is the 1.0.0 release gate plus the runtime and grant
improvements reported by the first computer-use run.

## Artifacts

Build the source release and the binary release with:

```sh
cargo build --release --workspace --locked
cd ..
tar --exclude=UnBox/target --exclude=UnBox/.git \
  --transform 's,^UnBox,UnBox-1.1.0,' \
  -czf UnBox-1.1.0-src.tar.gz UnBox
tar -czf UnBox-1.1.0-x86_64-linux.tar.gz \
  -C UnBox/target/release unbox unbox-approval
sha256sum UnBox-1.1.0-src.tar.gz UnBox-1.1.0-x86_64-linux.tar.gz
```

Checksums are published next to the artifacts in `SHA256SUMS`.

The binary archive contains:

- `unbox`
- `unbox-approval`

Install both in the same directory.

## Changes since 1.0.0

- `sandbox_restart` preserves approved grants while changing flags.
- `sandbox_exec capture: true` returns stdout, stderr, exit code, and timeout.
- Tmpfs grants default to 4096 MiB and accept `tmpfs_size_mb`.
- Approval dialogs default to 300 seconds and accept `timeout_seconds`.
- App launch waits up to 120 seconds and checks for a late window.
- `sandbox_status` exposes a 32-bit seccomp hint.
- Shell commands passed to `sandbox_exec` and `unbox exec` keep shell syntax.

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
