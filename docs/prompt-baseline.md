# 离线模型输入基线

阶段 0 只测量，不改变规则注入、人格、参与决策或模型路由。

离线测试 `social::runtime::prompt_baseline` 渲染六种合成的 `mode-3` 群请求：纯文字、图片、语音转写、引用、长任务、开启表情包。样本使用内置默认 Identity / Soul、虚构群档案、临时空记忆库和虚构成员，不读取部署配置、聊天存档或账号认证。文字与表情样本的请求相同，只有表情开关不同；其他样本也关闭表情以隔离变量。这不是线上配置的重现。

工具复用生产的 prompt 构造、记忆追加、worker 尾部、图片缓存/绑定、输出 schema、工具定义及协议序列化。图片是一个有效的 1×1 PNG，预填临时缓存，不发起下载；合成地址也不在远程下载白名单内。为使离线结果可复现，只把 `context_snapshot_at` 和暂存图片的剩余秒数归一化为固定值。

从仓库根目录执行普通离线断言：

```bash
mamba run -n clawmingle-dev cargo test --lib social::runtime::prompt_baseline::synthetic_baseline_covers_real_prompt_and_wire_fields
```

完整导出需明确指定**本 worktree 下、被 Git 忽略且尚不存在的 `.local/` 子目录**：

```bash
CLAWMINGLE_BASELINE_OUTPUT="$PWD/.local/prompt-baseline-first" \
  mamba run -n clawmingle-dev cargo test --lib \
  social::runtime::prompt_baseline::export_synthetic_prompt_baseline \
  -- --exact --ignored --nocapture
```

共享机器遵守 [开发检查](development.md) 的编译并行度；已有集中 `CARGO_TARGET_DIR` 时复用它，不在多个 worktree 同时编译。此测试不会启动机器人、Jev、Codex app-server、浏览器或外部网络。`--ignored` 只指定上述精确测试，不能用于运行全部真实集成测试。

每个样本导出完整应用 prompt、`thread/start` 的动态工具字段、`turn/start` 的应用输入字段；`measurements.json` 包括 UTF-8 字节数、Unicode 字符数及 `input_budget::estimate` 的估算 token 数。文件只写入上述本地目录，权限为 `0600`；不会覆盖已有导出。

分段是最终 prompt 的互不重叠字节区间，包含主体、每项 POLICY、Identity、Soul、群档案、记忆、表情策略、上下文和图像说明；无法归入具名段的连接文字单列。断言按顺序重组必须等于最终 prompt，字节/字符总和必须相同。估算器对 ASCII 字节数除以四后向上取整，再加非 ASCII 字符数，因此各段估算之和可能略大于整体；总数重新对完整文本计算。

动态工具计量区分两个集合：

- prompt 预算读取的配置工具定义；
- `thread/start.dynamicTools` 实际使用的集合：先经过 worker 的群/私聊、交互及表情开关筛选，再移除已经由原生环境提供的 `workspace_exec` 等包装工具。

工具逐项的 JSON 统计不含 namespace/数组标点；`dynamic_tools_wire` 给出包含这些开销的完整字段值。传输 JSON 的转义和 base64 另列为 `transport_only`，不能再加到应用文本总数中。

本工具完整测量的是**本应用生成的输入部分**，无法离线得到 Codex 内置 system/developer 指令、原生工具与 MCP schema、原生环境注册、后来按需加载的 Skills、历史/工具往返、图片 tokenizer 成本或提供商真实计费与缓存 token。图像数量和 data URL 字节数不等于图片 token。线上日志里的 input/cached/output 是另一种观测口径，比较时必须保留这些差异。

## 部署日志的只读聚合

`scripts/runtime_baseline.py` 不调用模型、不发送消息、不改动配置。明确提供机器人的独立数据目录和带时区的起止时间，输出只能是本仓库被忽略的 `.local/` 下的新文件，不覆盖已有结果：

```bash
python3 -B scripts/test_runtime_baseline.py
python3 -B scripts/runtime_baseline.py \
  --data-dir /absolute/path/to/bot-data \
  --since 2026-10-27T00:00:00+08:00 \
  --until 2026-11-03T00:00:00+08:00 \
  --output "$PWD/.local/runtime-baseline.json"
```

日期只是示例，应指定实际要比较的窗口。默认统计群聊；私聊仅读取消息序号、作者和原始时间的最小身份索引，防止把私聊的同序号消息误归到群聊。显式添加 `--include-private` 才将私聊也纳入指标，报告会标出混合范围。不同范围的报告不要直接比较。

统计工具以只读方式打开历史 SQLite，仅读取 `originator=clawmingle` 的机器人 rollout。按来源消息序号、成员别名与可用的原始时间关联会话；归属不明的回合单列并排除。子代理独立统计，不叠加到主回合。闲聊以历史 `current_request.style == chat` 作为测量代理，并排除输入快照中 `task_interaction.long_task_selected == true` 的回合；输入后才转为长任务的情况仍可能混入。这不是真实场景标签，也不改变生产参与判断或模型路由。

token 来自按唯一 `response_id` 去重的 `token_usage_record.usage`；累计 `token_count` 通知不求和，缺失或冲突的数据单列。input 已含 cached，二者不能再次相加。整回合输入是多次模型响应输入的累计，不能当成上下文窗口大小；记录的模型响应数也不包含不可见的失败重试。

报告另外提供逐 response 和每回合首个已记录 response 的输入/缓存/输出分布。后者按日志时间排序、同时间按文件顺序，日志截断时未必是真正首次模型请求，须保留这个限定。

工具计数只使用去重的结构化 `DynamicToolCall` 完成事件，不解析或执行模型生成的代码。报告区分工具调用、工具成功与历史中 QQ 已确认送达的表情。`send` 成功通常只表示进入发送队列；它不等于最终投递成功。旧日志缺少结构化工具事件时，观察到的调用率可能偏低，须同时查看覆盖率。

search/send 同回合共现比例与“search 之后成功 send”的比例分开统计；后者要求记录顺序在 search 之后且 `success=true`，也仍只是工具侧转换率。

素材库存是运行统计时的当前快照，不能反推窗口内每天的库存；风格与情绪允许一张素材有多个标签。纯图片消息可能包含截图，静默比例不能当成表情漏回率。输出仅含固定标签和聚合数字，文件权限 `0600`；底层读取错误也只输出固定错误码。真实日志、聊天、身份、素材、评测样本与聚合报告均不应进入 Git。
