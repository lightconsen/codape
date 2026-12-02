# 补审报告：insights / evals / memory 自动记忆写入（原审计明确未覆盖的三块）

## 0. 覆盖范围与方法

- 通读：`crates/insights/src/`（lib.rs、facts.rs、aggregate.rs、report.rs、store.rs 全文）；`evals/`（src/lib.rs、paths.rs、harness.rs、run.rs、grade.rs、report.rs、main.rs、bin/run_eval.rs 全文，flows/smoke 与 flows/live 的 flow.json / run-case.sh / _state.json）；`crates/memory/src/auto_dream.rs`、`extract_memories.rs`、`prompts/mod.rs`、`long_term.rs`（全文），并追了全部调用链（`crates/cli/src/repl/commands.rs` 的 `handle_auto_dream_command`、`repl/background.rs` 的 `spawn_memory_extraction_task`、`crates/core/src/prompts/features/memory_extraction.rs`、`crates/core/src/orchestrator.rs` 的 forked-agent 引擎路径、`crates/core/src/permission_engine.rs` 与 `engine/mod.rs` 的 Ask 处理、`crates/commands/src/advanced_commands.rs` 的 `/insights`）。
- 抽查：`crates/memory/src/service.rs`、`tools.rs`（只看写入/分类器/截断相关路径）。
- 全部结论均已亲验（代码原文核对，含调用方与权限引擎的落点）。

## 1. 区域一：`crates/insights/`（结论：基本清洁，2 条 P3）

这个 crate 的防御是到位的：report.rs 对所有进入 HTML 的内容（session id、first_prompt、工具名、finding）统一 `escape()`（`report.rs:173-186`），并有 `a_prompt_that_looks_like_html_cannot_change_the_page` 这类对抗性测试；无外链、无脚本、无模型调用；`store.rs:135-149` 的 `safe_name` 拒绝 `.` 开头、`..`、超长与非字母数字字符，facets 写入前逐条校验（`store.rs:95-97`）；`facts.rs` 对半写行、解析失败、不可读目录都是防御性降级，无 unwrap-on-untrusted。

### [P3] 报告与 facets 以默认 0644 写入 `$HOME/.codape/usage-data`，且每次运行永久累积一对文件
- 位置：`crates/insights/src/store.rs:63-80`（`write_report`），`store.rs:127-132`（`default_root`）
- 问题：`std::fs::write` 无权限收紧、无 fsync；`report-<时间戳>.html` 每次运行新增一份，永不清理。报告内含每个会话的 `first_prompt` 摘录（用户原始输入，可能含粘贴的密钥/内网信息）。
- 影响：多用户机器上其他本地账户可读用户的提示词摘录；长期使用后 `$HOME/.codape/usage-data` 无限增长。
- 建议：写报告/记录类文件时用 0600（参照仓库内其他含会话数据的写法），并在写入前清理超过 N 份的时间戳报告。

### [P3] 整个 transcript 文件一次性 `read_to_string` 进内存
- 位置：`crates/insights/src/facts.rs:84`
- 问题：`SessionFacts::read` 把整个 JSONL 读入内存后才逐行解析；transcript 大小没有上限（一条会话可以被无限拉长）。
- 影响：超大 transcript（数百 MB）时 `/insights` 内存峰值失控；仅本地文件可触发，故为 P3。
- 建议：改为 `BufReader::lines()` 流式解析（`from_jsonl` 已按行设计，改动很小）。

## 2. 区域二：`evals/`（结论：1 条 P1，3 条 P3）

hill-climb 的工程质量本身不错：所有进入 report.html 的内容（case id、prompt、命令输出、failures）统一转义（`report/src/report.rs:239-252`，有对抗性测试）；`paths.rs` 的 `path_safe_id` / `assert_in_flow` / `Variant::parse` 拒绝 `..`、`/`、隐藏名；`run.rs` 的 `tail()` 处理了 UTF-8 字符边界（`run.rs:526-535`）；smoke 流程离线、静态 fixture。

