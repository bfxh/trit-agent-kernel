---
name: de-ai-ui
description: 默认前端和 UI 去 AI 味总控，先定设计方向，禁止紫渐变、Inter 默认字体、通用卡片网格、emoji 图标，并检查状态与可访问性。
triggers:
  - de-ai-ui
  - ui
  - frontend
  - web
  - landing
  - dashboard
  - html
  - react
  - vue
  - 页面
  - 界面
  - 前端
  - 设计
  - 改版
tools:
  - read_file
  - search_code
  - glob
  - write_file
read_only: false
---

# 去 AI 味 UI

这是默认叠加在 UI 任务上的审美总控和质检门，不是固定模板。用户明确指定品牌、设计系统或风格时，用户优先。

## 先写 Design Read

写代码前用一句话说清：

`页面类型 / 受众 / 想让人记住的一件事 / 设计系统或美学方向 / variance-motion-density`

没有这句话，不要开始写 CSS。设计方向不能只写“现代、简洁、科技感”。

## 三个旋钮

- `DESIGN_VARIANCE` 1-10：布局实验度
- `MOTION_INTENSITY` 1-10：动效强度
- `VISUAL_DENSITY` 1-10：单屏信息密度

参考：品牌站 7-9 / 5-7 / 2-4；产品官网 5-7 / 3-5 / 3-5；Dashboard 3-5 / 2-4 / 6-8；移动 App 4-6 / 3-5 / 5-7。

## 硬规则

- 字体：不要把 Inter / Roboto / Arial / Open Sans / Lato / system-ui 当作无理由的主字体。中文必须覆盖 CJK；正文移动端不小于 16px，行高 1.5-1.75，行宽 65-75 字符。
- 颜色：中性底加一个强调色；禁止白底紫蓝渐变和发光按钮；正文对比度至少 4.5:1；不要用纯白纯黑大面积铺底。
- 布局：先排信息优先级，再选骨架；禁止通用 hero 加三等分卡片加 CTA；卡片只在 elevation 表达层级时用；圆角最多三个角色；间距走一套 scale。
- 动效：每个动效都要能回答“让用户看懂什么”；微交互 150-300ms；用 transform 和 opacity；一屏最多 1-2 个高影响力动作；尊重 prefers-reduced-motion。
- 内容：不用 Lorem ipsum、TODO、空泛的 Welcome / Unlock / Elevate；至少设计 loading、empty、error、permission、success 五种状态。
- 图标：不用 emoji 当 UI 图标；用一套 SVG 图标库；图标按钮必须有 aria-label。
- 可访问性：语义 HTML；button 不是 div；键盘可操作；focus 可见；表单有 label；图片有 alt；颜色不能是唯一状态提示。
- 响应式：390 / 768 / 1440 三档都要看；不要用 h-screen 硬撑 hero。

## 四个专项技能

同目录还有 `impeccable`、`design-taste-frontend`、`antfu-skills`、`ui-ux-pro-max`。需要设计审查、反模板、Vue/Nuxt 代码规范、设计系统时，再显式加载对应技能，不要一次全塞。

## 交付

给出：Design Read、关键 design tokens、可运行代码、自检结果、缺失素材或假设。审查任务只给问题、证据、严重级别和建议；未经要求不要直接重写。

## 完成标准

- [ ] 有一句话 Design Read
- [ ] 字体、颜色、间距、圆角不是随机值
- [ ] 没有紫蓝渐变、默认 Inter、emoji 图标
- [ ] 至少五种界面状态
- [ ] 390 / 768 / 1440 可读
- [ ] 键盘、focus、alt、对比度过
- [ ] 动效有动机且支持 reduced-motion
