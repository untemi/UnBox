# Home access

## Scope

The allowlist applies to `$HOME` only. The root and system paths stay as they are now: the host system mounted read-only, with normal system libraries and binaries available.

There is no deny list. A home path is available only if the user lists it in the start request. Everything else under `$HOME` is absent.

The start request comes from the user. It does not come from `sandbox_start` arguments. If the MCP tool accepts paths, the model can grant itself access.

## Modes

| Mode | Mount | Reads | Writes | Host changed | Survives stop | Memory |
|---|---|---|---|---|---|---|
| `read` | read-only bind | yes | `EROFS` | no | no | N/A |
| `write` | read-write bind | yes | real | yes | yes | Host disk |
| `tmpfs` | overlay, host lower, tmpfs upper | yes | sandbox-only | no | no | RAM |

`write` and `tmpfs` imply read.

A path that is not listed is absent. There is no fourth mode and no hidden default.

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

`$HOME` is a tmpfs. The grant mount points are created inside it. After the grants are mounted, `$HOME` is remounted read-only. A write outside a grant fails with `Read-only file system` instead of landing in a writable tmpfs.

## App data

The old fixed exceptions for fontconfig, fonts, Flatpak, and Steam are removed. A named profile may expand to explicit grants, but the profile is still a named start request. It is not a silent exception.

The session input and output directories stay outside the home allowlist. They are sandbox-owned exchange paths.

## Validation

Every grant is validated before the session starts.

- Expand `~` and resolve symlinks.
- Show the canonical path to the user.
- Reject empty paths, relative paths, `..`, and NUL.
- Reject a grant that contains the policy file or the session state.
- Reject a grant that contains the input or output directory.
- Reject a missing path. Do not create a host directory before the grant is active.
- Accept a file or a directory. A directory grant is recursive.
- State in the approval text that a directory grant includes hidden files such as `.env` and `.git/config`.

Overlapping grants use most-specific-wins. Mount the parent first, then the deeper grant. For example:

```sh
--write ~/Development/project
--read  ~/Development/project/vendor
```

The project is read-write, and `vendor` is read-only inside it. This is still an allowlist with modes, not a deny list.

## Runtime requests

The agent can request more access at any time while the session is running. The agent cannot approve the request.

1. The agent calls `request_access` with path, mode, and reason.
2. The MCP returns `approval_required` with a request id.
3. The user runs `unbox grant <id>` on the host or confirms a host dialog.
4. The broker updates the policy.
5. The running app sees the new path without a restart.

The request is single-use and expires. Requests are rate-limited. The reason is shown as untrusted model text.

## Approval text

The host prompt must show the canonical path, the mode, and the recursive scope.

For `read`:

> The agent can read this directory and everything under it.

For `tmpfs`:

> The agent can write here, but the host files are not changed and the changes disappear at stop.

For `write`:

> The agent can modify or delete the real files here. This persists after stop.

The `write` prompt is the strongest. It must not use a friendly project name in place of the real path.

## Broker

The live path uses a host-side FUSE broker.

```text
<base>/home-view                 FUSE mount owned by the controller
bwrap --bind <base>/home-view $HOME
```

The broker owns the policy and serves the home view. A grant update changes the policy, and the running app sees the new path.

The host runs the broker as the user. The sandbox does not get mount privileges and does not get `/dev/fuse`.

The broker:

- serves `read`, `write`, and `tmpfs` modes
- resolves each request with `openat2` and `RESOLVE_BENEATH`, or `cap-std` handles
- rejects `..`, symlink escapes, and paths outside the grant
- updates policy atomically
- logs requests and policy changes
- handles concurrent access without leaking file handles
- unmounts and marks the session degraded if it crashes
- never accepts an approval from the MCP

`fuser` is the library. `fusermount3` is the helper for non-root mounts. Do not use a raw `mount` call.

## Tests

### Start-time modes

- `read` writes fail with `Read-only file system`.
- `write` changes the host and survives stop.
- `tmpfs` changes disappear at stop and leave the host unchanged.
- a path that is not granted is absent.
- a write outside a grant fails.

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

### Runtime grants

- request while running
- user approval
- path appears without a restart
- read, write, and tmpfs modes work after approval
- denied request changes nothing
- expired request changes nothing
- revoked grant stops serving
- broker crash leaves host files unchanged
- model cannot approve

## Risks

- `write` can delete or modify real files. There is no undo.
- A recursive grant includes hidden files and secrets inside the directory.
- `tmpfs` uses memory. Large writes can exhaust it.
- FUSE adds latency and a daemon that must be secured.
- A user can approve a broad grant without reading the prompt.
- The home allowlist does not restrict `/etc`, `/var`, other users' homes, or the rest of the root.
- `fusermount3` and the FUSE kernel module are external code.

## Acceptance gate

The home access feature is complete when:

- all modes match the table above
- non-granted paths are absent
- writes outside grants fail
- runtime grants work without a restart
- the model cannot approve
- every path rule has a negative test
- the broker crash path is tested
- the documentation matches the behavior