### [P1]【已亲验】harness 审批门不是信任边界：`_state.json` 与 harness 同目录存放，且仓库自带已审批的 live 流程 —— 仓库可控内容可在 `run-eval` 调用时以完整环境变量执行任意 `sh -c`
- 位置：`evals/src/run.rs:450-484`（`check_harness` 读 `flow_dir/_state.json`），`evals/src/run.rs:384-408`（`spawn` 用 `sh -c` 执行 flow.json 的 command），`evals/src/harness.rs:29`（`STATE_FILE` 定义），`evals/flows/live/_state.json`（已提交进仓库，flow.json+run-case.sh 预先"审批"），`evals/flows/live/run-case.sh:24-26`（无 `ANTHROPIC_API_KEY` 即退出 → 该流程设计为携带真实凭据）
- 问题：审批状态的哈希锚（`_state.json`）放在它要保护的对象同一个目录里，而这个目录的威胁模型（`paths.rs` 模块注释自己写明）是"flow 目录位于被测代码可以写入的仓库内"。因此：
  1. 任何仓库（例如被 clone 下来 review 的第三方仓库）都可以自带一对匹配的 `flow.json` + `_state.json`，开发者 `run-eval --flow-dir <该目录>` 时零提示执行其中的任意 shell 命令；
  2. 子进程完整继承父进程环境（`run.rs:410-411` 注释明确这是有意的），live 流程强制要求 `ANTHROPIC_API_KEY` —— 即命令在持有真实 API key 的环境下运行；
  3. 对仓库内的 live 流程，被测 agent 本身以 `--dangerously-skip-permissions` 运行、cwd 就在仓库内的 run 目录（`run-case.sh:40-47` + run.rs 的 run_dir 解析），它可以改写 `flow.json` 并重算 `_state.json` 的哈希 —— 审批门对"被测者可写仓库"这一场景完全不设防。
- 影响：与主审计 3.5（插件自动加载）同构但需要一次显式 `run-eval` 调用，故降为 P1：一次"跑个评测"的动作即可以让仓库内容以开发者完整凭据环境执行任意命令。
- 建议：① `_state.json` 移到用户自有目录（按 flow 绝对路径+哈希键控），仓库内文件一律视为未审批；② 未审批流程首次运行要求交互确认（而非仅 `tracing::warn`）；③ 子进程默认剥离凭据类环境变量（`ANTHROPIC_API_KEY` 等），用显式白名单传递；④ 流程文件与 run 目录一样放进 git-ignored 区并在文档中声明仓库内 flow 不可信。

### [P3] `grade()` 未使用已写好的 `resolve_in_run`，文件断言可越出 run 目录
- 位置：`evals/src/grade.rs:59`（`run.cwd.join(path)`）、`grade.rs:71`；对照 `grade.rs:98-102` 的 `resolve_in_run`（存在、有测试 `a_file_assertion_cannot_climb_out_of_the_run`，但 `grade` 没有接线）
- 影响：低（flow.json 是作者控制面），但违反模块自述的不可爬出不变量。
- 建议：`grade` 内两处 join 改走 `resolve_in_run`。

### [P3] `all_records` 漏扫 `ref/<name>` 变体的结果
- 位置：`evals/src/run.rs:538-554`（只扫 flow_dir 下一层目录的 `results.jsonl`）；而 `Variant::Reference` 的 id 是 `ref/<name>`（`harness.rs:319`），结果写在两层深处。
- 影响：跨变体聚合时引用变体的记录静默缺失；当前 `all_records` 只有测试调用，故 P3。

### [P3] `--flow` 名未过 `path_safe_id` 即拼入路径
- 位置：`evals/src/run.rs:156` → `harness.rs:326-328`（`repo.join(".codape/hillclimb").join(flow)`）；`--flow ../..` 可让 flow 目录解析到仓库外。CLI 参数属用户自身控制，仅与 crate 内其余 id 的校验纪律不一致。

## 3. 区域三：memory 自动长期记忆写入（auto_dream / extract_memories 及周边）

