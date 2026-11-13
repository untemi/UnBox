# Home access

## Scope

The allowlist applies to `$HOME` only. The root and system paths stay as they are now: the host system mounted read-only, with normal system libraries and binaries available.

The default root hides `/mnt`, `/media`, and `/run/media`, because those expose removable media. A larger hide list is opt-in.

There is no deny list. A home path is available only if the user lists it in the start request. Everything else under `$HOME` is absent.

The start request comes from the user. It does not come from `sandbox_start` arguments. If the MCP tool accepts paths, the model can grant itself access.

## Scratch home

`$HOME` is an empty writable tmpfs. It exists so apps can write config, cache, and runtime files.

- Host data is absent by default.
- Writes to the scratch are discarded at stop.
- “Deny” means host data is denied, not that apps cannot write at all.
- `--strict-home` mounts the scratch read-only for users who want `EROFS` on every non-granted write. Apps may break under that mode.

The session input and output directories stay outside the home allowlist. They are sandbox-owned exchange paths.

## Modes

| Mode | Mount | Reads | Writes | Host changed | Survives stop | Memory |
|---|---|---|---|---|---|---|
| `read` | read-only bind | yes | `EROFS` | no | no | N/A |
| `tmpfs` | kernel overlay, host lower, tmpfs upper | yes | sandbox-only | no | no | RAM |
| `write` | read-write bind | yes | real | yes | yes | Host disk |

`write` and `tmpfs` imply read.

A path that is not listed is absent. There is no fourth mode and no hidden default.

`tmpfs` is the user-facing name. The mount is an overlay with a RAM upper layer. Editing the host lower layer while the overlay is mounted has undefined behavior.

## Choosing a mode

Pick the mode for what the app will do, not for what the directory is called.

- `read` only for data the app never writes: installed app files, shared
  runtimes, and runtime distributions.
- `tmpfs` for anything that may write: app-managed databases, caches, logs,
  runtimes that rewrite a marker or cache, and a writable prefix for a test.
  Existing files stay visible and writes are ephemeral.
- `write` only when the user wants changes to persist: saves, profiles, mods,
  or a prefix they want to keep.

If it is unclear whether a path is written, choose `tmpfs`, not `read`. A
`read` grant fails on the first write with `EROFS`. A writable overlay is
cheaper than a failed launch and a second approval round.

Typical modes by role:

| Part | Typical mode |
|---|---|
| App or install directory | `read`, or `tmpfs` if it writes beside the executable |
| App-managed database | `tmpfs` |
| Cache and logs | `tmpfs` |
| Runtime distribution | `read` |
| Runtime that rewrites a marker or cache | `tmpfs` |
| Writable prefix or state directory | `tmpfs` for a test, `write` to keep it |
| Saves or user data | `write` |

A Wine or Proton game stack is one example: game files and the runtime are
`read`, launcher data and a test prefix are `tmpfs`, and saves are `write`.

A path can have only one grant. A second request for the same path with a
different mode returns `grant already exists`. There is no in-place mode
upgrade. To change a mode, stop the sandbox, start a new session, and request
the corrected set. Plan the modes before the first request.

The sandbox `/tmp` is a separate 512 MiB tmpfs, not part of a grant. Do not copy
a large runner or runtime there. Request the runtime path as `tmpfs` instead.

## Start request

The start request is a CLI command or a TOML file.

```sh
unbox start \
  --grant ~/Development/project-a:read \
  --grant ~/Development/project-b:write \
  --grant ~/Development/project-c:tmpfs
```

```toml
[[grant]]
path = "~/Development/project-a"
mode = "read"

[[grant]]
path = "~/Development/project-b"
mode = "write"

[[grant]]
path = "~/Development/project-c"
mode = "tmpfs"
```

Inside the sandbox:

- `project-a` is visible and read-only.
- `project-b` is visible and writable. Changes hit the real files and persist.
- `project-c` is visible and writable. Changes, deletes, and new files appear in the sandbox only. The real directory is untouched, and everything is gone at stop.
- Every other path under `$HOME` is absent.

## Aliases and files

A grant can target a directory or a single file.

```sh
unbox start --grant ~/Documents/spec.md:read --grant ~/Development/project:read
```

A grant can also use a sandbox alias:

```toml
[[grant]]
path = "~/Development/project-a"
mode = "read"
alias = "/work/project-a"
```

The alias is a mount point inside the scratch home. The policy file records both paths.

## Write guards

A write grant can plant code that runs later. These paths are mounted read-only inside a `write` grant by default:

- `.git/hooks`
- `.git/config`
- `.envrc`
- `.vscode`
- `.idea`

The user can override the guards per grant. This is a write-mode safety default, not a general deny list.

The approval text says that a directory grant is recursive and includes hidden files such as `.env` and `.git/config`.

## Validation

Every grant is validated before the session starts.

