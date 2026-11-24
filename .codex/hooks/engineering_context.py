"""Reinject the repository's current engineering policy into Codex context."""

import json
import sys
from pathlib import Path


def main() -> None:
    event = json.load(sys.stdin)
    name = event.get("hook_event_name")
    if name not in {"SessionStart", "SubagentStart"}:
        print("{}")
        return

    root = Path(__file__).resolve().parents[2]
    policy = root / "AGENTS.md"
    try:
        content = policy.read_text(encoding="utf-8-sig").strip()
    except OSError as exc:
        print(json.dumps({"systemMessage": f"Cannot read {policy}: {exc}"}))
        return

    if not content:
        print(json.dumps({"systemMessage": f"Engineering policy is empty: {policy}"}))
        return

    print(json.dumps({
        "hookSpecificOutput": {
            "hookEventName": name,
            "additionalContext": (
                "MundusEngine repository engineering policy (current AGENTS.md). "
                "Apply it together with the current task and relevant scoped instructions.\n\n"
                + content
            ),
        }
    }))


if __name__ == "__main__":
    main()