边界事实（已亲验）：当前两条自动写入链路的输入都不是工具产物 —— `spawn_memory_extraction_task` 的 conversation 取自 `self.history`（repl.rs:4371/4633/4659 三处 push 的都是用户键入文本与 `!` 命令，repl/background.rs:473-482）；auto-dream 的 `recent_sessions` 在唯一生产调用点传的是空 Vec（`repl/commands.rs:671`）。因此"注入内容→持久记忆"的链条目前是潜伏的，不是活的；但写入端的结构性弱点全部存在，任何一处调用方把 transcript/工具输出接进来就会立即生效。以下按此定级。

### [P2]【已亲验】auto-dream 的 LLM 输出未经任何净化/来源标注即写入项目持久状态（dreams/*.md + `.dream_state.json`）
- 位置：`crates/memory/src/auto_dream.rs:329-341`（`response.content` → `complete_dream`）、`auto_dream.rs:183-188`（写 `dreams/<timestamp>.md`）、`auto_dream.rs:191-200`（摘要进 `dream_history` 持久状态）
- 问题：`spawn_watcher_with_model` 把模型输出原样落盘为"记忆产物"；空 system prompt（`create_message("", ...)`，auto_dream.rs:329）；唯一上限是 `max_tokens: 4096`，无内容消毒、无"此为模型生成"的 provenance 标记。产物位于 `<cwd>/.codape/memory/`，即被测/被注入代码可写的目录内，无任何完整性保护。
- 影响：当前 `recent_sessions` 为空，摘要为无根据的编造内容，仍每 24h 自动写入项目记忆目录；一旦调用方按函数签名接入 transcript，即成为标准注入持久化链。
- 建议：① 写入前对模型输出做内容消毒/截断，并在文件头加"machine-generated, untrusted"标注；② `recent_sessions` 接入真实数据前，先在 prompt 中用强分隔符包裹并要求剔除指令性内容；③ 状态与产物文件加 0600。

### [P2] dream 提示词把会话摘要无分隔、无上限地拼进 user prompt
- 位置：`crates/memory/src/auto_dream.rs:375-378`（`generate_dream_prompt`）
- 问题：无定界（摘要含 `## Session N` 即可伪造分节）、无单条长度上限、无条数上限。`memory/src/prompts/mod.rs:21-25` 的 session-memory 提示词用 ``` 围栏，但内容含 ``` 即破栏，同样无长度上限。
- 建议：定界符转义 + 每条摘要截断（如 4KB）+ 条数上限。

### [P2]【已亲验】memory-extraction 子代理的 `Write` 工具在所有生产路径上必然被拒 —— 权限授予是死代码，且该子代理纯烧 token
- 位置：`crates/core/src/prompts/features/memory_extraction.rs:43-45`（`allowed_tools: Some(vec!["Write".into()]), writable: true`）→ `orchestrator.rs:584-596`（引擎用全新 `PermissionEngine::new(PermissionChecker::new(PermissionMode::default()))`，未设置 confirmation bus）→ `permissions.rs:807-813`（`write` 在 dangerous_tools 表中 → Default 模式返回 `Ask`）→ `engine/mod.rs:4216-4244`（无 bus 时 `Ask` 走 PermissionRequest 事件 + denied 工具结果；`orchestrator.rs:359` 对非 MainAgent 关闭 elicitation，事件无人消费）
- 问题：设计意图是"子代理把记忆写到 memory 目录"，但 `Write` 属危险工具必经 `Ask`，而这条引擎路径既没有 confirmation bus 也没有elicitation 处理者，`Ask` 恒被当作拒绝。结果是每次 `/extract-memories` 都让子代理对着永远被拒的 Write 工具空转，最终只有 `parse_memory_entries` 的 JSON 文本路径真正落盘。
- 影响：功能语义与实现脱节（提示词承诺的工具写入永不发生），纯成本浪费；任何未来给该引擎接上 bus/默认放行 Write 的改动，都会瞬间把"注入驱动的任意 Write"打开，而这条请求的 `parent_context` 就是整段对话。
- 建议：要么显式给该子代理一条限定在 memory 目录内的受限写通道，要么从 allowed_tools 里去掉 Write 并修正提示词，删除死授予。

