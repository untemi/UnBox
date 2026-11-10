# Compatibility

## Host

Tested on Arch Linux with:

| Component | Version |
|---|---|
| Kernel | 7.2.14-arch1-1 |
| Rust | 1.99.1 |
| Sway | 1.12 |
| bubblewrap | 0.13.1 |
| D-Bus | 1.16.2 |
| GTK4 | 4.24.1 |
| libxkbcommon | 1.13.2 |
| AT-SPI | 2.62.1 |
| wtype | 0.4 |
| grim | 1.5.0 |
| wl-clipboard | 2.3.0 |

`unbox doctor` checks the binaries, versions, user namespace access, seccomp
filter generation, the 32-bit loader, and cgroup v2 controllers.

## Verified

- `start`, `stop`, `status`, `exec`, `windows`, `shot`, and `doctor`.
- Headless Sway with `foot`, window listing, and screenshots.
- Live `read`, `write`, and `tmpfs` grants, nested grants, and revoke.
- Approval dialog, deny reasons, and no silent command apply.
- Default seccomp: 32-bit probe killed with SIGSYS; `ptrace` denied.
- `--allow-32bit`: 32-bit probe runs; 32-bit `ptrace` returns EPERM; x32 stays
  killed.
- MCP lifecycle, app launch, windows, wait, observe, screenshot, files,
  clipboard, pointer, and keyboard tools in a real session.
- No orphan processes after stop.

## Not verified

- Firefox, Chromium, Electron, Blender, and Flatpak.
- GPU mode and `/dev/dri`.
- Overlay on btrfs, xfs, encrypted, and network filesystems.
- Inotify, git, rename, and delete behavior on live grants.
- A live grant whose host file is replaced or renamed.
- x32 binaries.
- cgroup memory/PID limits.
- Multi-monitor and multi-seat.
- A clean machine install and a second distribution.
