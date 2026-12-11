> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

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
- 自动审查模式：主 Agent 每轮结束后由独立审查 Agent 验证，并按结果继续、请求用户或结束
- Agent 模式

## 行为

### Agent 模式

- 进入 Agent 模式后工作区的编辑器、项目面板与停靠区不再渲染，只保留 Agent 面板与线程侧栏

### 自动审查模式

- 在 `Follow` 按钮旁启用；开关只控制后续自动审查，不启动或中断当前审查；默认使用 Ask Profile，开启后主输入框上方出现审查提示词缓冲区；审查结果以直角彩色卡片显示在上下文区
- `continue` 的下一步作为审查者署名的消息进入主会话，审查 Agent 的思考、工具调用和完整历史保存在独立审查会话中
- 审查中或等待用户回答时，审查卡片右上角提供 `Stop`；失败、暂停或中断后可 `Resume` 重新发起独立审查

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