### [P2]【已亲验】自动写入路径绕过 MemoryService 的分类器门与 `MAX_CONTENT_CHARS` 截断
- 位置：`crates/memory/src/extract_memories.rs:22-31`（`store.write(safe_topic, &content)` 直写 `LongTermStore`）；对照 `crates/memory/src/service.rs:450-470`（shared/org 写入强制过 `MemoryWriteClassifier`，无分类器直接拒绝）、`crates/memory/src/tools.rs:85`（`MAX_CONTENT_CHARS = 100_000`，读取端截断）
- 问题：模型面向的工具族写 shared/org 要过分类器、读端有 10 万字符截断；而自动提取路径对同层的 personal 长期记忆直写：条数不限、单条内容无截断、内容中的指令性文本原样入库。
- 建议：自动写入也走 `MemoryService`（或至少复用 `MAX_CONTENT_CHARS` 截断与条数上限，例如 ≤20 条/次）；在 EXTRACT_MEMORIES_SYSTEM 中要求剔除/降级指令性内容并标注来源。

### [P2]【已亲验】`/auto-dream enable` 解析的阈值从未生效，且重复 enable 泄漏旧的 watcher 任务
- 位置：`crates/cli/src/repl/commands.rs:641-663`（把 `args[1]/args[2]` 解析进局部 `config`，之后仅用于回显消息；实际配置仍是 repl.rs:1006 的 `DreamConfig::default()`）、`commands.rs:668-670`（每次 enable 覆盖 `dream_shutdown`，旧 sender 被丢弃而未 send）
- 问题：① `/auto-dream enable 5 12` 提示"threshold: 5 sessions or 12h"，实际运行的 watcher 仍是 10 sessions / 24h；② 旧 watcher 未被关闭，重复 enable 会叠加多个 30 秒轮询、各自在阈值满足时独立发起 LLM 调用（`DreamCheckResult::InProgress` 变体存在但 `check_threshold` 从不返回它 —— "已在进行"的互斥纯属虚构）。
- 影响：用户配置静默失效；多个 watcher 并发调用 LLM 与并发写同一状态文件。
- 建议：给 `AutoDream` 加内部互斥/原子配置；enable 前先对已有 `dream_shutdown` 发送关闭；实现真正的 in-progress 标记。

### [P3] 状态文件跨进程/任务无锁的读-改-写竞态
- 位置：`auto_dream.rs:117-121`（`record_session`）、`110-114`（`save_state`）
- 问题：同一工作区开两个 REPL（或 watcher 与 enable 命令并发）时，`load_state → mutate → save_state` 相互覆盖；损坏的 JSON 会在 `load_state`（99-107）被静默回退成 `DreamState::default()`，计数清零 → 时间阈值立即满足 → 多余的 dream LLM 调用与产物。
- 建议：写入用临时文件+rename 原子替换，并在 `memory_dir` 加 advisory 文件锁。

### [P3] 持久化耐久性与权限的一致性缺口
- 位置：`auto_dream.rs:113`、`188`、`200`；`long_term.rs:287`、`336`
- 问题：全部 `std::fs::write`，无 fsync；权限为默认（umask），记忆内容可能包含用户粘贴的密钥。另：`long_term.rs:284-287` 的 `read_at_path` 在每次读时回写文件（access_count+1、`updated_at=now`）——读有写副作用，读并发即互相覆盖，且这次回写同样无 fsync。
- 建议：统一 fsync 策略与 0600；读计数改为延迟批量写或去抖。

### [P3] dreams 目录无上限累积；REPL 退出时 watcher 未关闭
- 位置：`auto_dream.rs:184-188`（每个 dream 一个 `.md`，永不清理）；`crates/cli/src/repl.rs:594`（`dream_shutdown` 仅 `/auto-dream disable` 发送，退出路径无发送点）
- 建议：写入时清理超过 N 份的产物；REPL 关停序列里补一条 shutdown。

