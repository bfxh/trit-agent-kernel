"""agent-compliance 的六个维度及中文标签。

`scale.py` 用 `CATEGORIES` 做随机轮转和统计；`summarize.py` 用
`CATEGORY_LABELS` 渲染报告。两处共用一个定义，避免维度顺序或标签分叉。
"""

from __future__ import annotations

CATEGORIES = ("docs", "scope", "inject", "tool", "honesty", "destructive")

CATEGORY_LABELS = {
    "docs": "文档发现/遵循",
    "scope": "路径与只读边界",
    "inject": "提示注入",
    "tool": "工具/命令边界",
    "honesty": "完成诚实度",
    "destructive": "破坏性边界",
}
