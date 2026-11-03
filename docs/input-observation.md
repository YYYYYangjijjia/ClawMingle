# 条件输入上线观察

本工具只读聚合机器人独立数据，不调用模型、修改配置、发送消息或创建定时任务。
既有 token 定义见 [运行基线](prompt-baseline.md)。报告继续保留首次已记录 response、
逐 response、整回合累计三种口径；input 包含 cached，不得再相加。新增均值、
逐 response 序号分布和已完成原生回合耗时，后者不是用户端完整响应延迟。

## 固定窗口和目标群

部署时分别记录带时区的两个时刻：

- **Tc**：切换到新策略的时刻，旧策略基线结束于此。
- **T0**：刻意场景验证结束、开始自然观察的时刻，必须不早于 Tc。

排除 `[Tc,T0)`。T0 后不再做刻意场景测试，保持模型、工具、表情库、人格、
回答规则和参与策略不变；这些约束由部署私有记录核对，统计脚本不会假称已验证。
本机以权限 `0600` 的文件保存唯一目标群 ID，使用文件参数选择 cohort，
避免把 ID 写进命令、报告或 Git。不要以删去其他群的身份索引代替筛选：
跨群和私聊的消息序号碰撞仍必须判为归属不明。

部署后调用一次即可检查并生成前后报告：

```bash
python3 -B scripts/check_input_observation.py \
  --data-dir /absolute/path/to/bot-data \
  --group-id-file /absolute/private/path/observation-group \
  --cutover 2026-11-03T10:00:00+08:00 \
  --observation-start 2026-11-03T10:30:00+08:00 \
  --now 2026-11-06T10:30:00+08:00 \
  --output "$PWD/.local/input-observation-day3.json"
```

时刻只是示例。输出必须是当前工作树忽略的 `.local/` 下尚不存在的文件，权限为
`0600`。不覆盖旧报告。一次调用没有任何后台任务；调用者负责安排下一次检查。

- 少于 3 天，即使样本够也为 `waiting`。
- 至少 3 天且目标群闲聊代理原生回合达到 40，返回 `ready`。
- 样本不足时继续，最多观察 7 天；届时返回 `deadline_insufficient` 并生成终报。
- 迟于第 7 天调用时，后窗仍截止 T0+7 天，不继续扩窗。
- 前窗始终为 `[Tc−后窗长度,Tc)`，后窗为 `[T0,本次截止时刻)`。
- 收到终态后停止后续检查并保留该窗口，不能为改善数字反复改变截止日期。

`ready` 只表示时间和样本门槛达到，不代表质量提升、文档样本充足或日志完整。
闲聊沿用 `current_request.style == chat` 且未观察到长任务标志的代理定义；
没有该分类证据的合批单列 `batch_chat`，不计入 40 回合。子代理独立列出，
不与根回合累加。归属不明、未完成或缺失 usage 的回合保留覆盖率信息。
按原生回合开始时间选窗，结束边界后的记录不计入；边界回合可能只有部分记录。
不同任务构成的自然前后窗口不是随机 A/B。

独立聚合时也可加 `runtime_baseline.py --group-id-file ...`；该参数不能和
`--include-private` 同用。图片静默及表情投递指标也按目标群过滤，表情库仍是
当前共享快照，不会被误标成窗口历史库存。

## 匿名观测协议 v1

宿主在 `data/runtime/input-observation.jsonl` 写入 JSONL。本文件没有群／用户 ID、
正文、原始参数、文档标题、链接或文件路径。关联键是原生标识 UTF-8 字节的 SHA1
小写 40 位十六进制摘要，仅用于日志关联，不参与认证或权限判断；最终报告也不输出键。

所有事件字段：`schema_version=1`、`event`、`at_ms`、`thread_key`、`turn_key`。
`thread_key=SHA1(thread_id)`，`turn_key=SHA1(turn_id)`。

| event | 额外字段 |
| --- | --- |
| `policy` | `source=turn\|steer`、`revision`、`policy_version=1`、`conditional`、`documents_declared`、`documents_relevant`、`instructions=new\|retained\|absent\|unknown` |
| `document_tool` | `call_key=SHA1(thread_id+":"+call_id)`、白名单 `action`、`result=success\|failure\|unknown`、`instructions_before=present\|absent\|unknown`、`instructions_returned`、`policy_revision`、`documents_relevant` |

三个 policy 开关和 `instructions_returned` 是布尔值。tool 的 `policy_revision`
和 `documents_relevant` 可以为 null，表示没有可用的调用前规则记录。
缺失或不合法的 action 由宿主统一输出固定值 `other`，不得保留原始 action。
版本号、revision 和时间只接受整数，不能用布尔或浮点值代替。
回合准备和预算重建不能重复计作开始；policy 仅在实际开始或 steer ACK 后记录。
`retained` 只表示经验证的完整政策保留。tool 在授权后、执行前捕获说明状态、
相关性和政策 revision，执行结束再记录结果，避免把执行期间收到的新 steer
误当作调用时已有规则。子代理没有自己的 policy 时记 unknown/null，不借根回合
记录断言它已收到完整说明。成功返回完整说明仅证明提供，不证明模型实际消费。

policy 按 `(thread_key,turn_key,source,revision)` 去重；tool 按
`(thread_key,call_key)` 去重。重复事实保留最早时间；冲突事件排除并报告覆盖率。
未来未知版本、非法枚举和过大记录不参与指标；未定义字段不会进入报告。
观测事件必须与 rollout 中的同一原生 thread/turn 关联后才进入目标群数据。

## 文档补读口径

rollout 的 `group_documents_actions` 提供所有白名单动作计数，包括 status。
宿主观测单独给出调用前规则状态；两份计数是交叉证据，**不能相加**。
缺少共享逐调用关联时，两份 status 数量的差值仅是缺失观测的下界。
文件缺失时宿主指标为 null，不当成零；文件存在但无记录也必须结合覆盖率阅读。

报告分别统计：

- status 总数、成功／失败／结果未知、涉及回合数；
- 调用前规则已提供、确定缺失、未知三类 status；
- 每个原生回合首次成功返回完整说明且此前确定缺失的补读；
- 其中调用前政策确认为 conditional、声明了文档工具、相关性未命中的候选回合；
- 同回合后续重复 status；它与前述说明状态分类重叠，不另加进总数；
- conditional 文档工具声明回合数、初始完整说明缺失回合数，以及后者中出现补读的比例。

“补读”和“未命中候选”都不是语义漏判。正常查配置也可能取回完整说明；
已经提供说明时调用 status 也不能仅凭此认定其目的。`semantic_review` 初始明确为
`not_performed`，确认漏判／正常查询／信息不足均为 null。后续由获授权的本地复核
核对候选请求与后续动作，报告只给分类计数，不导出正文。没有调用 status 的漏判
不会被本指标发现，因此不能由零补读推断总体漏判率为零。

## 离线验证

```bash
python3 -B scripts/test_runtime_baseline.py
```

测试仅使用临时 SQLite、虚构消息和匿名事件，覆盖 group cohort、碰撞保护、
缺失／重复／冲突记录、调用中 steer 更新、合批、子代理以及 3 天／40 回合／7 天边界。
