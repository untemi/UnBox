# Home access

## Scope

The allowlist applies to `$HOME` only. The root and system paths stay as they are now: the host system mounted read-only, with normal system libraries and binaries available.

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

## Start request

The start request is a CLI command or a TOML file.

```sh
unbox start \
  --read  ~/Development/project-a \
  --write ~/Development/project-b \
  --tmpfs ~/Development/project-c
```

```toml
[home]
read  = ["~/Development/project-a"]
write = ["~/Development/project-b"]
tmpfs = ["~/Development/project-c"]
```

Inside the sandbox:

- `project-a` is visible and read-only.
- `project-b` is visible and writable. Changes hit the real files and persist.
- `project-c` is visible and writable. Changes, deletes, and new files appear in the sandbox only. The real directory is untouched, and everything is gone at stop.
- Every other path under `$HOME` is absent.

## Aliases and files

A grant can target a directory or a single file.

```sh
unbox start --read ~/Documents/spec.md --read ~/Development/project
```

A grant can also use a sandbox alias:

```text
~/Development/project-a  ->  /work/project-a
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

The current skeleton gets this wrong. `can_write` checks for any writable grant before the deeper read grant. Phase 1 fixes it.

## Runtime grants

The agent can request more access at any time while the session is running. The agent cannot approve the request.

1. The agent calls `request_access` with path, mode, and reason.
2. The MCP returns `approval_required` with a request id.
3. The user approves through a host GUI dialog or a code the model never sees.
4. The host controller validates the request and applies a kernel bind mount.
5. The running app sees the new path without a restart.

The request is single-use and expires. Requests are rate-limited. The reason is shown as untrusted model text.

`unbox grant <id>` alone is not out of band if the model has a host shell. Use the host GUI or a confirmation code for stronger approval.

## Approval text

The host prompt must show the canonical path, the mode, the alias, and the recursive scope.

For `read`:

> The agent can read this directory and everything under it.

For `tmpfs`:

> The agent can write here, but the host files are not changed and the changes disappear at stop.

For `write`:

> The agent can modify or delete the real files here. This persists after stop.

The `write` prompt is the strongest. It must not use a friendly project name in place of the real path.

## Live mount design

No FUSE. No broker daemon.

- Pin the user and mount namespace descriptors at session start.
- Join the user namespace that owns the mount namespace, then join the mount namespace.
- Run `setns` and `mount` in one process with no `exec`.
- Open the source with `openat2`.
- Attach with `open_tree` and `move_mount`.
- For `read`, attach at a hidden staging path, remount read-only, then move it to the target.
- For `write`, attach read-write.
- For `tmpfs`, mount a tmpfs at a staging path, create upper and work directories, mount an overlay, then move it.
- The sandbox does not get mount privileges.
- The mount code is not reachable from an MCP tool.

`rustix` 1.1.6 has safe wrappers for `open_tree`, `move_mount`, `mount`, `mount_bind`, `mount_remount`, `openat2`, and `setns` under the names `move_into_link_name_space` and `move_into_thread_name_spaces`. It does not expose `mount_setattr`, so use the staging plus remount path.

A live `tmpfs` grant is not complete until the overlay mount is proven on the target kernel. Test the read-only and write bind paths first.

## Tests

### Start-time modes

- `read` writes fail with `Read-only file system`.
- `write` changes the host and survives stop.
- `tmpfs` changes disappear at stop and leave the host unchanged.
- a path that is not granted is absent.
- the scratch home is writable and discarded.
- `--strict-home` fails non-granted writes.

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
- user approval
- path appears without a restart
- read, write, and tmpfs modes work after approval
- denied request changes nothing
- expired request changes nothing
- revoked grant stops serving
- open file and rename behavior are defined and tested
- inotify watchers and git still work
- the model cannot approve

## Risks

- `write` can delete or modify real files. There is no undo.
- A recursive grant includes hidden files and secrets inside the directory.
- `tmpfs` uses memory. Large writes can exhaust it.
- A user can approve a broad grant without reading the prompt.
- The home allowlist does not restrict `/etc`, `/var`, other users' homes, or the rest of the root until the minimal root phase.
- The live mount code is privileged host code and must be small and reviewed.
- Editing the host lower layer while a tmpfs overlay is mounted is undefined behavior.

## Acceptance gate

The home access feature is complete when:

- all modes match the table above
- non-granted host paths are absent
- the scratch home behaves as documented
- runtime grants work without a restart and without FUSE
- the model cannot approve
- every path rule has a negative test
- the policy and the real sandbox agree in differential tests
- write guards are tested
- the live mount path is tested with open files, renames, inotify, and git
- the documentation matches the behavior
