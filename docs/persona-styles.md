# 可选的分层人格（离线开发）

功能默认关闭；本次不改变线上人格、配置或管理台，也不自动迁移文件。
关闭时继续原样使用已有 `persona_files`、`IDENTITY.md` 和 `SOUL.md` / 内联 Soul。
开启前必须由用户确认拆分预览，并自行提供以下私有文件：

- `persona/IDENTITY.md`：保留真实现有名字与 AI 身份。
- `persona/SOUL_CORE.md`：判断、诚实、关心、察言观色与专业质量；轻松表达、铺垫和接梗进入模式文件。
- `persona/styles/<id>.md`：表达方式与认真时的口吻。只注入当前模式；参与模式仍只决定是否接话。

目录须为当前用户所有、权限 `0700`，文件权限 `0600`；不接受符号链接。
核心文件及每个模式最多 16 KiB，最多 24 个模式。缺失或无效配置明确失败，
不会退回默认人格。已有群档案 `style` 必须先显式迁移或清空，避免两套语气叠加。
本功能不生成假想成员关系，也不生成真实聊天式 few-shot；示例待用户提供。

模式采用 `+++` 包围的 TOML 头部及 Markdown 正文。头部严格接受：
`schema_version = 1`、`id`、`name`、`warmth`、`teasing`、`cuteness`、`verbosity`、
`initiative`、`sticker_styles`，以及可选的 `activation`（简短确认语）。
五个维度取 0–4；`id` 与文件名一致，只含小写字母、数字、`_`、`-`，最多 32 字节。
名称唯一、无空白，最多 40 字；表情风格须引用已有 taxonomy。
正文必须具有非空的 `# 表达方式` 和 `# 认真时怎么说` 段落。
`verbosity` 不限制专业答案深度；`initiative` 不改变 Jev 参与决策。
技术话题可以轻松且专业，难过、冲突或明确要求认真时才收敛玩笑。

配置位于 `[persona_styles]`：`enabled = false`（默认）、`default_style_id`、
`timezone = "UTC"`；`switchers` 按 `group:<平台ID>` / `private:<平台ID>` 分别列出
有权切换已安装模式的稳定成员 ID。它不继承命令管理员权限，不关联昵称，
也不赋予编辑文件、管理凭据、开放工具或修改参与模式的权限。
