#!/usr/bin/env python3
"""AT-SPI bridge for agent-sandbox.

Runs inside the sandbox and answers JSON lines on a Unix socket. It only
exposes accessibility reads and semantic actions; no input injection, no file
access, no shell. The host MCP server connects to the socket through the
session run directory.
"""

from __future__ import annotations

import json
import os
import secrets
import socket
import sys
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi  # noqa: E402

MAX_NODES = 250
MAX_DEPTH = 25
MAX_TEXT = 400

ACTIONABLE = {
    "push button", "toggle button", "button", "check box", "radio button",
    "combo box", "menu item", "entry", "text", "slider", "spin button",
    "tab", "link", "list item", "tree item", "table cell", "switch",
}
TEXTY = {"label", "static", "heading", "paragraph", "document text", "text"}


class Bridge:
    def __init__(self) -> None:
        self.token = secrets.token_hex(4)
        self.desktop = Atspi.get_desktop(0)
        self.snapshots: dict[str, list[dict]] = {}
        self.snapshot_meta: dict[str, dict] = {}
        self.last_by_target: dict[str, str] = {}
        self.counter = 0

    # -- discovery -------------------------------------------------------
    def apps(self):
        out = []
        for i in range(self.desktop.get_child_count()):
            try:
                app = self.desktop.get_child_at_index(i)
                out.append(app)
            except Exception:
                continue
        return out

    def windows(self):
        result = []
        for app in self.apps():
            try:
                name = app.get_name()
                pid = app.get_process_id()
            except Exception:
                continue
            for j in range(app.get_child_count()):
                try:
                    win = app.get_child_at_index(j)
                    result.append({
                        "app": name,
                        "pid": pid,
                        "window": win.get_name() or "",
                        "role": win.get_role_name() or "",
                        "children": win.get_child_count(),
                    })
                except Exception:
                    continue
        return result

    def pick(self, app_hint: str, window_hint: str, pid_hint: int = 0):
        candidates = []
        for app in self.apps():
            try:
                app_name = (app.get_name() or "")
                app_pid = int(app.get_process_id() or 0)
            except Exception:
                continue
            for j in range(app.get_child_count()):
                try:
                    win = app.get_child_at_index(j)
                    win_name = win.get_name() or ""
                except Exception:
                    continue
                if app_hint and app_hint.lower() not in app_name.lower():
                    continue
                if window_hint and window_hint.lower() not in win_name.lower():
                    continue
                score = win.get_child_count()
                try:
                    states = win.get_state_set()
                    active = getattr(Atspi.StateType, "ACTIVE", None)
                    focused = getattr(Atspi.StateType, "FOCUSED", None)
                    if active is not None and states.contains(active):
                        score += 5000
                    if focused is not None and states.contains(focused):
                        score += 4000
                except Exception:
                    pass
                candidates.append((score, app, win, app_name, win_name, app_pid))
        if not candidates:
            return None
        if pid_hint:
            exact = [c for c in candidates if c[5] == pid_hint]
            if exact:
                candidates = exact
            elif not (app_hint or window_hint):
                return None
        best = max(candidates, key=lambda c: c[0])
        return best[1], best[2], best[3], best[4], best[5]

    # -- tree ------------------------------------------------------------
    def _text_of(self, node):
        texts = []
        try:
            count = Atspi.Text.get_character_count(node)
            if count:
                text = Atspi.Text.get_text(node, 0, min(count, MAX_TEXT))
                if text:
                    texts.append(text)
        except Exception:
            pass
        try:
            iface = node.get_value_iface()
            if iface:
                val = iface.get_current_value()
                if isinstance(val, (int, float)):
                    texts.append(str(round(val, 2)))
        except Exception:
            pass
        return " | ".join(t for t in texts if t)[:MAX_TEXT]

    def _states(self, node):
        try:
            s = node.get_state_set()
        except Exception:
            return []
        names = []
        for name in ("enabled", "focused", "showing", "visible", "checked", "selected", "sensitive"):
            try:
                if s.contains(getattr(Atspi.StateType, name.upper())):
                    names.append(name)
            except Exception:
                continue
        return names

    def _actions(self, node):
        try:
            iface = node.get_action_iface()
            if not iface:
                return []
            return [iface.get_action_name(i) for i in range(iface.get_n_actions())][:6]
        except Exception:
            return []

    def _bounds(self, node):
        try:
            comp = node.get_component_iface()
            if not comp:
                return None
            rect = comp.get_extents(Atspi.CoordType.WINDOW)
            return [rect.x, rect.y, rect.width, rect.height]
        except Exception:
            return None

    def _collect(self, node, depth, rows, budget, include_bounds, query=""):
        budget["visited"] += 1
        if len(rows) >= budget["nodes"] or depth > budget["depth"] or budget["visited"] > budget["visit_limit"]:
            budget["truncated"] = True
            return
        try:
            role = node.get_role_name() or ""
            name = (node.get_name() or "").strip()
        except Exception:
            return
        actions = self._actions(node)
        text = self._text_of(node)
        is_actionable = role in ACTIONABLE or bool(actions)
        has_text = bool(name or text) and role in TEXTY
        keep = is_actionable or has_text or depth <= 1
        if query:
            q = query.lower()
            keep = keep and (q in name.lower() or q in text.lower() or q in role.lower())
        child_count = 0
        try:
            child_count = node.get_child_count()
        except Exception:
            pass
        if keep:
            row = {
                "ref": f"a{budget['token']}:{budget['id']}:{len(rows)}",
                "depth": depth,
                "role": role,
                "name": name[:200],
                "value": "[redacted]" if role == "password text" else text,
                "states": self._states(node),
                "actions": actions,
            }
            if include_bounds and (is_actionable or has_text):
                b = self._bounds(node)
                if b:
                    row["bounds"] = b
            rows.append(row)
            budget["refs"][row["ref"]] = node
        for i in range(child_count):
            try:
                child = node.get_child_at_index(i)
            except Exception:
                continue
            self._collect(child, depth + 1, rows, budget, include_bounds, query)

    def snapshot(self, app_hint="", window_hint="", max_nodes=MAX_NODES, max_depth=MAX_DEPTH,
                 query="", since="", retries=10, pid_hint=0, window_id=0):
        picked = None
        for _ in range(max(1, int(retries))):
            picked = self.pick(app_hint, window_hint, int(pid_hint or 0))
            if picked:
                break
            time.sleep(0.1)
        if not picked:
            return {"ok": False, "error": "ax_unavailable: no matching window"}
        return self._snapshot_window(picked[1], picked[2], picked[3],
                                     max_nodes, max_depth, query, since, picked[4], window_id)

    def _snapshot_window(self, win, app_name, win_name, max_nodes=MAX_NODES,
                         max_depth=MAX_DEPTH, query="", since="", app_pid=0,
                         window_id=0):
        self.counter += 1
        snap_id = f"s{self.counter}"
        budget = {"nodes": max(1, min(MAX_NODES, int(max_nodes))),
                  "depth": max(1, min(MAX_DEPTH, int(max_depth))),
                  "truncated": False, "id": snap_id, "token": self.token, "refs": {},
                  "visited": 0, "visit_limit": 20000 if query else 10000}
        rows = []
        self._collect(win, 0, rows, budget, bool(query), query)
        total = len(rows)
        self.snapshots[snap_id] = rows
        self.snapshot_meta[snap_id] = {"app": app_name, "window": win_name, "pid": app_pid,
                                       "window_id": window_id,
                                       "truncated": budget["truncated"], "total": total}
        self.refs = getattr(self, "refs", {})
        self.refs.update(budget["refs"])
        while len(self.snapshots) > 100:
            old = next(iter(self.snapshots))
            self.snapshots.pop(old, None)
            self.snapshot_meta.pop(old, None)
            prefix = f"a{self.token}:{old}:"
            self.refs = {k: v for k, v in self.refs.items() if not k.startswith(prefix)}
        key = f"{app_name}|{win_name}"
        previous = self.last_by_target.get(key, "")
        self.last_by_target[key] = snap_id
        if len(self.last_by_target) > 256:
            for old_key in list(self.last_by_target)[:64]:
                self.last_by_target.pop(old_key, None)
        diff = None
        if since and since in self.snapshots and since != snap_id:
            prev_meta = self.snapshot_meta.get(since, {})
            if (prev_meta.get("app") == app_name
                    and prev_meta.get("window") == win_name):
                diff = self._diff(self.snapshots[since], rows)
        return {
            "ok": True,
            "snapshot": snap_id,
            "app": app_name,
            "window": win_name,
            "rows": rows,
            "total": total,
            "truncated": budget["truncated"],
            "previous": previous or None,
            "diff": diff,
        }

    @staticmethod
    def _diff(old, new):
        def group(rows):
            grouped = {}
            for row in rows:
                key = (row["depth"], row["role"], row["name"])
                grouped.setdefault(key, []).append(row)
            return grouped

        old_map = group(old)
        new_map = group(new)
        rows = []
        for key, items in new_map.items():
            olds = old_map.get(key, [])
            for index, row in enumerate(items):
                if index >= len(olds):
                    rows.append({"op": "+", **row})
                    continue
                before = olds[index]
                if (before.get("value") != row.get("value")
                        or before.get("states") != row.get("states")
                        or before.get("actions") != row.get("actions")):
                    changed = {"op": "~", **row}
                    if before.get("value") != row.get("value"):
                        changed["old_value"] = before.get("value", "")
                    rows.append(changed)
        for key, items in old_map.items():
            news = new_map.get(key, [])
            for row in items[len(news):]:
                rows.append({"op": "-", "depth": row["depth"], "role": row["role"],
                             "name": row["name"], "ref": row["ref"]})
        return rows[:200]

    def action(self, ref, action, text=""):
        node = getattr(self, "refs", {}).get(ref)
        if node is None:
            return {"ok": False, "error": "stale_ref: unknown ref"}
        try:
            role = node.get_role_name() or ""
        except Exception:
            return {"ok": False, "error": "stale_ref: node gone"}
        if action == "click":
            try:
                iface = node.get_action_iface()
                if iface and iface.get_n_actions() > 0:
                    names = [iface.get_action_name(i) for i in range(iface.get_n_actions())]
                    idx = None
                    for wanted in ("click", "press", "activate"):
                        if wanted in names:
                            idx = names.index(wanted)
                            break
                    if idx is None:
                        return {"ok": False, "error": "not_actionable: no click action",
                                "role": role}
                    ok = iface.do_action(idx)
                    return {"ok": bool(ok), "effect": "confirmed" if ok else "unverifiable",
                            "method": "ax", "action": names[idx], "role": role}
            except Exception as exc:
                return {"ok": False, "error": f"action_failed: {exc}"}
            return {"ok": False, "error": "not_actionable: no action interface"}
        if action == "focus":
            try:
                comp = node.get_component_iface()
                if comp and comp.grab_focus():
                    return {"ok": True, "effect": "confirmed", "method": "ax"}
            except Exception as exc:
                return {"ok": False, "error": f"focus_failed: {exc}"}
            return {"ok": False, "error": "not_actionable: cannot focus"}
        if action == "set_value":
            try:
                iface = node.get_value_iface()
                if iface:
                    target = float(text)
                    ok = iface.set_current_value(target)
                    current = None
                    try:
                        current = iface.get_current_value()
                    except Exception:
                        pass
                    confirmed = bool(ok) and current is not None and abs(float(current) - target) < 1e-6
                    return {"ok": bool(ok), "effect": "confirmed" if confirmed else "changed",
                            "method": "ax", "value": current}
                editable = node.get_editable_text_iface()
                if not editable:
                    return {"ok": False, "error": "not_actionable: no value or editable text interface"}
                ok = editable.set_text_contents(text)
                current = ""
                try:
                    count = Atspi.Text.get_character_count(node)
                    current = Atspi.Text.get_text(node, 0, min(count, MAX_TEXT))
                except Exception:
                    pass
                confirmed = bool(ok) and current == text
                return {"ok": bool(ok), "effect": "confirmed" if confirmed else "changed",
                        "method": "ax", "value": current[:MAX_TEXT]}
            except Exception as exc:
                return {"ok": False, "error": f"set_value_failed: {exc}"}
        if action == "set_text":
            try:
                iface = node.get_editable_text_iface()
                if not iface:
                    return {"ok": False, "error": "not_actionable: not editable"}
                try:
                    comp = node.get_component_iface()
                    if comp:
                        comp.grab_focus()
                except Exception:
                    pass
                ok = iface.set_text_contents(text)
                current = ""
                try:
                    count = Atspi.Text.get_character_count(node)
                    current = Atspi.Text.get_text(node, 0, min(count, MAX_TEXT))
                except Exception:
                    pass
                confirmed = bool(ok) and current == text
                return {"ok": bool(ok), "effect": "confirmed" if confirmed else "changed",
                        "method": "ax", "value": current[:MAX_TEXT]}
            except Exception as exc:
                return {"ok": False, "error": f"set_text_failed: {exc}"}
        return {"ok": False, "error": f"unknown_action: {action}"}

    def all_targets(self):
        targets = []
        for app in self.apps():
            try:
                app_name = app.get_name() or ""
                app_pid = int(app.get_process_id() or 0)
            except Exception:
                continue
            for j in range(app.get_child_count()):
                try:
                    win = app.get_child_at_index(j)
                    targets.append((app_name, win.get_name() or "", win, app_pid))
                except Exception:
                    continue
        return targets[:64]

    def wait(self, kind, text="", role="", name="", timeout_ms=5000, app="", window="",
             pid_hint=0, window_id=0):
        deadline = time.monotonic() + max(0.0, min(60.0, timeout_ms / 1000.0))
        while True:
            if app or window or pid_hint:
                picked = self.pick(app, window, int(pid_hint or 0))
                targets = [(picked[2], picked[3], picked[1], picked[4])] if picked else []
            else:
                targets = self.all_targets()
            query = text if kind == "text" else (name or role)
            for target_app, target_window, target_node, target_pid in targets:
                snap = self._snapshot_window(target_node, target_app, target_window,
                                             MAX_NODES, MAX_DEPTH, query=query,
                                             app_pid=target_pid, window_id=window_id)
                if not snap.get("ok"):
                    continue
                for row in snap["rows"]:
                    if kind == "text" and (text.lower() in row["name"].lower()
                                           or text.lower() in row["value"].lower()):
                        return {"ok": True, "found": row, "snapshot": snap["snapshot"]}
                    if kind == "element" and role and row["role"] == role and (
                            not name or name.lower() in row["name"].lower()):
                        return {"ok": True, "found": row, "snapshot": snap["snapshot"]}
            if time.monotonic() >= deadline:
                return {"ok": False, "error": f"timeout: {kind} not found"}
            time.sleep(0.02)
            time.sleep(0.1)


