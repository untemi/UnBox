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
| gtk4-layer-shell | 1.3.0 |
| libxkbcommon | 1.13.2 |
| AT-SPI | 2.62.1 |
| xkbcli | 1.13.2 |
| grim | 1.5.0 |
| wl-clipboard | 2.3.0 |

`unbox doctor` checks the binaries, versions, user namespace access, seccomp
filter generation, the 32-bit loader, and cgroup v2 controllers.

## Verified

- `start`, `stop`, `status`, `exec`, `windows`, `shot`, and `doctor`.
- Headless Sway with `foot`, window listing, and screenshots.
- Live `read`, `write`, and `tmpfs` grants, nested grants, and revoke.
- Approval dialog, deny reasons, per-path selection, batch approval, overlay
  layer placement, and no silent command apply.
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
- Flatpak app launch, X11 fallback with `display: "x11"`, window-relative
  clicks, and `import -window` screenshots.
- X11 window metadata (`x11_id`, class, instance) and app matching by class or
  title when `app_id` is empty.
- No orphan processes after stop.
- GPU mode on Intel Iris Xe: `/dev/dri` bind, `WLR_RENDERER=gles2`, Vulkan and
  EGL use the Intel Mesa driver, and a 320x240 EEVEE render completed.
- CPU fallback when `/dev/dri` is absent: `WLR_RENDERER=pixman` and llvmpipe.
- Batch `request_access` applies every checked path and applies only a selected
  subset. Each path is applied by its own child process. A missing selection
  file approves the whole batch; an invalid file fails closed.
- Pending requests expire on stop and on a new session, and a dialog that
  cannot start records `error` instead of `pending`.
- `request_access` has a flat input schema, so generated signatures show
  `path` and `paths` instead of `unknown`.

## Not verified

- Firefox, Electron, and Flatpak apps not exercised by the suite.
- Native-Wayland virtual-keyboard shortcuts in canvas apps. Use
  `display: "x11"`.
- The GTK checkbox click itself. The selection-file apply path is covered by
  live tests, but the human click is not synthesized.
- A complete canvas app workflow.
- Overlay on btrfs, xfs, encrypted, and network filesystems.
- A live grant whose host file is replaced or renamed outside the sandbox.
- x32 binaries. x32 is always killed.
- cgroup memory/PID limits.
- Multi-monitor and multi-seat.
- A second physical machine. CI is configured for Arch and Ubuntu.
- Controller crash fault injection during a live grant.
