---
name: antfu-skills
description: Vue、Nuxt、Vite、Pinia、Vitest 的代码规范技能，优先 TypeScript、script setup、官方文档模式，生成后必须跑类型检查和测试。
triggers:
  - antfu-skills
  - vue
  - nuxt
  - vite
  - pinia
  - vitest
  - unocss
  - vueuse
tools:
  - read_file
  - search_code
  - glob
  - write_file
  - bash
read_only: false
---

# antfu/skills 代码规范

来源：antfu/skills，MIT。官方标注为 proof-of-concept；生成后必须按项目实测。

## 适用范围

只在任务明确是 Vue、Nuxt、Vite、Pinia、Vitest、UnoCSS、VueUse 时加载。React、Svelte、原生 HTML 项目不要套这些规则。

## 偏好

- 优先 TypeScript，而不是 JS。
- Vue 组件优先 `<script setup lang="ts">`，不要 Options API。
- 不需要深响应时优先 `shallowRef`，不要无脑 `ref`。
- 状态管理用 Pinia，不要 Vuex。
- 先找 VueUse 现成 composable，再自己写。
- Nuxt setup 里不要裸 `$fetch` 造成重复请求；优先 `useFetch` 或 `useAsyncData`。
- 先检查项目已有的 Vite、Tailwind、框架版本，不要跨版本套语法。
- 新依赖必须有理由；不要为一个按钮装整套库。

## 工作流

1. 读 `package.json`、`vite.config`、`tsconfig`、现有组件风格。
2. 按项目实际栈写代码，不把旧版本语法硬套到新版本。
3. 生成后至少跑项目已有的 typecheck、build、test；没有就明确说明未验证。
4. 不照搬 `npx skills add` 安装命令；当前项目按已有工程规范落地。

## 边界

这是代码规范技能，不是视觉审美来源。视觉方向仍由 `de-ai-ui` 或 `design-taste-frontend` 负责。
