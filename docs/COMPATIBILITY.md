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
| xkbcli | 1.13.2 |
| grim | 1.5.0 |
| wl-clipboard | 2.3.0 |
| Python GI / Atspi | 2.62.1 |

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
  clipboard, pointer, keyboard, set_value, batched run, and AX ref actions in
  a real session.
- AX tree snapshots, diffs, refs, set_text, set_value, text waits, and element
  waits against zenity and a two-window GTK app.
- Long text: 30,000 and 60,000 character clipboard pastes, and four large
  pastes in one terminal, with exact byte equality.
- Fuzz (164 cases), GUI control, and smoke parity suites against the MCP.
- Write guards and the `--no-write-guards` override.
- Escape suite, default hide list, and opt-in `/srv`, `/root`, `/var/log`.
- Release binaries run from a clean temp prefix.
- `sandbox_restart` preserves grants across a flag change.
- Captured `sandbox_exec` stdout, stderr, exit codes, and timeouts.
- Configurable tmpfs grant size and approval timeout.
- Flatpak Blender 5.2.0 LTS launch, X11 fallback with `display: "x11"`,
  window-relative clicks, `import -window` screenshots, and `F3` operator
  search through the automatic xdotool path.
- X11 window metadata (`x11_id`, class, instance) and app matching by class or
  title when `app_id` is empty.
- No orphan processes after stop.

## Not verified

- Firefox, Chromium, Electron, and Flatpak apps other than Blender.
- Wayland-native Blender keyboard shortcuts. Use `display: "x11"`.
- A complete Blender modeling run.
- GPU mode and `/dev/dri`.
- Overlay on btrfs, xfs, encrypted, and network filesystems.
- A live grant whose host file is replaced or renamed outside the sandbox.
- x32 binaries. x32 is always killed.
- cgroup memory/PID limits.
- Multi-monitor and multi-seat.
- A second physical machine. CI is configured for Arch and Ubuntu.
- Controller crash fault injection during a live grant.
