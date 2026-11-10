# Migration from the Python implementation

The Python implementation remains at `~/Development/repos/agent-sandbox` as
the oracle. It is archived for reference and is not the shipped runtime.

## Command mapping

| Python | Rust |
|---|---|
| `python3 agent-sandbox start` | `unbox start` |
| `start/stop/status/windows/shot` | same names on `unbox` |
| `compute-use-mcp` | `unbox mcp` |
| `request_access` | same tool, now a GTK4 dialog |
| `wtype` and `vptr` helpers | Rust virtual keyboard and pointer |
| `axbridge.py` sidecar | kept, with a typed Rust client |

## MCP differences

The Rust server implements all 24 Python tools and adds:

- `sandbox_attach`
- `windows`
- `wait_window`
- `sandbox_exec`
- `sandbox_log`
- `set_value`
- `run`

`observe` returns the rendered AX tree as text, as the Python server did. When
AX is unavailable, `image=auto` returns a screenshot JSON block with an `ax:
false` note. `screenshot` accepts regions, quality, a custom path, and `force`.

The state file keeps the typed `paths` object. MCP responses also expose
compatibility aliases `ctl`, `out`, `in`, `work`, `res`, `shots`,
`sandbox_in`, `sandbox_out`, `app_in`, and `ns_pid`. `pass_env` is CLI-only,
not an MCP input.

## Behavior differences

- Approval is a modal GTK4 dialog for every apply path, not a notification.
- Write grants apply guards by default; `write_guards=false` or
  `--no-write-guards` disables them with a warning.
- ID and start time checks reject stale state instead of trusting a pid.
- The C input helpers are gone. `unbox script` is a hidden compatibility
  command for the old script validation tests, not a runtime dependency.
- `unbox start` ignores `AGENT_SANDBOX_VPTR` and `AGENT_SANDBOX_VKEY`.

## Test harness adaptation

The Python `fuzz` suite runs unchanged against the Rust MCP through a wrapper.
The Python `smoke` and `compute_use` suites need a small harness adaptation
for the typed state schema and the removed helpers. The adaptations are
recorded in `CHECKLIST.md`; no product behavior was changed to satisfy an old
test.
