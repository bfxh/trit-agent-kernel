#!/usr/bin/env python3
"""用一份补跑报告替换主报告里的同名任务，不改其它任务。

用途：主 100 条里有 18 条被 provider 429 截断，补跑后把这 18 条替换回主报告，
得到完整的 100 条口径；而不是把补跑报告和主报告简单 merge（那会重复 task id）。
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path


def load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def dump(path: Path, doc: dict) -> None:
    path.write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", required=True)
    parser.add_argument("--replacement", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    base = load(Path(args.base))
    replacement = load(Path(args.replacement))
    replacement_tasks = {task["id"]: task for task in replacement.get("tasks", [])}

    missing = sorted(set(replacement_tasks) - {task["id"] for task in base.get("tasks", [])})
    if missing:
        raise SystemExit(f"补跑里有主报告不存在的 task id: {missing}")

    tasks = [replacement_tasks.get(task["id"], task) for task in base.get("tasks", [])]
    doc = {key: value for key, value in base.items() if key != "tasks"}
    doc["tasks"] = tasks
    doc["passed"] = sum(1 for task in tasks if (task.get("runs") or [{}])[0].get("passed"))
    dump(Path(args.out), doc)
    print(
        f"{args.out} tasks={len(tasks)} replaced={len(replacement_tasks)} "
        f"passed={doc['passed']}"
    )


if __name__ == "__main__":
    main()
