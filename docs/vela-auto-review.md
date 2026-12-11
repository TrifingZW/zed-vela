# Zed Vela 自动审查模式

自动审查模式把主 Agent 的每一轮完成变成一个可验证、可继续的闭环。它不是计划表单：主 Agent 继续使用正常提示词（包括最终形态、实施方案、路线图或状态文档），审查 Agent 读取这些内容和当前项目，再决定完成、继续、需要用户或受阻。

## 使用

1. 在 Agent 面板工具栏的 `Follow` 按钮旁点击 **Auto review** 图标。
2. 开启后默认使用 `Ask`，主输入框上方出现审查提示词缓冲区；提示词用于后续自动审查。
3. 主 Agent 正常发送提示词。每个主 Agent 回合自然结束后，审查 Agent 自动运行。审查结束后：
   - `complete`：结束自动审查；
   - `continue`：审查 Agent 的下一步作为一条独立的 Reviewer instruction 用户消息进入主会话，主 Agent 自动继续；
   - `needs_user`：在主会话中弹出问题表单，回答后审查继续；
   - `blocked` 或审查失败：停止自动审查并显示原因。
4. 再次点击图标只会改变自动审查开关状态，不会启动或中断当前审查；当前正在进行的审查会继续，开关只影响后续回合。

当前版本不提供 Profile UI 入口，默认 Profile 为 `Ask`；审查提示词通过主 composer 上方的 `AUTO REVIEW PROMPT` 缓冲区编辑。

## 审查结果

- 审查中或等待用户回答时，审查卡片右上角提供 `Stop` 图标按钮，只中断这一次审查，不改变 `Auto Review` 开关状态。
- 审查开始时立即显示 `REVIEWING` 卡片，左侧加载图标使用与主 Agent 左下角运行时相同的点状加载动画；审查结束时用同一个 `review_id` 原地更新为最终结果；暂停或中断会显示 `PAUSED` / `INTERRUPTED`，不会一直停留在加载状态。
- 每次审查只使用当前主对话和本轮回合材料，不读取或拼接以前的审查结果，保证审查相互独立。
- 审查失败、暂停或中断的卡片右上角提供 `Resume` 图标，重新发起一次独立的最近回合审查；这是显式用户操作，不受 `Auto Review` 开关影响，也不改变开关状态。它不同于主 Agent 的 Retry：主 Agent 重试是在当前会话结果上继续/重跑，而审查的 Resume 是恢复审查流程，但不复用旧审查会话。
- `Auto Review` 关闭时，问答结束不会自动产生审查，也没有从无到有手动发起审查的入口；已有审查卡片仍可停止或 Resume。
- 每个决定都显示一张 `ReviewOutcomeCard`，使用鲜艳的直角填充卡片：完成绿色、继续蓝色、需要用户橙色、受阻红色、失败洋红色；审查中使用紫色，暂停/中断使用灰色。
- `continue` 的 `next_prompt` 以 Reviewer instruction 气泡进入主会话，同时进入主 Agent 上下文；该气泡是用户消息的 Reviewer 变体，并与开发者气泡区分。其余审查内容不进入主 Agent 上下文。
- `Open Thread as Markdown` 将 Reviewer 消息导出为 `## Review Agent`，不会伪装成开发者消息。
- 每张卡片都有 **View review session**；审查中显示 **View live review session**，打开审查 Agent 自己的完整历史，包括思考、工具调用、工具结果、正文和结构化 `submit_review` 调用。

## 实现边界

- 审查 Agent 是独立的原生审查会话，使用 `review_system_prompt.hbs` 和默认 `Ask` Profile；它不是 `spawn_agent` 子代理。
- `submit_review` 是审查会话的终态工具。主控制器只读取该工具的结构化输入，不从自然语言或 Markdown 中猜测决定。
- 审查会话和主会话分别持久化。审查历史不会进入主 Agent 模型上下文；主会话只保留 `next_prompt` 消息和 UI 审查卡片。审查会话中主对话历史作为隐藏上下文注入，审查提示词（在主 composer 上方编辑）以及 `needs_user` 的开发者回答显示为用户气泡。
- 主线程删除会级联删除审查会话。自动审查开关和审查提示词会持久化；Profile 的内部字段保留但不提供 UI 入口。重启后不会重放未完成的审查循环。分支切换、回退或 transcript 重建会清理当前审查会话，下一次完成的回合使用新的审查会话。
- 审查 Agent 默认使用 `Ask`，当前不提供 Profile 选择入口。Profile 只决定工具暴露，不替代全局工具权限；需要严格只读时可使用一个只启用读工具和 `submit_review` 的专用 Profile。
- 一个自动审查运行最多连续推进 24 轮；达到上限会关闭模式，重新启用可开始新的审查会话。
- 审查基于当前活动分支的可见历史；隐藏 thinking 和兄弟分支不会发送，工具输出以有界摘录进入审查材料。
