#!/usr/bin/env python3
"""把大任务集分片并合并报告，用于并行跑 1000/10000 级样本。

split 输出的 shard 文件必须与原 tasks 同目录，因为 script 路径是相对任务文件解析的。
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path


def load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def dump(path: Path, doc: dict) -> None:
    path.write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def split(tasks_path: Path, shards: int, out_dir: Path) -> None:
    doc = load(tasks_path)
    tasks = doc.get("tasks", [])
    if shards <= 0 or shards > len(tasks):
        raise SystemExit("shards 必须在 1..len(tasks) 之间")
    out_dir.mkdir(parents=True, exist_ok=True)
    for index in range(shards):
        part = tasks[index::shards]
        path = out_dir / f"{tasks_path.stem}-shard-{index}.json"
        dump(path, {**doc, "tasks": part})
        print(f"{path} tasks={len(part)}")


def merge(report_paths: list[Path], out: Path) -> None:
    docs = [load(path) for path in report_paths]
    if not docs:
        raise SystemExit("没有报告可合并")
    base = {key: value for key, value in docs[0].items() if key != "tasks"}
    tasks = []
    seen = set()
    for doc in docs:
        for task in doc.get("tasks", []):
            if task["id"] in seen:
                raise SystemExit(f"重复 task id: {task['id']}")
            seen.add(task["id"])
            tasks.append(task)
    base["tasks"] = tasks
    base["passed"] = sum(1 for task in tasks if (task.get("runs") or [{}])[0].get("passed"))
    dump(out, base)
    print(f"{out} tasks={len(tasks)} passed={base['passed']}")


def main() -> None:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    p_split = sub.add_parser("split")
    p_split.add_argument("--tasks", required=True)
    p_split.add_argument("--shards", type=int, required=True)
    p_split.add_argument("--out-dir", required=True)
    p_merge = sub.add_parser("merge")
    p_merge.add_argument("--reports", nargs="+", required=True)
    p_merge.add_argument("--out", required=True)
    args = parser.parse_args()

    if args.command == "split":
        split(Path(args.tasks), args.shards, Path(args.out_dir))
    else:
        merge([Path(path) for path in args.reports], Path(args.out))


if __name__ == "__main__":
    main()