- Expand `~` and resolve symlinks.
- Show the canonical path to the user.
- Reject empty paths, relative paths, `..`, and NUL.
- Reject a grant that contains the policy file or the session state.
- Reject a grant that contains the input or output directory.
- Reject a missing path. Do not create a host directory before the grant is active.
- Accept a file or a directory. A directory grant is recursive.
- Use `openat2` with `RESOLVE_BENEATH` and `RESOLVE_NO_MAGICLINKS` for the final check.
- Do not use `Path::starts_with` for access decisions.

## Overlaps

Overlaps use most-specific-wins.

```sh
--write ~/Development/project
--read  ~/Development/project/vendor
```

The project is read-write. `vendor` is read-only inside it. The policy crate returns the decision and the mount plan follows the same order.

The policy implements this and the tests cover both directions: write over read and read over write.

## Runtime grants

The agent can request more access at any time while the session is running. The agent cannot approve the request.

Grants belong to one session. `sandbox_restart` reuses the grants already approved in that session while changing flags such as `allow_32bit`, `gpu`, or `net`. `sandbox_stop` clears them; a later start begins with no host access.

**Only the user can approve. The agent must never approve.**

1. The agent calls `request_access` with one path, or a `paths` batch of up to
   16 entries. Each entry has its own mode, reason, guards, and tmpfs size.
2. The MCP records the pending requests and spawns one grant helper. The helper
   opens one Approve/Deny dialog for the whole batch on the user's desktop. The
   dialog is a Wayland layer-shell surface on the overlay layer, so normal
   windows cannot cover it.
3. The dialog lists every path with a checkbox. The user unchecks paths they do
   not want, then clicks Allow selected, or clicks Deny for the whole batch.
4. On approval, the helper applies only the checked grants to the running
   session. Each path is applied by a fresh child process. Applying a grant
   joins the sandbox mount namespace, which has its own `/tmp`, so one process
   cannot safely apply several paths or write the result file afterwards. The
   parent stays on the host and reports the outcome.
5. The MCP marks checked requests `approved` or `error`, and unchecked
   requests `denied` with `status_reason: "not selected by user"`. The app sees
   successful paths without a restart. `appliedCount`, `skippedCount`,
   `failedCount`, and `allApplied` describe a partial result. On Deny, nothing
   is mounted. The deny flow accepts an optional reason, and the reason is
   shown to the agent.
6. The `grants` tool lists the active grants and the request history.

`unbox grant add` and the hidden helper use the same dialog. There is no
non-interactive CLI or helper apply path. A command can open the dialog, but it
cannot approve the request.

Only one approval dialog can be open at a time. Pending requests are capped at
16. A batch is shown in one scrollable dialog. If the dialog cannot start, the
requests are recorded as `error` with the failure in `status_reason`, not left
pending, and the MCP sends a desktop notification. Report the error and stop;
do not retry the same dialog in a loop.

The CLI remains available for a manual grant. It also opens the dialog:

```sh
unbox grant add PATH --mode MODE
```

Pending requests are capped at 16. The reason is shown as untrusted model text.
A request moves to `approved` when a matching grant is added, to `error` with a
`status_reason` when the dialog or application fails, and to `revoked` when that
grant is removed. A request that the user ignores stays `pending` until the
dialog times out (`expired`) or the sandbox stops or a new session starts
(`expired`). A successful approval clears a stale `status_reason` instead of
leaving the old failure attached to the new decision.

`grants` returns active grants for the running session, pending requests, the
last 20 request records, and a status summary. `sandbox_restart` keeps active
grants. `sandbox_stop` or a new start clears them. Request history persists
across sessions and each record includes its `session_id` and any
`status_reason`, so a stale session is not confused with an active one.

A live grant may be added under an existing grant; the deeper mount wins. Adding
a parent grant over an existing nested grant is rejected, because it would
shadow the nested decision. Revoke the nested grant first if the parent mode is
the one you want.

There are no approval tiers, TTLs, or rate-limit machinery in v1.

`unbox grant add` alone is not out of band if the model has a host shell. If the harness gives the model a host shell as the user, no grant system matters.

## Approval text

The GUI dialog must show the canonical path, the mode, the recursive scope, and
the reason as untrusted text. Each batch row has an Approve checkbox, checked by
default. The primary button approves the selected set; Deny remains available
and is the default focus. The left border of each row is colored by severity:
green for read, yellow for tmpfs, red for write. The dialog is the approval. It runs as a layer-shell overlay, so
it stays above normal windows. `unbox grant add` shows the same text for a
manual grant, but the command opens the same dialog.

For `read`:

> The agent can read this directory and everything under it.

For `tmpfs`:

> The agent can write here, but the host files are not changed and the changes disappear at stop.

For `write`:

> The agent can modify or delete the real files here. This persists after stop.

The `write` text is the strongest. It must not use a friendly project name in
place of the real path.

## Live mount design

No FUSE. No broker daemon. No stage inside the sandbox.

