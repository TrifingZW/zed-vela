# Zed Vela

Zed Vela 是 Zed 编辑器的一个分支，具有树图上下文管理，独立的 LLM 提供商面板等特性，并积极保持与官方上游同步.

## 特性

- 精简系统提示词
- 将所有 Border 改为 2px
- 更紧凑的工具栏
- 构建配置设为最优，同时编译时长最长
- 更改品牌为 Zed Vela
- 树图上下文管理
- 独立的 LLM 提供商配置面板
- 独立的模型参数覆盖面板，可在不替换提供商配置的情况下覆盖上下文窗口、输入上限与输出上限
- 支持多个相同提供商
- 发送按钮旁提供重试按钮，Agent 空闲时可重试上一回合，无需重新输入提示词
- [自动调度（Auto Dispatch）](./docs/vela-auto-dispatch.md)：原生主代理自然结束回合后，独立的调度代理只读核对进度，决定继续、提问、完成或报告受阻
- Agent 模式

## 行为

### Agent 模式

- 进入 Agent 模式后工作区的编辑器、项目面板与停靠区不再渲染，只保留 Agent 面板与线程侧栏

### 自动调度

适合按已确认的方案或路线图分阶段推进。若还在比较方案，或每一步都要亲自确认，使用普通对话即可。

1. 在原生 Agent 主会话的 `Follow` 旁开启 `Auto Dispatch`。在主输入框写清目标、授权范围和停止条件；上方的 `Auto Dispatch Prompt` 可选，只补充推进规则。
2. 主回合自然结束后，主模型生成调度简报，调度代理在独立会话中核对进度。主会话卡片显示结果；只有 `continue` 能派发一条署名的 `Dispatch Instruction`，让主代理继续工作。
3. 关闭开关只影响后续回合。要中断当前调度，点最新卡片的 `Stop Dispatch`；目标仍有效且未派发时，可用 `Resume Dispatch` 重新调度。指令已被接收则需停止主代理。

简报和调度会增加模型请求。详见[使用示例、卡片与费用](./docs/vela-auto-dispatch.md)。

### 与官方 Zed 混用

与官方 Zed 混用时，请留意以下数据归属：

- 用户目录未改名（Windows 下为 `%APPDATA%\Zed` 与 `%LOCALAPPDATA%\Zed`），settings.json、键位、线程数据库、扩展与语言服务器均与官方共用
- 单实例互斥锁与更新通道相互独立，两版可以同时运行，但会并发写同一批文件，以最后写入者为准
- 自动更新已关闭：官方更新源只提供上游 Zed 的安装包，更新需自行重新构建并安装 Zed Vela
- 安装包与资源管理器右键菜单使用独立的 AppId、Appx 标识与 COM CLSID，不会顶替官方 Zed 的安装记录或右键菜单
- 树状上下文仅 Vela 读写；官方版本保存同一线程时会丢弃分支结构，只保留当前分支
- 兼容提供商的 API Key 按提供商名称独立保存，与官方按 URL 保存的密钥互不覆盖；旧密钥首次加载时自动迁移，在 Vela 中重置则会连带清理旧条目
- 如需完全隔离，可用 `--user-data-dir` 指定独立的数据目录

## 开发

- [在 macOS 上构建](./docs/src/development/macos.md)
- [在 Linux 上构建](./docs/src/development/linux.md)
- [在 Windows 上构建](./docs/src/development/windows.md)

## 许可

Zed Vela 源自 Zed，源代码主要遵循 GPL-3.0-or-later，部分标注为 Apache-2.0 的组件以其标注为准。感谢 Zed Industries 与开源社区的每一份馈赠。
