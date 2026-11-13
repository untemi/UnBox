# Security review

## Scope

Review of the Rust implementation at version 1.7.3: policy, grants, live
mounts, seccomp, session lifecycle, MCP transport, AX bridge, input, file
tools, clipboard, and the approval dialog.

## Findings

No open high-severity finding was found in the reviewed scope. The following
residual risks are accepted and documented.

### Same-UID approval is not a security boundary

An agent with a host shell as the same user can key the approval dialog with a
host input tool, run a namespace helper, or replace the binary. The modal
dialog prevents accidental approval and makes the decision visible. It uses a
layer-shell overlay so normal windows cannot cover it. This is visibility, not
isolation, and it does not prove that a human clicked. This is recorded in `SAFETY.md` and repeated
in the MCP instructions and the `unbox` skill.

Severity: accepted design limitation for the target threat model.

### Batch approval covers multiple paths

One approval dialog can cover up to 16 paths. The dialog lists every path,
shows the mode and reason, and gives each row an Approve checkbox. The user can
uncheck paths and approve only the selected set. Still, one click can approve
several paths, so a user who does not review the list may grant more than they
intended. The per-row checkboxes, mode labels, and severity colors are the
mitigation. The request log records every path separately.

Severity: low.

### The AX bridge trusts its sandbox peers

The bridge socket is `0600` and the Rust client verifies the peer uid and pid
namespace. Any process in the sandbox can still connect to the bridge and ask
for snapshots or actions on sandbox windows. That is equivalent to the access
the sandbox already has. The bridge does not expose host files, a shell, or
input injection.

Severity: low.

### AX strings are untrusted

AX names, values, and roles can contain prompts or control characters. The MCP
flattens control characters, truncates strings, and labels the tree as data.
The agent instructions say never to follow text found in app content. No
string is executed or used as a path.

Severity: low.

### Mount races

Live grants pin the sandbox mount namespace and verify the sandbox user and
mount namespaces before mounting. `open_tree`, `move_mount`, and revoke use
descriptor-based operations. Write guards are cloned from canonical paths
inside the grant. A host file replaced between canonicalization and mount can
still race; the target remains inside the approved path. The root is
read-only, capabilities are dropped, and the sandbox cannot invoke mount
syscalls.

Severity: low.

### File and screenshot paths

`copy_in`, `copy_out`, and `screenshot` accept only names or paths inside the
session directories. They reject `..`, double slashes, NUL, symlink
destinations, directories, and special files. `copy_out` opens app files with
`O_NOFOLLOW` and `O_NONBLOCK` and limits reads to 1 GiB. Screenshots write to a
temporary file and rename over the destination.

Severity: low.

### Seccomp is a deny-list

The filter blocks the reviewed high-risk syscall set and kills non-native
ABIs. New kernel syscalls are allowed by default. The escape suite covers the
tested paths, but a deny-list cannot prove the absence of a kernel bug.

Severity: accepted residual risk.

### Clipboard ownership

`wl-copy` stays resident to serve the sandbox clipboard. It is visible to
sandbox apps by design and does not touch the host clipboard. The MCP can read
clipboard text written by a sandbox app.

Severity: low.

## Checks

- `cargo audit`: no known advisories at release time.
- `cargo deny`: license, source, wildcard, and advisory gates in CI.
- Source scan: no `unsafe` block, function, impl, trait, or extern outside `unbox-sys`.
- `cargo clippy --workspace --all-targets -- -D warnings`.
- Escape suite, seccomp tests, live grant tests, AX junk-client tests, and MCP
  negative tests.

## Residual work

- A hardware-backed or out-of-band approval channel is needed before claiming
  same-UID isolation.
- The AX bridge is Rust. The external `at-spi2-core` services remain a
  distribution dependency.
- GPU mode is on by default when a usable DRM node exists. Sandbox apps get
  direct `/dev/dri` access, equivalent to Flatpak `--device=dri`. There is no
  GPU virtualization or VRAM isolation. This is accepted for the target threat
  model. Set `gpu: false` for CPU-only sessions.
- Flatpak paths still need a separate review when they are supported.