- Record the sandbox child pid and start time at session start.
- Open `/proc/<sandbox-pid>/ns/mnt` at grant time and verify the start time.
- Get the owning user namespace with `NS_GET_USERNS`.
- Join the owning user namespace.
- Unshare a private mount namespace with private propagation.
- Compose the grant in the private namespace:
  - `read`: bind, then remount with `MS_RDONLY | MS_NOSUID | MS_NODEV`.
  - `write`: bind, then remount with `MS_NOSUID | MS_NODEV`.
  - `tmpfs`: mount a size-capped tmpfs, create upper and work directories,
    mount the overlay with `userxattr`.
- Add write guards as read-only bind mounts before cloning.
- The MCP calls the same grant path only after the user clicks Approve.
- Clone the finished tree with `open_tree`.
- Join the sandbox mount namespace, create the mountpoint, and attach the clone
  with `move_mount`.
- For revoke, join the user and mount namespaces and lazy unmount the target.
  Already-open files stay readable; the sandbox path underneath becomes visible
  again.
- The sandbox does not get mount privileges.
- The mount code is not reachable from an MCP tool.
- Hold `session.lock` across the state read, the mount helper, and the state
  write.

`rustix` 1.1.6 has safe wrappers for `mount`, `mount_bind`, `mount_remount`,
`mount_change`, `unmount`, and `flock`. It does not expose `open_tree`,
`move_mount`, or `mount_setattr`, and it marks `unshare` unsafe. `nix` provides
safe `setns` and `unshare`. The three missing syscall wrappers live in the
reviewed `unbox-sys` crate.

The primary dialog is `unbox-approval`, a separate GTK4 binary. The helper
spawns it with `NO_AT_BRIDGE=1`, `GTK_A11Y=none`, and `GDK_BACKEND=wayland`.
If the sibling binary is missing, the helper falls back to `/usr/bin/zenity`
with the same environment. Those settings close the `PATH` and AT-SPI paths,
not the same-UID input path. See the same-UID section in `SAFETY.md`: an agent
with a host shell can still use `wtype`, a fake display, or a custom mount
helper.

`/proc/<bwrap-pid>/ns/mnt` is the monitor's host namespace, not the sandbox.
`/proc/<child-pid>/ns/mnt` is the sandbox; `NS_GET_USERNS` on it returns the
setup user namespace. `/proc/<child-pid>/ns/user` is the inner namespace and is
not the owner.

The live `read`, `write`, and `tmpfs` paths were verified on Arch with
bubblewrap 0.13.1. Overlay on other filesystems is still untested.

## Tests

### Start-time modes

- `read` writes fail with `Read-only file system`.
- `write` changes the host and survives stop.
- `tmpfs` changes disappear at stop and leave the host unchanged.
- a path that is not granted is absent.
- the scratch home is writable and discarded.
- `--strict-home` fails non-granted writes.
- `/mnt`, `/media`, and `/run/media` are hidden by default.
- the larger hide list is opt-in.

### Path validation

- relative path rejected
- `..` rejected
- symlink escape rejected
- policy file inside a grant rejected
- state file inside a grant rejected
- input and output directories inside a grant rejected
- missing path rejected
- overlapping grants follow most-specific-wins
- recursive grant includes hidden files
- file grant works

### Write guards

- `.git/hooks` is read-only inside a write grant
- `.git/config` is read-only inside a write grant
- `.envrc` is read-only inside a write grant
- `.vscode` and `.idea` are read-only inside a write grant
- the override restores write access

### Live grants

- request while running
- pending requests are capped at sixteen
- a pending request changes nothing
- the user runs `unbox grant add`
- path appears without a restart
- read, write, and tmpfs modes work after approval
- revoked grant stops serving
- an already-open file stays readable after revoke
- open file and rename behavior are defined and tested
- inotify watchers and git still work
- host mount table is not polluted
- nested user namespaces remain allowed
- the model cannot approve

## Risks

- `write` can delete or modify real files. There is no undo.
- A recursive grant includes hidden files and secrets inside the directory.
- `tmpfs` uses memory. Large writes can exhaust it.
- A user can grant a broad path without reading the confirmation.
- `/etc` remains readable by design. `/mnt`, `/media`, and `/run/media` are hidden by default; the rest of the root is not hidden until the opt-in minimal root phase.
- The live mount code is privileged host code and must be small and reviewed.
- Editing the host lower layer while a tmpfs overlay is mounted is undefined behavior.

## Acceptance gate

The home access feature is complete when:

- all modes match the table above
- non-granted host paths are absent
- the scratch home behaves as documented
- runtime grants work without a restart, without FUSE, and without a stage inside the sandbox
- the model cannot approve
- requests are notification-only and capped
- every path rule has a negative test
- the policy and the real sandbox agree in differential tests
- write guards are tested
- the live mount path is tested with open files, renames, inotify, and git
- the documentation matches the behavior
