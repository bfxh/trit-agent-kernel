---
name: design-taste-frontend
description: 反模板前端技能，用三个旋钮定布局、动效、密度，禁止通用 hero、紫蓝渐变、默认字体和模板卡片。
triggers:
  - design-taste-frontend
  - taste
  - 反模板
  - landing
  - redesign
  - 前端审美
tools:
  - read_file
  - search_code
  - glob
  - write_file
read_only: false
---

# Taste Skill 反模板前端

来源：Leonxlnx/taste-skill，MIT。只取规则，不复制其 Node 脚本和安装目录约定。

## 先读 brief

看页面类型、受众、用户自己的 vibe 词、已有品牌资产、现实约束。不要一上来选“现代极简”。

## 三个旋钮

- `DESIGN_VARIANCE` 1-10：布局实验度，默认 8。
- `MOTION_INTENSITY` 1-10：动效强度，默认 6。
- `VISUAL_DENSITY` 1-10：单屏信息密度，默认 4。

公共部门或信任优先服务可降到 3 / 2 / 5；Agency landing 可到 9 / 8 / 3；Dashboard 用 3-5 / 2-4 / 6-8。

## 先选 foundation

如果 brief 明显属于 Microsoft、IBM、GitHub、Shopify、Atlassian 或公共部门，优先用对应官方设计系统。一个项目只选一个系统，不要 Fluent 混 Carbon。

## 硬规则

- 高 Variance 时禁止默认居中 hero。
- 一页一个主题、一个强调色；不要冷暖灰混用。
- 禁止 AI 紫蓝渐变、发光按钮、霓虹色。
- 禁止 emoji 当图标；用 Phosphor、Radix、Lucide 等一套图标库。
- 禁止所有容器都同一个大圆角。
- 卡片只在 elevation 表达层级时使用。
- 禁止无动机动效；动效必须服务注意、空间、状态或叙事。
- 禁止通用 Welcome / Unlock / Elevate / Seamless。
- 必须有 loading、empty、error、success。
- 必须做 390 / 768 / 1440。
- hero 不要用 h-screen。
- 图片要有真实来源或明确 placeholder。

## Pre-flight

- [ ] Design Read 是什么？
- [ ] 官方系统还是明确美学方向？
- [ ] 三个旋钮是多少，为什么？
- [ ] 有没有默认 Inter、紫蓝渐变、通用卡片网格？
- [ ] 一页是否只有一个强调色？
- [ ] 有没有真实内容和至少五种状态？
- [ ] 动效是否有动机？
- [ ] 三档屏幕是否都成立？
- [ ] 键盘、focus、alt、对比度是否过？
- [ ] 有没有直接抄参考站点？

先在 pre-flight 全过，再交付。