def main() -> int:
    path = sys.argv[1] if len(sys.argv) > 1 else "/run/user/1000/ax.sock"
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(path)
    os.chmod(path, 0o600)
    server.listen(4)
    server.settimeout(1.0)
    inode = os.stat(path).st_ino
    print(f"axbridge ready on {path}", file=sys.stderr, flush=True)
    bridge = Bridge()
    while True:
        try:
            client, _ = server.accept()
        except socket.timeout:
            try:
                if os.stat(path).st_ino != inode:
                    break
            except FileNotFoundError:
                break
            continue
        except OSError:
            break
        client.settimeout(30.0)
        f = client.makefile("rwb")
        while True:
            try:
                line = f.readline(1 << 20)
            except (socket.timeout, OSError):
                break
            if not line:
                break
            if len(line) >= (1 << 20):
                try:
                    f.write(b'{"ok":false,"error":"request too large"}\n')
                    f.flush()
                except OSError:
                    pass
                break
            try:
                req = json.loads(line)
            except (json.JSONDecodeError, RecursionError, ValueError):
                try:
                    f.write(b'{"ok":false,"error":"bad json"}\n')
                    f.flush()
                except OSError:
                    break
                continue
            if not isinstance(req, dict):
                try:
                    f.write(b'{"ok":false,"error":"request must be an object"}\n')
                    f.flush()
                except OSError:
                    break
                continue
            cmd = req.get("cmd")
            try:
                if cmd == "ping":
                    out = {"ok": True}
                elif cmd == "windows":
                    out = {"ok": True, "windows": bridge.windows()}
                elif cmd == "snapshot":
                    out = bridge.snapshot(
                        app_hint=str(req.get("app", "")),
                        window_hint=str(req.get("window", "")),
                        max_nodes=int(req.get("max_nodes", MAX_NODES)),
                        max_depth=int(req.get("max_depth", MAX_DEPTH)),
                        query=str(req.get("query", "")),
                        since=str(req.get("since", "")),
                        retries=int(req.get("retries", 10)),
                        pid_hint=int(req.get("pid", 0) or 0),
                        window_id=int(req.get("window_id", 0) or 0),
                    )
                elif cmd == "bounds":
                    node = getattr(bridge, "refs", {}).get(str(req.get("ref", "")))
                    if node is None:
                        out = {"ok": False, "error": "stale_ref: unknown ref"}
                    else:
                        b = bridge._bounds(node)
                        out = {"ok": True, "bounds": b} if b else {"ok": False, "error": "no bounds"}
                elif cmd == "ref_window":
                    ref = str(req.get("ref", ""))
                    parts = ref.split(":")
                    valid = (len(parts) >= 3 and parts[0] == f"a{bridge.token}")
                    meta = bridge.snapshot_meta.get(parts[1]) if valid else None
                    if not meta:
                        out = {"ok": False, "error": "stale_ref: unknown ref"}
                    else:
                        out = {"ok": True, "app": meta.get("app", ""),
                               "window": meta.get("window", ""),
                               "pid": meta.get("pid", 0),
                               "id": meta.get("window_id", 0)}
                elif cmd == "action":
                    out = bridge.action(str(req.get("ref", "")), str(req.get("action", "")),
                                        str(req.get("text", "")))
                elif cmd == "wait":
                    out = bridge.wait(
                        str(req.get("kind", "text")), str(req.get("text", "")),
                        str(req.get("role", "")), str(req.get("name", "")),
                        int(req.get("timeout_ms", 5000)), str(req.get("app", "")),
                        str(req.get("window", "")), int(req.get("pid", 0) or 0),
                        int(req.get("window_id", 0) or 0),
                    )
                else:
                    out = {"ok": False, "error": f"unknown cmd: {cmd}"}
            except Exception as exc:  # noqa: BLE001 - keep the bridge alive
                out = {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
            try:
                f.write((json.dumps(out, ensure_ascii=False) + "\n").encode())
                f.flush()
            except OSError:
                break
        try:
            f.close()
        except OSError:
            pass
        try:
            client.close()
        except OSError:
            pass
    server.close()
    try:
        if os.stat(path).st_ino == inode:
            os.unlink(path)
    except FileNotFoundError:
        pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
