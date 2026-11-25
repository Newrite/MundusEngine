"""Occasionally remind an active Codex session to revisit relevant references.

Only a session-key hash and a cooldown timestamp are stored. The reminder is
advisory; it never blocks tools, reads transcripts, or scans the library.
"""

import hashlib
import json
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path


COOLDOWN_SECONDS = 30 * 60
STATE_RETENTION_SECONDS = 30 * 24 * 60 * 60


def checkout_paths():
    # The hook launcher already resolves these in one Git invocation. Support
    # direct execution from a checkout as well, for local smoke tests.
    root = globals().get("CHECKOUT_ROOT")
    common = globals().get("GIT_COMMON_DIR")
    if root is None or common is None:
        raw = subprocess.check_output(
            ["git", "rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"],
            stderr=subprocess.DEVNULL,
        ).decode("utf-8")
        root, common = map(Path, raw.splitlines())
    root, common = Path(root), Path(common)
    # In a standard clone, all linked worktrees share the primary .git dir.
    if common.name == ".git" and (common.parent / ".git").is_dir():
        return root, common.parent
    # Handle separate Git directories without hard-coding a Windows drive.
    listing = subprocess.check_output(
        ["git", "-C", str(root), "worktree", "list", "--porcelain", "-z"],
        stderr=subprocess.DEVNULL,
    ).decode("utf-8")
    first = listing.split("\0", 1)[0]
    if first.startswith("worktree "):
        primary = Path(first[len("worktree "):])
        if (primary / "AGENTS.md").is_file():
            return root, primary
    return root, root


def claim_checkpoint(state_path, session_id, *, now=None, cooldown=COOLDOWN_SECONDS):
    """Atomically claim one reminder per reported session ID and interval."""
    state_path.parent.mkdir(parents=True, exist_ok=True)
    key = hashlib.sha256(session_id.encode("utf-8")).hexdigest()
    # A brief lock timeout makes this a best-effort reminder under contention.
    with closing(sqlite3.connect(state_path, timeout=0.15)) as db, db:
        db.execute("BEGIN IMMEDIATE")
        db.execute("CREATE TABLE IF NOT EXISTS checkpoints (session_key TEXT PRIMARY KEY, last_at REAL NOT NULL)")
        now = time.time() if now is None else now
        row = db.execute("SELECT last_at FROM checkpoints WHERE session_key = ?", (key,)).fetchone()
        # Start the interval at the first supported tool call. AGENTS.md
        # already supplies the initial research policy. Handle clock rollback
        # by restarting the interval instead of silencing reminders indefinitely.
        if row is None or now < row[0]:
            db.execute("INSERT OR REPLACE INTO checkpoints VALUES (?, ?)", (key, now))
            return False
        if now - row[0] < cooldown:
            return False
        db.execute("UPDATE checkpoints SET last_at = ? WHERE session_key = ?", (now, key))
        db.execute("DELETE FROM checkpoints WHERE last_at < ?", (now - STATE_RETENTION_SECONDS,))
        return True


def reminder(root, primary):
    index = root / "docs" / "references" / "INDEX.md"
    if not index.is_file():
        index = primary / "docs" / "references" / "INDEX.md"
    paths = []
    if index.is_file():
        paths.append(f"reference index: {index}")
    materials = primary / "materials" / "README.md"
    if materials.is_file():
        paths.append(f"materials index: {materials}")
    examples = primary / "examples"
    if examples.is_dir():
        paths.append(f"reference checkouts: {examples}")
    location = (" Available indexes and checkouts: " + "; ".join(paths) + ".") if paths else (
        " Local reference indexes or checkouts are unavailable; use relevant primary sources if needed."
    )
    return (
        "MundusEngine research checkpoint (advisory): Reassess the current approach. "
        "At a meaningful design decision, new bottleneck, or stalled investigation, "
        "consult relevant primary sources and inspect actual reference implementations, "
        "not just summaries. Compare their mechanisms and costs with the current engine; "
        "reconsider the design or dependency internals when warranted. "
        "If the library is insufficient, obtain relevant sources under AGENTS.md. "
        "If recent research remains applicable or this is routine work, continue without repeating it. "
        "Do not create a research report or treat reference choices as project requirements."
        + location
    )


def main():
    try:
        event = json.load(sys.stdin)
        if not isinstance(event, dict) or event.get("hook_event_name") != "PostToolUse":
            return
        session_id = event.get("session_id")
        if not isinstance(session_id, str) or not session_id:
            return
        root, primary = checkout_paths()
        if not (root / "AGENTS.md").is_file():
            return
        state = primary / ".local" / "codex-hooks" / "research-checkpoints.sqlite3"
        if claim_checkpoint(state, session_id):
            print(json.dumps({"hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": reminder(root, primary),
            }}))
    except (OSError, ValueError, UnicodeError, sqlite3.Error, subprocess.SubprocessError):
        # Optional, fail-open policy. Do not interrupt tools when Git, the
        # local state database, or a hook input is temporarily unavailable.
        return


if __name__ == "__main__":
    main()