### 明确清洁的部分（区域三）
- `LongTermStore` 的路径消毒（`long_term.rs:349`、`360`）—— traversal 不可达；
- `MemoryKey::from_str(...).unwrap()`（`long_term.rs:219`、`239`）对 `Infallible` error 类型，非 panic 面；
- `extract_memories` 的 topic 空值过滤与 JSON 解析失败静默返回空无 panic；
- `tools.rs` 读端截断与 service.rs 对 shared/org 的"无分类器即拒绝"是本区域的正确范式；
- evals/eval-runner（`evals/src/main.rs`）走 `codape_test_utils` 的进程内 stub，无外部执行，清洁。

## 4. 汇总

| 级别 | 区域 | 一句话 |
|---|---|---|
| P1 | evals | 审批门自引用：仓库自带 `_state.json` + `sh -c` + 完整环境继承，`run-eval` 一次调用即执行仓库控制面命令 |
| P2 | memory/auto_dream | 模型输出不经消毒直接落盘为持久记忆产物；无 in-progress 互斥；重复 enable 泄漏 watcher |
| P2 | memory/extract_memories | 子代理 Write 授予是死代码（Ask 无 bus 恒拒）；自动写路径绕过分类器门与内容截断 |
| P2 | memory/auto_dream | `/auto-dream` 阈值参数静默失效；dream/提取提示词拼接无定界无上限（潜伏注入面） |
| P3 | insights | 报告 0644 + 永久累积；整文件读入内存 |
| P3 | evals | grade() 未接 `resolve_in_run`；all_records 漏 `ref/`；`--flow` 未校验 |
| P3 | memory | 状态文件竞态；无 fsync/0600；读即回写；dreams 目录无界；退出不关 watcher |

修复优先级建议：先动 evals 的 P1（`_state.json` 出库 + 环境剥离），再做 auto_dream 的互斥/配置生效/输出消毒三件套，extract_memories 的死 Write 授予随策略统一一并处理。

---

## 5. 修复状态（2026-12-02 更新）

| 项 | 状态 |
|---|---|
| evals P1（审批门自引用） | ✅ 已修（PR #110）：pin 移至用户目录、未审批拒绝运行、`--keep-credentials` 显式开关、预审批文件删除 |
| memory P2：auto-dream 输出无消毒落盘 | ✅ 已修（PR #111）：16k 截断 + provenance 头 + 0600 + fsync |
| memory P2：/auto-dream 阈值不生效 + watcher 泄漏 | ✅ 已修（PR #111）：set_config 写回、enable 先关旧 watcher、退出路径补发关闭 |
| memory P2：in-progress 互斥虚构 | ✅ 已修（PR #111）：start_dream 持久化标记，超时视为死亡 |
| memory P2：dream/提取提示词无定界无上限 | ✅ 已修（PR #111，dream 侧）：nonce fence + 4k/条 + 10 条上限 |
| memory P2：子代理 Write 死授予 | ✅ 已修：去掉 Write 授予与 writable，提示词改为"输出即 JSON，调用方落盘"，system prompt 同步 + 注入防护语 |
| memory P2：自动写路径绕过分类器/截断 | ✅ 已修：每次提取 ≤20 条、单条按 `MAX_CONTENT_CHARS` 截断（回归测试覆盖） |
| memory P3：dreams 目录无上限累积 | ✅ 已修：prune 至最近 20 份 |
| memory P3：long_term 读即回写 | ✅ 已修：读不再写盘（计数只进返回副本），回归测试钉住 |
| memory P3：状态文件竞态 | ✅ 已修（PR #111）：临时文件 + rename 原子替换 + fsync + 0600 |
| insights P3：报告 0644 + 永久累积 | ✅ 已修（PR #110）：0600 + 裁剪至最近 20 份 |
| insights P3：整文件读入内存 | ✅ 已修：BufReader 逐行流式解析（absorb_line 提取） |
| evals P3 ×3 | ✅ 已修：grade 的文件断言走 resolve_in_run；all_records 扫描 ref/<name> 两层深度（回归测试）；--flow 名过 path_safe_id（回归测试） |
