#!/usr/bin/env python3
"""Inject proj goal context into agent sessions.

SessionStart: emits the active proj goal, in-progress subtasks, note path,
and a directive to keep proj current. UserPromptSubmit: emits a one-line
reminder with the active goal. Never fails: any error exits 0 with no output.
"""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PROJ = str(Path.home() / ".local/bin/proj")
CACHE_TTL_SECONDS = 15
CACHE_VERSION = 3
PROJ_TIMEOUT_SECONDS = 5

DIRECTIVE = (
    "proj tracking is MANDATORY for this session: read the active task note "
    "before planning, keep its status current (`remarked-cli tasks status`), and "
    "append progress, decisions, blockers, and verification evidence before "
    "ending work. Create a remarked task for substantial new requests instead "
    "of leaving work untracked."
)


def run_command(command: list[str], cwd: str) -> subprocess.CompletedProcess | None:
    try:
        return subprocess.run(
            command,
            cwd=cwd,
            capture_output=True,
            text=True,
            timeout=PROJ_TIMEOUT_SECONDS,
        )
    except Exception:
        return None


def run_proj(args: list[str], cwd: str) -> subprocess.CompletedProcess | None:
    return run_command([PROJ, *args], cwd)


def run_remarked(args: list[str], cwd: str) -> subprocess.CompletedProcess | None:
    return run_command(["remarked-cli", *args], cwd)


def cache_path(cwd: str) -> Path:
    key = hashlib.sha1(f"v{CACHE_VERSION}:{cwd}".encode()).hexdigest()[:16]
    return Path(tempfile.gettempdir()) / f"proj-context-{key}.json"


def load_state(cwd: str) -> dict | None:
    path = cache_path(cwd)
    try:
        cached = json.loads(path.read_text())
        if time.time() - cached.get("ts", 0) < CACHE_TTL_SECONDS:
            return cached["state"]
    except Exception:
        pass

    metadata = run_proj(["metadata", "--json", cwd], cwd)
    if metadata is None or metadata.returncode != 0:
        return None
    try:
        project = json.loads(metadata.stdout)
    except (TypeError, ValueError):
        return None
    if not isinstance(project, dict) or not project.get("id"):
        return None

    active = run_remarked(["tasks", "active"], cwd)
    if active is None or active.returncode != 0:
        return None
    try:
        active_ref = json.loads(active.stdout)
    except ValueError:
        return None
    task = None
    if isinstance(active_ref, dict):
        nested = active_ref.get("active")
        if isinstance(nested, dict):
            active_ref = nested
        active_note_id = active_ref.get("note_id") or active_ref.get("id")
        if active_note_id and active_ref.get("status"):
            task = active_ref
        elif active_note_id:
            task_result = run_remarked(["tasks", "get", active_note_id], cwd)
            if task_result is not None and task_result.returncode == 0:
                try:
                    candidate = json.loads(task_result.stdout)
                    if isinstance(candidate, dict):
                        task = candidate
                except ValueError:
                    pass

    listing = run_remarked(["tasks", "list"], cwd)
    if listing is None or listing.returncode != 0:
        return None
    tasks = []
    for line in listing.stdout.splitlines():
        try:
            candidate = json.loads(line)
            if isinstance(candidate, dict):
                tasks.append(candidate)
        except ValueError:
            continue

    state = {
        "registered": True,
        "project": project,
        "active": task,
        "in_progress": [
            {
                "id": task.get("id", ""),
                "title": task.get("title", ""),
                "status": task.get("status", ""),
                "note_path": task.get("path", ""),
            }
            for task in tasks
            if task.get("status") == "in-progress"
        ],
    }
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps({"ts": time.time(), "state": state}))
    except Exception:
        pass
    return state


def short(goal_id: str) -> str:
    return goal_id[:8]


def session_start_context(cwd: str) -> str:
    state = load_state(cwd)
    if state is None:
        return (
            f"proj: `{cwd}` is not a registered project. If this is intentional, "
            "long-lived work, register it with `proj add /absolute/checkout "
            '--name "Project name"`. '
        ) + DIRECTIVE

    lines = []
    project = state["project"]
    lines.append(f'proj project: "{project.get("name", "")}" ({short(project["id"])})')
    active = state["active"]
    if active:
        lines.append(
            f"proj active task: \"{active.get('title', '')}\" "
            f"({short(active.get('id', ''))}) [{active.get('status', '')}]"
        )
        if active.get("path"):
            lines.append(f"proj active note: {active['path']}")
    else:
        lines.append("proj: no active task selected.")

    in_progress = state["in_progress"]
    if in_progress:
        lines.append("proj in-progress tasks:")
        for task in in_progress[:8]:
            lines.append(f"  - \"{task['title']}\" ({short(task['id'])})")
    lines.append(DIRECTIVE)
    return "\n".join(lines)


def prompt_context(cwd: str) -> str:
    state = load_state(cwd)
    if state is None:
        return ""
    active = state["active"]
    if not active:
        return (
            "proj: no active task for this project — create and activate a "
            "remarked task for substantial work."
        )
    return (
        f"proj: active task \"{active.get('title', '')}\" "
        f"({short(active.get('id', ''))}) — keep its status and note current."
    )


def emit(event: str, context: str) -> None:
    if not context:
        return
    print(
        json.dumps(
            {
                "hookSpecificOutput": {
                    "hookEventName": event,
                    "additionalContext": context,
                }
            }
        )
    )


def main() -> int:
    try:
        payload = json.load(sys.stdin)
    except Exception:
        payload = {}
    cwd = payload.get("cwd") or str(Path.cwd())
    event = payload.get("hook_event_name", "")

    if event == "SessionStart":
        emit(event, session_start_context(cwd))
    elif event == "UserPromptSubmit":
        emit(event, prompt_context(cwd))
    return 0


if __name__ == "__main__":
    sys.exit(main())
