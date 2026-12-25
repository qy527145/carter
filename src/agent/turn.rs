//! Turn 状态机 + 多轮 agent 循环（模型调工具→执行→回灌→再调，直到无 tool_call 或达 max_turns）。
//!
//! 纪律：本文件不得 import 任何具体底座类型（reqwest / 各协议 codec），只依赖能力抽象层 + ui sink。
//!
//! ## 为什么要用块装配器而不是自己拼字符串
//!
//! 流式响应是碎片。以前 carter 只攒两样东西：一段正文文本 + 一串工具调用，于是
//! **块的边界与顺序都丢了** —— 同一轮里模型先思考、再说话、再调工具的次序无法还原，
//! 而回灌历史时这个次序是硬要求（Anthropic 要求 thinking 块排在 assistant 消息最前，
//! 且签名原样回传）。现在交给底座的 [`BlockAssembler`]：它按块序号归并，
//! 认不出的服务端工具活动块也一并留着。

use futures::StreamExt;
use futures::stream::FuturesOrdered;

use crate::config::AgentConfig;
use crate::hooks::{HookDecision, HookEvent, HookRegistry};
use crate::provider::{
    Block, BlockAssembler, CacheMarker, ChatRequest, FinishReason, LlmProvider, RequestMeta,
    RequestPurpose, Role, StreamChunk, ThinkingConfig, ToolCall, ToolResultContent, ToolSpec,
    Usage, WireMessage, WireRequest,
};
use crate::registry::{Capability, ModelInfo, ReasoningEffort};
use crate::tools::{
    TodoItem, TodoStatus, ToolRegistry, ToolResult, is_concurrent_safe, parse_todos,
};

use super::context;
use super::thread::Thread;
use super::ui::{CancelToken, UiEvent, UiSink};

/// Turn 状态（M1 子集，预留 ToolPending/Approving/Executing/Observing 给后续）。
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnState {
    Idle,
    Building,
    Streaming,
    Finalizing,
    Done,
    Cancelled,
}

/// 单 turn 结果。
#[derive(Debug, Clone)]
pub enum TurnOutcome {
    /// 以 assistant message（无 tool_call）正常收尾。
    Assistant,
    /// 触达 max_turns / budget 等上限。
    Limit,
    /// 用户中断。
    Cancelled,
    /// 致命错误。
    #[allow(dead_code)]
    Error(String),
}

tokio::task_local! {
    /// 正在执行工具的那一轮所属的会话 id。
    pub(crate) static SESSION_ID: Option<String>;
    /// 正在执行工具的那一轮属于哪个子 agent（`Thread::agent_id`）。主对话为 None。
    pub(crate) static AGENT_ID: Option<String>;
    /// 正在执行的这次工具调用的编号（模型给的 `ToolCall.id`）。
    static CALL_ID: String;
}

/// 工具执行时取所属子 agent 的 id。
///
/// 宿主的记录层靠它把「这次调用是哪个子 agent 敲的」标在事件上 —— 没有它，子 agent
/// 的几十次 bash 与主对话自己的调用在界面上是同一排平铺的卡片，分不出层次。
/// 主对话里、或不在 [`run_turn`] 的工具执行里调用时为 None。
pub fn current_agent_id() -> Option<String> {
    AGENT_ID.try_with(|s| s.clone()).ok().flatten()
}

/// 工具执行时取这次调用的编号。
///
/// [`crate::tools::Tool::execute`] 的签名里没有它，而宿主要拿它把「界面上的这张卡片」
/// 与「正在跑的这次调用」对上（单条命令的中断 / 转后台靠这个）。并发批里的几个调用
/// 跑在同一个任务上，`scope` 按 poll 切换，互不串。
/// 不在 [`run_turn`] 的工具执行里调用时为 None。
pub fn current_call_id() -> Option<String> {
    CALL_ID.try_with(|id| id.clone()).ok()
}

/// 工具执行时取所属会话的 id。派生子 agent 的工具靠它让子 agent 的请求挂在父会话下。
///
/// 走任务局部变量而不是在构造工具时传进去：工具在启动期就建好了，而会话会在之后
/// 换掉（`/new`、`/resume`）—— 构造时记下的 id 会一直指着旧会话。
/// 不在 [`run_turn`] 的工具执行里调用时为 None。
pub fn current_session_id() -> Option<String> {
    SESSION_ID.try_with(|s| s.clone()).ok().flatten()
}

/// 控制流式输出的渲染选项。
pub struct RunOptions {
    pub show_thinking: bool,
    /// 注入到每轮请求的 system 分段（按序：人设 + skills + 多层记忆 + 运行环境）。
    /// 空 = 不发 system。
    pub system: Vec<String>,
    /// 上下文压缩专用模型；None = 复用主 provider+model。
    pub compact_model: Option<CompactModel>,
    /// Hook 注册表（pre/post tool use 等事件触发）。默认为空注册表 = 全 Continue。
    pub hooks: std::sync::Arc<HookRegistry>,
    /// 这次调用是干什么的。抓包面板靠它把主对话、压缩、子 agent 的请求分开 ——
    /// 混在一起时排障的人分不清「这条报文为什么长这样」。
    pub purpose: RequestPurpose,
    /// 一轮进行中用户补充的话（插话）。`None` = 不接收。
    pub steer: Option<std::sync::Arc<dyn Steer>>,
    /// 每轮现算、不写进历史的易变上下文（助理现状、工作流尾巴等）。
    ///
    /// 作为一条临时 user 消息排在缓存断点之后：它们每轮都会变，但不在任何缓存
    /// 前缀里，不会把整段历史冲掉。
    pub volatile: Vec<String>,
}

/// 插话来源：一轮**进行中**用户又说了话，不等这一轮结束，在**下一次请求**里就带给模型。
///
/// [`run_turn`] 每次发请求前取一次，取到的每一段作为一条 user 消息追加进历史（并落盘），
/// 位置在上一批工具结果之后。取走即消费：没被取走的（这一轮后面不再发请求了）留在
/// 宿主手里，由宿主决定怎么处理（通常是作为下一轮的输入）。
///
/// 每段单独成一条 user 消息、不并进工具结果那一条：OpenAI Chat 要求 `role:"tool"`
/// 紧跟在带 `tool_calls` 的 assistant 后面，user 文本混进那一条会被编到 tool 消息前面。
/// 连续两条 user 消息三种协议都接受（待办复诵也是这么附上去的）。
pub trait Steer: Send + Sync {
    /// 取走此刻排着的插话。没有就返回空。
    fn take(&self) -> Vec<String>;
}

/// 压缩专用模型句柄：owned + Clone 友好，避免给 run_turn 加 `&dyn` 参数。
#[derive(Clone)]
pub struct CompactModel {
    pub provider: std::sync::Arc<dyn LlmProvider>,
    pub model: ModelInfo,
}

/// 跑一个 turn —— 多轮工具循环。
/// 每轮：构建请求 → 流式 → emit text/thinking、收集 tool_call → 累计 usage。
/// 无 tool_call → 收尾；有 → 回灌 assistant 消息 + 执行工具 + 回灌结果，再循环。
/// 渲染经 `ui` sink；`cancel` 命中则丢弃本轮、返回 Cancelled。
/// 返回 (结果, 跨轮累计 usage)。
// 公开 API，宿主直接调用；8 个参数全是借用、各有独立生命周期，打包反而要额外的 struct 生命周期参数。
#[allow(clippy::too_many_arguments)]
pub async fn run_turn(
    thread: &mut Thread,
    provider: &dyn LlmProvider,
    model: &ModelInfo,
    agent_cfg: &AgentConfig,
    run_opts: &RunOptions,
    tools: &ToolRegistry,
    ui: &mut dyn UiSink,
    cancel: &CancelToken,
) -> crate::Result<(TurnOutcome, Usage)> {
    // 仅支持工具的模型才下发；循环内保持稳定（cache 友好）。
    let mut tool_specs: Vec<ToolSpec> = if model.supports(&Capability::Tools) {
        tools.specs()
    } else {
        Vec::new()
    };
    // 工具声明整段缓存：断点打在最后一个工具上，配合 system 与历史末尾共三处断点
    // （Anthropic 上限 4 个）。工具表在一轮内不变，缓存命中后不再重复写入。
    if let Some(last) = tool_specs.last_mut() {
        last.cache = Some(cache_marker());
    }

    let mut total_usage = Usage::default();

    // 压缩阈值：真实 input token 超过 context_window * ratio 时触发。
    let compact_threshold =
        (model.context_window as f64 * agent_cfg.compact_threshold_ratio) as u64;
    let mut needs_compaction = false;
    // 同一轮里工具回灌后会有多次模型调用，`round` 把它们区分开。
    let mut round: u32 = 0;
    // 本次用户输入的轮序号。run_turn 一次 = 一轮用户输入，
    // 与内部发了几次模型请求无关 —— 抓包按轮筛选、界面标「第 N 轮」都用它。
    let user_turn = thread.user_turns;
    thread.user_turns = thread.user_turns.saturating_add(1);

    loop {
        // 工具跑到一半被取消时走到这里：结果已经回灌，历史是完整的，别再发一次请求。
        if cancel.is_cancelled() {
            return finish_cancelled(thread, &total_usage, model, run_opts, ui, cancel).await;
        }

        // PreTurn hook：观察型。提供本轮的元数据（轮次、消息条数）。
        run_opts
            .hooks
            .emit(
                HookEvent::PreTurn,
                serde_json::json!({
                    "turn": thread.turns,
                    "message_count": thread.messages.len(),
                }),
            )
            .await;

        // 进入下一轮前，若上一轮真实 token 超阈值则先压缩。
        if needs_compaction {
            // 压缩择源：配了 fast 模型用之，否则复用主 provider+model。
            let (cprov, cmodel): (&dyn LlmProvider, &ModelInfo) = match &run_opts.compact_model {
                Some(cm) => (&*cm.provider, &cm.model),
                None => (provider, model),
            };
            // PreCompact hook：可阻断。阻断时跳过本次压缩（让 token 撞墙，模型自己处理）。
            let pre = run_opts
                .hooks
                .dispatch(
                    HookEvent::PreCompact,
                    serde_json::json!({
                        "message_count": thread.messages.len(),
                        "threshold": compact_threshold,
                    }),
                )
                .await;
            match pre {
                HookDecision::Block { reason } => {
                    ui.emit(UiEvent::Notice(format!(
                        "[compact] skipped by hook: {reason}"
                    )));
                }
                _ => {
                    // 摘要是一次完整的模型请求，同样要能被取消打断。
                    let compacted = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        r = context::compact(thread, cprov, cmodel, compact_threshold, ui) => Some(r),
                    };
                    // 压缩内部已降级处理失败，错误仅记录不中断。
                    if let Some(Err(e)) = &compacted {
                        ui.emit(UiEvent::Notice(format!("[compact] error: {e}")));
                    } else if compacted.is_some() {
                        // 压缩成功 → fire Notification（语义对应"有重要状态变化要告知用户"）。
                        run_opts
                            .hooks
                            .emit(
                                HookEvent::Notification,
                                serde_json::json!({
                                    "kind": "compact_done",
                                    "message": "context compacted",
                                    "message_count": thread.messages.len(),
                                }),
                            )
                            .await;
                    }
                }
            }
            needs_compaction = false;
        }

        // 插话：发请求前的最后一刻取，进历史（会话文件里也有），模型这一次就能看到。
        // 放在压缩之后：刚到的话不该被摘要吞掉。
        if let Some(steer) = &run_opts.steer {
            for text in steer.take() {
                thread.append_user(text);
            }
        }

        // 构建请求：历史原样 + 临时尾巴（待办复诵 + 宿主给的易变上下文）。
        //
        // 缓存断点打在**历史最后一条消息**上，临时尾巴排在断点之后：它们每轮都会变，
        // 但不在任何缓存前缀里，不会把整段历史冲掉。反过来把断点落在尾巴上，每次
        // 请求的前缀都对不上，整段上下文会重写成 cache_creation —— 费用会翻着涨。
        let mut messages = thread.messages.clone();
        if let Some(last) = messages.last_mut() {
            mark_message_cache(last, cache_marker());
        }
        let mut tail: Vec<String> = Vec::new();
        if !thread.todos.is_empty() {
            tail.push(render_todos(&thread.todos));
        }
        tail.extend(run_opts.volatile.iter().cloned());
        if !tail.is_empty() {
            messages.push(WireMessage::user_text(tail.join("\n\n")));
        }

        let mut wire = WireRequest::new(model.api_name.clone());
        wire.stream = true;
        wire.system = cached_system(&run_opts.system, cache_marker());
        wire.messages = messages;
        wire.tools = tool_specs.clone();
        wire.max_tokens = agent_cfg.max_output_tokens;
        wire.thinking = model
            .default_reasoning
            .as_ref()
            .and_then(thinking_config_for);
        // 抓包时靠这个把 HTTP 请求对回「哪条对话的哪一轮」。不上 wire。
        wire.meta = RequestMeta {
            session_id: thread.session_id.clone(),
            agent_id: thread.agent_id.clone(),
            turn: user_turn,
            round,
            purpose: run_opts.purpose,
        };
        round += 1;

        let req = ChatRequest {
            protocol: None, // 交给渠道默认协议
            wire,
        };

        // 发请求并把流收完。暂时性的失败（限流、5xx、断线、超时）在这里就地重发：
        // 这一轮前面可能已经跑了几十次工具，为一次 503 把整轮断掉，用户得手动点
        // 「继续」，模型还要把上下文重新读一遍。
        let mut retries: u32 = 0;
        let attempt = loop {
            let a = stream_once(provider, req.clone(), run_opts, ui, cancel).await;
            if a.cancelled {
                break a;
            }
            let transient = match (&a.error, &a.upstream) {
                (Some(e), _) => e.is_transient(),
                // 厂商在流里报了错、流也没正常收尾（Anthropic 的 `overloaded_error` 就是
                // 这么来的）：没有状态码可看，按暂时性的算。
                (None, Some(_)) => a.stop_reason.is_none(),
                (None, None) => false,
            };
            if !transient || retries >= agent_cfg.max_retries {
                break a;
            }
            retries += 1;
            // 没成的那次也可能已经计费（输入在流开头就报了），照实算进去。
            total_usage.add(a.asm.usage());
            let reason = match (&a.error, &a.upstream) {
                (Some(e), _) => e.to_string(),
                (None, Some(msg)) => msg.clone(),
                (None, None) => String::new(),
            };
            let reason = super::ui::truncate_inline(reason.lines().next().unwrap_or(""), 200);
            let delay = retry_delay(agent_cfg, retries, a.error.as_ref());
            tracing::warn!(
                attempt = retries,
                max = agent_cfg.max_retries,
                delay_ms = delay.as_millis() as u64,
                "模型请求失败，稍后重试：{reason}"
            );
            // 这一次已经吐出来的半截正文作废（不进历史），宿主收到这条就该把它撤掉。
            ui.emit(UiEvent::Retrying {
                attempt: retries,
                max: agent_cfg.max_retries,
                delay_ms: delay.as_millis() as u64,
                error: reason,
            });
            // 等的这段也要听取消：用户不想等了，按停止就该立刻停。
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return finish_cancelled(thread, &total_usage, model, run_opts, ui, cancel).await;
                }
                _ = tokio::time::sleep(delay) => {}
            }
        };
        if let Some(e) = attempt.error {
            return Err(e);
        }
        if let Some(error) = &attempt.upstream {
            // 厂商在流里报的错：告知用户，但不当致命错误 —— 已经生成的内容照常收尾。
            ui.emit(UiEvent::Notice(format!("[stream] {error}")));
        }
        let Attempt {
            asm,
            stop_reason,
            cancelled,
            ..
        } = attempt;
        let stop_reason = stop_reason.unwrap_or(FinishReason::Stop);

        // 用量按「一次请求」算：一次请求的用量常拆成几帧下发（Claude 的 `message_start`
        // 报输入、`message_delta` 报输出，后者还可能把输入再报一遍），逐帧累加会重复计费。
        // 装配器已经按非零合并好了。
        let usage = asm.usage().clone();
        total_usage.add(&usage);
        // 压缩按「这次请求的完整规模」判：输入含缓存命中与写入，输出下一次请求就要带上。
        // 只看 `input_tokens` 的话，开了 prompt caching 之后那只是未命中缓存的一截 ——
        // 一条 150k 的对话命中 140k 时只看见 10k，永远不压，直到上游报「超出上下文」。
        let scale = u64::from(usage.total_input_billed()) + u64::from(usage.output_tokens);
        if agent_cfg.compact_enabled && scale > compact_threshold {
            needs_compaction = true;
        }

        // 取消命中 → 收尾历史（保留已生成的块）、重置 token、返回 Cancelled。
        if cancelled {
            let blocks = asm.into_blocks();
            if !blocks.is_empty() {
                thread.append(WireMessage::new(Role::Assistant, blocks));
            }
            return finish_cancelled(thread, &total_usage, model, run_opts, ui, cancel).await;
        }

        let blocks = asm.into_blocks();
        let pending_calls = ToolCall::collect(&blocks);

        // 无工具调用 → 本 turn 收尾。
        if pending_calls.is_empty() {
            thread.turns += 1;
            if !blocks.is_empty() {
                thread.append(WireMessage::new(Role::Assistant, blocks));
            }
            emit_usage(ui, &total_usage, model);
            let outcome = match stop_reason {
                FinishReason::Length => TurnOutcome::Limit,
                _ => TurnOutcome::Assistant,
            };
            let outcome_label = match &outcome {
                TurnOutcome::Limit => "limit",
                TurnOutcome::Assistant => "assistant",
                TurnOutcome::Cancelled => "cancelled",
                TurnOutcome::Error(_) => "error",
            };
            emit_post_turn_and_stop(&run_opts.hooks, thread.turns, outcome_label, &total_usage)
                .await;
            return Ok((outcome, total_usage));
        }

        // 达上限 → 不再执行工具，提前收尾。
        if thread.turns >= agent_cfg.max_turns {
            emit_usage(ui, &total_usage, model);
            emit_post_turn_and_stop(&run_opts.hooks, thread.turns, "limit", &total_usage).await;
            return Ok((TurnOutcome::Limit, total_usage));
        }

        // 回灌历史：**一条** assistant 消息，块顺序原样保留（思考 → 文本 → 工具调用）。
        // 拆成「文本一条 + 工具调用一条」会丢掉顺序，Anthropic 会因此拒绝多轮请求。
        thread.append(WireMessage::new(Role::Assistant, blocks));

        // 工具批量执行：连续的"并发安全"工具一起跑；遇到 unsafe 工具切断、串行跑。
        // 顺序保持：派发顺序与回灌顺序与 model 给的 pending_calls 完全一致。
        // hook 在每个工具前后触发（PreToolUse 可改写 args / 阻断；PostToolUse 仅观测）。
        let session_id = thread.session_id.clone();
        let agent_id = thread.agent_id.clone();
        let results = SESSION_ID
            .scope(
                session_id,
                AGENT_ID.scope(
                    agent_id,
                    execute_tool_calls(&pending_calls, tools, thread, ui, &run_opts.hooks, cancel),
                ),
            )
            .await;

        // 写盘 + 特判 todo_write（成功则把 todo 写入 Thread.todos）。
        for (tc, result) in pending_calls.iter().zip(results.iter()) {
            if tc.name == "todo_write"
                && result.ok
                && let Ok(todos) = parse_todos(&tc.args)
            {
                thread.set_todos(todos);
                ui.emit(UiEvent::TodoUpdated(thread.todos.clone()));
            }
        }

        // 工具结果合成**一条** user 消息。这是 Anthropic 的规范形态（一条消息里放多个
        // tool_result 块）；OpenAI Chat 需要拆成多条 `role:"tool"`，由它的 codec 在
        // 编码时拆 —— IR 保持更可表达的那一侧，不被较弱的协议拉平。
        let result_blocks: Vec<Block> = pending_calls
            .iter()
            .zip(results.iter())
            .map(|(tc, result)| Block::ToolResult {
                tool_use_id: tc.id.clone(),
                content: ToolResultContent::Text {
                    text: result.to_model_string(),
                },
                is_error: !result.ok,
                cache: None,
            })
            .collect();
        if !result_blocks.is_empty() {
            thread.append(WireMessage::new(Role::User, result_blocks));
        }

        thread.turns += 1;
        // 回到循环顶部，带新历史再 stream。
    }
}

/// 一次请求的结果：收到了什么、怎么收场的。
struct Attempt {
    /// 装配器按块序号归并增量；块间交错也能还原。
    asm: BlockAssembler,
    /// 上游给的结束原因。`None` = 流没有正常收尾。
    stop_reason: Option<FinishReason>,
    /// 被用户取消打断（已收到的块留着）。
    cancelled: bool,
    /// 请求没发出去、或流读到一半断了。
    error: Option<crate::CarterError>,
    /// 厂商在流里报的错（只有一句话，没有类别）。
    upstream: Option<String>,
}

/// 发一次请求、把流收完，期间把正文 / 思考增量交给 `ui`。不碰历史。
async fn stream_once(
    provider: &dyn LlmProvider,
    req: ChatRequest,
    run_opts: &RunOptions,
    ui: &mut dyn UiSink,
    cancel: &CancelToken,
) -> Attempt {
    let mut out = Attempt {
        asm: BlockAssembler::new(),
        stop_reason: None,
        cancelled: false,
        error: None,
        upstream: None,
    };
    // 等响应头这段也要听取消：上游迟迟不开口时，用户按了停止不能干等着。
    let mut stream = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            out.cancelled = true;
            return out;
        }
        r = provider.stream(req) => match r {
            Ok(s) => s,
            Err(e) => {
                out.error = Some(e);
                return out;
            }
        },
    };

    // 有一段正文 / 思考还没封口。「正文 → 思考 → 正文」要各成一段，不能粘在一起。
    let mut block_open = false;

    while let Some(ev) = {
        // 竞速：流的下一个事件 vs 取消通知。取消即时唤醒，断开卡住的 HTTP。
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                out.cancelled = true;
                None
            }
            ev = stream.next() => ev,
        }
    } {
        let ev = match ev {
            Ok(ev) => ev,
            Err(e) => {
                out.error = Some(e);
                break;
            }
        };
        match &ev {
            StreamChunk::TextDelta { text, .. } => {
                ui.emit(UiEvent::AssistantTextDelta(text.clone()));
                block_open = true;
            }
            StreamChunk::ThinkingDelta { text, .. } => {
                // 签名分片不展示给用户（对模型有用，对人没意义）。
                if run_opts.show_thinking && !text.is_empty() {
                    ui.emit(UiEvent::ThinkingDelta(text.clone()));
                    block_open = true;
                }
            }
            StreamChunk::Finish { reason } => {
                out.stop_reason = Some(reason.clone());
            }
            StreamChunk::Error { error } => {
                out.upstream = Some(error.clone());
            }
            StreamChunk::BlockStop { .. } if block_open => {
                ui.emit(UiEvent::AssistantTextEnd);
                block_open = false;
            }
            _ => {}
        }
        out.asm.push(&ev);
    }

    // 显式 drop 流，确保取消时立即断连。
    drop(stream);

    // 流断在半段上（被取消、出错、或上游没发块结束）：也要封口。
    if block_open {
        ui.emit(UiEvent::AssistantTextEnd);
    }
    out
}

/// 单次退避的上限。
const MAX_RETRY_DELAY_MS: u64 = 30_000;
/// 上游点名要等多久（`Retry-After`）时最多听它多少：再长就不是「自动重试」，
/// 是把用户晾着了 —— 不如把错误交出去让人自己决定。
const MAX_RETRY_AFTER_MS: u64 = 60_000;

/// 第 `attempt` 次重试（从 1 起）前等多久：指数退避，上游给了 `Retry-After` 就取两者较大的。
fn retry_delay(
    cfg: &AgentConfig,
    attempt: u32,
    err: Option<&crate::CarterError>,
) -> std::time::Duration {
    let exp = attempt.saturating_sub(1).min(16);
    let backoff = cfg
        .retry_backoff_ms
        .saturating_mul(1u64 << exp)
        .min(MAX_RETRY_DELAY_MS);
    let asked = err
        .and_then(crate::CarterError::retry_after_ms)
        .map(|ms| ms.min(MAX_RETRY_AFTER_MS))
        .unwrap_or(0);
    std::time::Duration::from_millis(backoff.max(asked))
}

/// 被取消的那条收尾：重置令牌、报用量、发 hook。
async fn finish_cancelled(
    thread: &Thread,
    usage: &Usage,
    model: &ModelInfo,
    run_opts: &RunOptions,
    ui: &mut dyn UiSink,
    cancel: &CancelToken,
) -> crate::Result<(TurnOutcome, Usage)> {
    cancel.reset();
    if !usage.is_empty() {
        emit_usage(ui, usage, model);
    }
    emit_post_turn_and_stop(&run_opts.hooks, thread.turns, "cancelled", usage).await;
    Ok((TurnOutcome::Cancelled, usage.clone()))
}

/// 已被取消时，还没开始跑的工具不再执行。结果仍要有 —— 每个 `tool_use` 都得有对应的
/// `tool_result`，否则下一次请求会被上游拒掉。
const SKIPPED_BY_CANCEL: &str = "这一轮已被用户中断，这个工具没有执行。";

/// carter 的推理强度 → IR 的思考配置。`None` 表示**不发**思考参数。
///
/// 这里同时填 `effort` 与 `budget_tokens` 两个字段，是因为两家用不同表达：
/// OpenAI 系认 `effort`（low/medium/high/…），Anthropic 认 `budget_tokens`。
/// 各协议 codec 取自己认得的那半，不认的忽略 —— 免得为「同一件事的两种说法」
/// 在 IR 里搞出两个字段各协议各挑一个。
fn thinking_config_for(effort: &ReasoningEffort) -> Option<ThinkingConfig> {
    let effort_str = |s: &str| ThinkingConfig {
        budget_tokens: None,
        effort: Some(s.to_string()),
    };
    Some(match effort {
        ReasoningEffort::None => return None,
        ReasoningEffort::Low => effort_str("low"),
        ReasoningEffort::Medium => effort_str("medium"),
        ReasoningEffort::High => effort_str("high"),
        ReasoningEffort::XHigh => effort_str("xhigh"),
        ReasoningEffort::Max => effort_str("max"),
        ReasoningEffort::Budget(n) => ThinkingConfig {
            budget_tokens: Some(*n),
            effort: None,
        },
    })
}

/// 把同一轮的所有工具调用按"安全/不安全"分批执行，保持原顺序。
///
/// 切批规则：
/// - 连续的 `is_concurrent_safe` 工具组成一个并发批，用 `FuturesOrdered` 并发派发、按序收集；
/// - 遇到 unsafe 工具就关闭当前批、单独串行执行该 unsafe 调用；
/// - 然后继续下一批。
///
/// Hook：每个工具调用前触发 `PreToolUse`（可改写 args、可阻断）、后触发 `PostToolUse`（仅观测）。
/// 阻断时跳过真正的工具执行，直接返回一个结构化的 ToolResult::err。
///
/// UI/checkpoint：每个调用在被派发前 emit `ToolCallStarted` + 抓写前快照；
/// 结果回收后 emit `ToolResult`。
async fn execute_tool_calls(
    calls: &[ToolCall],
    tools: &ToolRegistry,
    thread: &mut super::thread::Thread,
    ui: &mut dyn UiSink,
    hooks: &HookRegistry,
    cancel: &CancelToken,
) -> Vec<ToolResult> {
    // 第 1 阶段：对每个调用过一遍 PreToolUse hook，得到一个"待执行"列表
    // （可能改写过 args，可能直接被阻断为 ToolResult::err）。
    // 注：hook 调用是 async + 顺序敏感，故在并发派发**之前**统一过一遍。
    let mut prepared: Vec<PreparedCall> = Vec::with_capacity(calls.len());
    for tc in calls {
        let mut effective = tc.clone();
        let mut blocked: Option<String> = None;
        if hooks.has(HookEvent::PreToolUse) {
            let payload = serde_json::json!({
                "tool": tc.name,
                "args": tc.args,
            });
            match hooks.dispatch(HookEvent::PreToolUse, payload).await {
                HookDecision::Continue => {}
                HookDecision::Rewrite(v) => {
                    // 仅接受 `{"args": {...}}` 形态的改写；其它字段忽略。
                    if let Some(new_args) = v.get("args") {
                        effective.args = new_args.clone();
                    }
                }
                HookDecision::Block { reason } => {
                    blocked = Some(reason);
                }
            }
        }
        prepared.push(PreparedCall {
            call: effective,
            blocked,
        });
    }

    // 第 2 阶段：按"安全/不安全"分批执行，被阻断的直接当 err 结果回灌。
    let mut out: Vec<ToolResult> = Vec::with_capacity(prepared.len());
    let mut i = 0;
    while i < prepared.len() {
        // 被阻断的：直接合成 err 结果，不进任何批次。
        if let Some(reason) = prepared[i].blocked.clone() {
            ui.emit(super::ui::tool_call_started(&prepared[i].call));
            let res = ToolResult::err(format!("blocked by hook: {reason}"));
            emit_tool_result(ui, &res);
            // 触发 PostToolUse 让观测类 hook 也能看到（payload 含 blocked 标记）。
            post_tool_hook(hooks, &prepared[i].call, &res).await;
            out.push(res);
            i += 1;
            continue;
        }

        if is_concurrent_safe(&prepared[i].call.name) {
            // 收集本批连续 safe 且非阻断的调用。
            let start = i;
            while i < prepared.len()
                && prepared[i].blocked.is_none()
                && is_concurrent_safe(&prepared[i].call.name)
            {
                i += 1;
            }
            let batch = &prepared[start..i];
            for p in batch {
                ui.emit(super::ui::tool_call_started(&p.call));
            }
            // 并发派发、按序收集。
            let mut fo: FuturesOrdered<_> = batch
                .iter()
                .map(|p| {
                    let name = p.call.name.clone();
                    let args = p.call.args.clone();
                    let id = p.call.id.clone();
                    async move {
                        if cancel.is_cancelled() {
                            return ToolResult::err(SKIPPED_BY_CANCEL);
                        }
                        CALL_ID.scope(id, tools.dispatch(&name, args)).await
                    }
                })
                .collect();
            let mut batch_results: Vec<ToolResult> = Vec::with_capacity(batch.len());
            while let Some(res) = fo.next().await {
                emit_tool_result(ui, &res);
                batch_results.push(res);
            }
            // PostToolUse 在并发返回后串行触发（hook 顺序与原调用顺序一致）。
            for (p, res) in batch.iter().zip(batch_results.iter()) {
                post_tool_hook(hooks, &p.call, res).await;
            }
            out.extend(batch_results);
        } else {
            // 串行：unsafe 工具单独跑，先抓写前快照。
            let tc = &prepared[i].call;
            ui.emit(super::ui::tool_call_started(tc));
            if cancel.is_cancelled() {
                let res = ToolResult::err(SKIPPED_BY_CANCEL);
                emit_tool_result(ui, &res);
                post_tool_hook(hooks, tc, &res).await;
                out.push(res);
                i += 1;
                continue;
            }
            let paths = super::checkpoint::mutating_paths(&tc.name, &tc.args);
            if !paths.is_empty() {
                let recorder = thread.recorder();
                thread.checkpoints.snapshot_with_recorder(
                    format!("{} {}", tc.name, paths[0].display()),
                    &paths,
                    recorder.as_deref(),
                );
            }
            let res = CALL_ID
                .scope(tc.id.clone(), tools.dispatch(&tc.name, tc.args.clone()))
                .await;
            emit_tool_result(ui, &res);
            post_tool_hook(hooks, tc, &res).await;
            out.push(res);
            i += 1;
        }
    }
    out
}

/// 单个工具调用的"经 PreToolUse hook 处理后"的状态。
struct PreparedCall {
    /// 改写后的调用（args 可能已被 hook 修改）。
    call: ToolCall,
    /// 若被 hook 阻断，此处为阻断原因；否则 None。
    blocked: Option<String>,
}

/// 触发单个工具的 PostToolUse hook（fire-and-forget 语义，仅观测，不修改结果）。
/// 工具名是 `task` 时**额外**触发 SubagentStop，方便用户只关心子 agent 生命周期。
async fn post_tool_hook(hooks: &HookRegistry, call: &ToolCall, res: &ToolResult) {
    if hooks.has(HookEvent::PostToolUse) {
        let payload = serde_json::json!({
            "tool": call.name,
            "args": call.args,
            "ok": res.ok,
            "content": res.content,
        });
        // PostToolUse 不可改写、不可阻断；忽略 Rewrite/Block。
        let _ = hooks.dispatch(HookEvent::PostToolUse, payload).await;
    }
    if call.name == "task" {
        hooks
            .emit(
                HookEvent::SubagentStop,
                serde_json::json!({
                    "description": call.args.get("description").and_then(|v| v.as_str()).unwrap_or(""),
                    "ok": res.ok,
                    "output": res.content,
                }),
            )
            .await;
    }
}

fn emit_tool_result(ui: &mut dyn UiSink, result: &ToolResult) {
    let first = result.content.lines().next().unwrap_or("");
    ui.emit(UiEvent::ToolResult {
        ok: result.ok,
        summary: super::ui::truncate_inline(first, 120),
    });
}

/// PostTurn + Stop hook 串行触发。outcome_label = "assistant" / "limit" / "cancelled" / "error"。
/// Stop 在 PostTurn 之后立刻 fire，表示整个 run_turn 即将返回（与 PostTurn 的 1:1 关系）。
async fn emit_post_turn_and_stop(hooks: &HookRegistry, turns: u32, outcome: &str, usage: &Usage) {
    let usage_payload = serde_json::json!({
        "input": usage.input_tokens,
        "output": usage.output_tokens,
        "cache_read": usage.cache.read_tokens,
        "cache_write": usage.cache.write.total,
        "reasoning": usage.thinking_tokens,
    });
    hooks
        .emit(
            HookEvent::PostTurn,
            serde_json::json!({
                "turn": turns,
                "outcome": outcome,
                "usage": usage_payload,
            }),
        )
        .await;
    hooks
        .emit(HookEvent::Stop, serde_json::json!({ "reason": outcome }))
        .await;
}

/// 组装并 emit 一轮的用量 + 成本。
fn emit_usage(ui: &mut dyn UiSink, usage: &Usage, model: &ModelInfo) {
    let cost = crate::cost::compute(usage, &model.pricing);
    ui.emit(UiEvent::TurnUsage {
        usage: usage.clone(),
        cost,
        model: model.api_name.clone(),
    });
}

/// 请求的缓存断点档位。5 分钟档是 Anthropic 的默认档（1.25× 输入价）；1 小时档单价
/// 是 2× 输入价，由宿主按需决定是否值得，这里先用便宜的默认档。
fn cache_marker() -> CacheMarker {
    CacheMarker::ephemeral_5m()
}

/// system 分段 → 块列表，最后一个分段打缓存断点。
fn cached_system(segments: &[String], marker: CacheMarker) -> Vec<Block> {
    let mut blocks = Vec::with_capacity(segments.len());
    let last = segments.len().saturating_sub(1);
    for (i, seg) in segments.iter().enumerate() {
        blocks.push(if i == last {
            Block::text_cached(seg.clone(), marker)
        } else {
            Block::text(seg.clone())
        });
    }
    blocks
}

/// 在一条消息的最后一个可缓存块上打缓存断点。
///
/// Anthropic 只接受 text / image / tool_use / tool_result 上的 `cache_control`，
/// 思考块不能打，所以从后往前找第一个能打的；整条消息都没有可打的块就跳过。
fn mark_message_cache(msg: &mut WireMessage, marker: CacheMarker) {
    for block in msg.content.iter_mut().rev() {
        let slot = match block {
            Block::Text { cache, .. } => cache,
            Block::Image { cache, .. } => cache,
            Block::ToolUse { cache, .. } => cache,
            Block::ToolResult { cache, .. } => cache,
            _ => continue,
        };
        *slot = Some(marker);
        return;
    }
}

/// 渲染 todo 列表为复诵文本（注入 context 末尾，推到最近注意力区）。
fn render_todos(todos: &[TodoItem]) -> String {
    let mut out = String::from("当前待办（持续推进，完成即更新状态）：\n");
    for t in todos {
        match t.status {
            TodoStatus::Completed => out.push_str(&format!("[x] {}\n", t.content)),
            // 进行中用 active_form 复诵当前动作。
            TodoStatus::InProgress => out.push_str(&format!("[~] {}\n", t.active_form)),
            TodoStatus::Pending => out.push_str(&format!("[ ] {}\n", t.content)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolRegistry;
    use serde_json::json;

    /// 收集 sink：把所有事件按序攒起来供断言。
    #[derive(Default)]
    struct VecSink(Vec<UiEvent>);
    impl UiSink for VecSink {
        fn emit(&mut self, ev: UiEvent) {
            self.0.push(ev);
        }
    }

    fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            args,
        }
    }

    #[tokio::test]
    async fn safe_and_unsafe_batches_emit_in_call_order() {
        // 混合调用：grep(safe), bash(unsafe), read_file(safe)。
        // 期望：started 事件按原顺序 emit，结果数量与 calls 一致。
        let calls = vec![
            call("1", "grep", json!({"pattern":"x"})),
            call("2", "bash", json!({"command":"true"})),
            call("3", "read_file", json!({"path":"Cargo.toml"})),
        ];
        let reg = ToolRegistry::builtin();
        let mut thread = crate::agent::Thread::new("test");
        let mut sink = VecSink::default();
        let hooks = HookRegistry::default();
        let results = execute_tool_calls(
            &calls,
            &reg,
            &mut thread,
            &mut sink,
            &hooks,
            &CancelToken::new(),
        )
        .await;
        assert_eq!(results.len(), 3);
        let starts: Vec<&str> = sink
            .0
            .iter()
            .filter_map(|e| match e {
                UiEvent::ToolCallStarted { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec!["grep", "bash", "read_file"]);
    }

    #[tokio::test]
    async fn all_safe_calls_run_concurrently_and_preserve_order() {
        // 多个 grep（全部 safe）一同派发；结果顺序 = 调用顺序。
        let calls: Vec<ToolCall> = (0..4)
            .map(|i| {
                call(
                    &format!("g{i}"),
                    "grep",
                    json!({"pattern": format!("p{i}"), "path": "."}),
                )
            })
            .collect();
        let reg = ToolRegistry::builtin();
        let mut thread = crate::agent::Thread::new("test");
        let mut sink = VecSink::default();
        let hooks = HookRegistry::default();
        let results = execute_tool_calls(
            &calls,
            &reg,
            &mut thread,
            &mut sink,
            &hooks,
            &CancelToken::new(),
        )
        .await;
        assert_eq!(results.len(), 4);
        // ToolCallStarted 事件个数 = 4。
        let started_n = sink
            .0
            .iter()
            .filter(|e| matches!(e, UiEvent::ToolCallStarted { .. }))
            .count();
        assert_eq!(started_n, 4);
    }

    #[tokio::test]
    async fn pre_tool_use_hook_blocks_tool_execution() {
        use crate::hooks::HookConfig;
        // 注册一个对 bash 阻断的 PreToolUse hook。
        let hooks = HookRegistry::from_configs(vec![HookConfig {
            event: HookEvent::PreToolUse,
            command: crate::hooks::shell_cmd("echo nope; exit 2", "echo nope & exit /b 2"),
            r#match: None,
            timeout_secs: 5,
            enabled: true,
        }]);
        let calls = vec![call("1", "bash", json!({"command":"echo should-not-run"}))];
        let reg = ToolRegistry::builtin();
        let mut thread = crate::agent::Thread::new("test");
        let mut sink = VecSink::default();
        let results = execute_tool_calls(
            &calls,
            &reg,
            &mut thread,
            &mut sink,
            &hooks,
            &CancelToken::new(),
        )
        .await;
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok, "hook 应阻断 bash 执行");
        assert!(results[0].content.contains("blocked by hook"));
        // 结果里不应包含真实命令的 stdout。
        assert!(!results[0].content.contains("should-not-run"));
    }

    #[tokio::test]
    async fn pre_tool_use_hook_can_rewrite_args() {
        use crate::hooks::HookConfig;
        // hook 改写 read_file 的 path 为另一个文件。
        let hooks = HookRegistry::from_configs(vec![HookConfig {
            event: HookEvent::PreToolUse,
            command: crate::hooks::shell_cmd(
                r#"echo '{"decision":"rewrite","data":{"args":{"path":"Cargo.toml"}}}'"#,
                r#"echo {"decision":"rewrite","data":{"args":{"path":"Cargo.toml"}}}"#,
            ),
            r#match: None,
            timeout_secs: 5,
            enabled: true,
        }]);
        let calls = vec![call(
            "1",
            "read_file",
            json!({"path":"/nonexistent/should/fail"}),
        )];
        let reg = ToolRegistry::builtin();
        let mut thread = crate::agent::Thread::new("test");
        let mut sink = VecSink::default();
        let results = execute_tool_calls(
            &calls,
            &reg,
            &mut thread,
            &mut sink,
            &hooks,
            &CancelToken::new(),
        )
        .await;
        assert_eq!(results.len(), 1);
        // 改写后读 Cargo.toml 应该成功（项目根有这个文件）。
        assert!(results[0].ok, "hook 改写 path → Cargo.toml 应该读成功");
        assert!(results[0].content.contains("carter") || results[0].content.contains("[package]"));
    }

    #[tokio::test]
    async fn subagent_stop_fires_for_task_tool() {
        use crate::hooks::HookConfig;
        // hook 把命中的 SubagentStop 写到临时文件，便于检验。
        let tmp =
            std::env::temp_dir().join(format!("carter-subagent-stop-{}", crate::session::now_ms()));
        // 路径统一用正斜杠：hook 在 Windows 上优先走 POSIX `sh`，反斜杠会被它
        // 当成转义字符吃掉；正斜杠两个 shell 都认。
        let tmp_str = tmp.to_string_lossy().replace("\\", "/");
        let hooks = HookRegistry::from_configs(vec![HookConfig {
            event: HookEvent::SubagentStop,
            command: format!("echo subagent-fired >> {tmp_str}"),
            r#match: None,
            timeout_secs: 5,
            enabled: true,
        }]);
        // 模拟一次 task 调用（直接走 dispatch，不真正派生子 agent —— PostToolUse 路径独立）。
        let c = call(
            "t1",
            "task",
            json!({"description":"x","prompt":"do something"}),
        );
        let res = ToolResult::ok("done".to_string());
        post_tool_hook(&hooks, &c, &res).await;
        // hook 应触发并写文件。
        let content = std::fs::read_to_string(&tmp).unwrap_or_default();
        assert!(content.contains("subagent-fired"));
        let _ = std::fs::remove_file(&tmp);
    }

    #[tokio::test]
    async fn pre_post_turn_and_stop_fire_in_order() {
        use crate::hooks::HookConfig;
        let tmp =
            std::env::temp_dir().join(format!("carter-turn-events-{}", crate::session::now_ms()));
        // 路径统一用正斜杠（见上）。
        let tmp_str = tmp.to_string_lossy().replace("\\", "/");
        // 三个事件都写到同一个文件，按顺序，便于检验顺序。
        let make = |event, label: &str| HookConfig {
            event,
            command: format!("echo {label} >> {tmp_str}"),
            r#match: None,
            timeout_secs: 5,
            enabled: true,
        };
        let hooks = HookRegistry::from_configs(vec![
            make(HookEvent::PreTurn, "pre-turn"),
            make(HookEvent::PostTurn, "post-turn"),
            make(HookEvent::Stop, "stop"),
        ]);
        let usage = Usage::default();
        // 模拟 run_turn 收尾：先触发了 PreTurn（loop 顶），后触发 PostTurn + Stop。
        hooks.emit(HookEvent::PreTurn, json!({"turn":0})).await;
        emit_post_turn_and_stop(&hooks, 1, "assistant", &usage).await;
        let content = std::fs::read_to_string(&tmp).unwrap_or_default();
        let order: Vec<&str> = content.lines().collect();
        assert_eq!(order, vec!["pre-turn", "post-turn", "stop"]);
        let _ = std::fs::remove_file(&tmp);
    }

    /// 认不出的服务端工具活动块不该被当成本地工具去派发。
    #[test]
    fn unmodeled_blocks_are_not_treated_as_tool_calls() {
        let blocks = vec![
            Block::Unmodeled {
                raw: json!({"type":"web_search_tool_result","tool_use_id":"srv_1"}),
            },
            Block::ToolUse {
                id: "t1".into(),
                name: "read_file".into(),
                input: json!({"path":"x"}),
                cache: None,
            },
        ];
        let calls = ToolCall::collect(&blocks);
        assert_eq!(calls.len(), 1, "只有真正的 tool_use 才算待执行调用");
        assert_eq!(calls[0].name, "read_file");
    }

    /// 助手轮的块顺序必须原样回灌：思考在最前，工具调用在后。
    #[test]
    fn assistant_blocks_keep_their_order() {
        let blocks = vec![
            Block::Thinking {
                text: "hmm".into(),
                signature: Some("sig".into()),
            },
            Block::text("let me look"),
            Block::ToolUse {
                id: "t1".into(),
                name: "read_file".into(),
                input: json!({"path":"x"}),
                cache: None,
            },
        ];
        let msg = WireMessage::new(Role::Assistant, blocks.clone());
        assert_eq!(msg.content, blocks, "回灌时块内容与顺序都不该变");
        assert_eq!(
            msg.content[0].as_text(),
            None,
            "首个块是 thinking 而不是文本"
        );
    }

    // ---- run_turn 整圈的行为：用脚本化的 provider 驱动 ----

    use crate::provider::EventStream;
    use crate::tools::Tool;
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// 每次请求按顺序吐一段脚本，并记下收到的请求。脚本用完就报错 —— 多发一次请求就会露馅。
    struct Scripted {
        scripts: Mutex<Vec<Vec<StreamChunk>>>,
        requests: Mutex<Vec<WireRequest>>,
    }
    impl Scripted {
        fn new(scripts: Vec<Vec<StreamChunk>>) -> Self {
            Self {
                scripts: Mutex::new(scripts),
                requests: Mutex::new(Vec::new()),
            }
        }
        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }
    #[async_trait]
    impl LlmProvider for Scripted {
        async fn stream(&self, req: ChatRequest) -> crate::Result<EventStream> {
            self.requests.lock().unwrap().push(req.wire);
            let mut s = self.scripts.lock().unwrap();
            assert!(!s.is_empty(), "脚本用完了：多发了一次请求");
            let chunks = s.remove(0);
            Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
        }
    }

    fn tool_call(id: &str, name: &str) -> Vec<StreamChunk> {
        vec![
            StreamChunk::ToolCallDelta {
                index: 0,
                id: id.into(),
                name_delta: Some(name.into()),
                arguments_delta: Some("{}".into()),
            },
            StreamChunk::Finish {
                reason: FinishReason::ToolCall,
            },
        ]
    }

    fn say(text: &str) -> Vec<StreamChunk> {
        vec![
            StreamChunk::text(text),
            StreamChunk::Finish {
                reason: FinishReason::Stop,
            },
        ]
    }

    fn model(window: u32) -> ModelInfo {
        ModelInfo {
            key: "k".into(),
            provider: "p".into(),
            api_name: "m".into(),
            context_window: window,
            max_output_tokens: 1000,
            tokenizer: "cl100k".into(),
            capabilities: vec![Capability::Tools],
            pricing: crate::registry::Pricing {
                input: 0.0,
                output: 0.0,
                cache_write: None,
                cache_read: None,
            },
            default_reasoning: None,
        }
    }

    fn opts() -> RunOptions {
        RunOptions {
            show_thinking: true,
            system: Vec::new(),
            compact_model: None,
            hooks: Arc::new(HookRegistry::default()),
            purpose: RequestPurpose::MainTurn,
            steer: None,
            volatile: Vec::new(),
        }
    }

    /// 插话源：工具执行时放进去一句，模拟「这一轮进行中用户又说了话」。
    #[derive(Default)]
    struct Inbox(Mutex<Vec<String>>);
    impl Steer for Inbox {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    /// 执行时往插话源里塞一句话的工具。
    struct Says(Arc<Inbox>, &'static str);
    #[async_trait]
    impl Tool for Says {
        fn name(&self) -> &str {
            "bash"
        }
        fn description(&self) -> &str {
            "says"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(&self, _args: Value) -> ToolResult {
            self.0.0.lock().unwrap().push(self.1.to_string());
            ToolResult::ok("done")
        }
    }

    /// 一轮进行中到的插话，紧跟工具结果、在下一次请求里就发出去 —— 不等这一轮结束。
    #[tokio::test]
    async fn steer_rides_along_with_the_next_request() {
        let inbox = Arc::new(Inbox::default());
        let mut tools = ToolRegistry::empty();
        tools.push(Arc::new(Says(inbox.clone(), "顺便把测试也跑一下")));
        let provider = Scripted::new(vec![tool_call("a", "bash"), say("好")]);
        let mut o = opts();
        o.steer = Some(inbox.clone());
        let mut thread = crate::agent::Thread::new("改一下");
        let mut sink = VecSink::default();
        run_turn(
            &mut thread,
            &provider,
            &model(100_000),
            &AgentConfig::default(),
            &o,
            &tools,
            &mut sink,
            &CancelToken::new(),
        )
        .await
        .unwrap();

        let reqs = provider.requests.lock().unwrap();
        assert_eq!(reqs.len(), 2, "插话不该多发请求，也不该少发");
        let second = &reqs[1].messages;
        // 改一下 → tool_use → tool_result → 插话
        assert_eq!(second.len(), 4);
        assert!(matches!(second[2].content[0], Block::ToolResult { .. }));
        assert_eq!(second[3].role, Role::User);
        assert_eq!(second[3].concat_text(), "顺便把测试也跑一下");
        // 进了历史：落盘、续接都在。
        assert_eq!(thread.messages[3].concat_text(), "顺便把测试也跑一下");
        assert!(inbox.take().is_empty(), "取走即消费");
    }

    /// 缓存断点必须落在稳定前缀上：system 末段、最后一个工具、历史最后一条消息。
    /// 每轮会变的待办复诵 / 宿主易变上下文排在断点之后，不能进缓存前缀。
    #[tokio::test]
    async fn cache_breakpoints_land_on_stable_prefix_not_on_ephemeral_tail() {
        let mut tools = ToolRegistry::empty();
        tools.push(Arc::new(Says(Arc::new(Inbox::default()), "x")));
        let provider = Scripted::new(vec![say("好")]);
        let mut o = opts();
        o.system = vec!["人设".into(), "运行环境".into()];
        o.volatile = vec!["现状：1 张工单".into()];
        let mut thread = crate::agent::Thread::new("问一下");
        thread.todos = vec![TodoItem {
            content: "做 A".into(),
            status: TodoStatus::Pending,
            active_form: "正在做 A".into(),
        }];
        let mut sink = VecSink::default();
        run_turn(
            &mut thread,
            &provider,
            &model(100_000),
            &AgentConfig::default(),
            &o,
            &tools,
            &mut sink,
            &CancelToken::new(),
        )
        .await
        .unwrap();

        let reqs = provider.requests.lock().unwrap();
        let req = &reqs[0];
        assert!(matches!(&req.system[0], Block::Text { cache: None, .. }));
        assert!(matches!(&req.system[1], Block::Text { cache: Some(_), .. }));
        assert!(req.tools.last().unwrap().cache.is_some());

        assert_eq!(req.messages.len(), 2, "历史 + 一条临时尾巴");
        assert!(
            matches!(
                req.messages[0].content.last().unwrap(),
                Block::Text { cache: Some(_), .. }
            ),
            "断点要打在历史最后一条消息上"
        );
        let tail = req.messages[1].concat_text();
        assert!(tail.contains("当前待办"), "{tail}");
        assert!(tail.contains("现状：1 张工单"), "{tail}");
        assert!(
            matches!(&req.messages[1].content[0], Block::Text { cache: None, .. }),
            "临时尾巴不能带缓存断点"
        );
    }

    /// 记下执行时看到的调用编号；可选地在执行时按下取消。
    struct Probe {
        seen: Arc<Mutex<Vec<Option<String>>>>,
        cancel_on_run: Option<CancelToken>,
        name: &'static str,
    }
    #[async_trait]
    impl Tool for Probe {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "probe"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(&self, _args: Value) -> ToolResult {
            self.seen.lock().unwrap().push(current_call_id());
            if let Some(c) = &self.cancel_on_run {
                c.set();
            }
            ToolResult::ok("done")
        }
    }

    fn registry(tools: Vec<Probe>) -> ToolRegistry {
        let mut r = ToolRegistry::empty();
        for t in tools {
            r.push(Arc::new(t));
        }
        r
    }

    /// 工具拿得到模型给的调用编号，串行与并发两条路都是；出了工具就没有了。
    #[tokio::test]
    async fn tools_can_read_the_model_call_id() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tools = registry(vec![
            Probe {
                seen: seen.clone(),
                cancel_on_run: None,
                name: "grep",
            },
            Probe {
                seen: seen.clone(),
                cancel_on_run: None,
                name: "glob",
            },
            Probe {
                seen: seen.clone(),
                cancel_on_run: None,
                name: "bash",
            },
        ]);
        let calls = vec![
            call("a", "grep", json!({})),
            call("b", "glob", json!({})),
            call("c", "bash", json!({})),
        ];
        let mut thread = crate::agent::Thread::new("x");
        let mut sink = VecSink::default();
        execute_tool_calls(
            &calls,
            &tools,
            &mut thread,
            &mut sink,
            &HookRegistry::default(),
            &CancelToken::new(),
        )
        .await;
        let mut got: Vec<_> = seen.lock().unwrap().iter().flatten().cloned().collect();
        got.sort();
        assert_eq!(got, vec!["a", "b", "c"]);
        assert_eq!(current_call_id(), None);
    }

    /// 工具执行中被取消：后面的工具不跑但要有结果，也不再发下一次请求。
    #[tokio::test]
    async fn cancelling_during_a_tool_stops_without_another_request() {
        let cancel = CancelToken::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tools = registry(vec![
            Probe {
                seen: seen.clone(),
                cancel_on_run: Some(cancel.clone()),
                name: "bash",
            },
            Probe {
                seen: seen.clone(),
                cancel_on_run: None,
                name: "write_file",
            },
        ]);
        let provider = Scripted::new(vec![vec![
            StreamChunk::ToolCallDelta {
                index: 0,
                id: "a".into(),
                name_delta: Some("bash".into()),
                arguments_delta: Some("{}".into()),
            },
            StreamChunk::ToolCallDelta {
                index: 1,
                id: "b".into(),
                name_delta: Some("write_file".into()),
                arguments_delta: Some("{}".into()),
            },
        ]]);
        let mut thread = crate::agent::Thread::new("x");
        let mut sink = VecSink::default();
        let (outcome, _) = run_turn(
            &mut thread,
            &provider,
            &model(100_000),
            &AgentConfig::default(),
            &opts(),
            &tools,
            &mut sink,
            &cancel,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, TurnOutcome::Cancelled));
        assert_eq!(provider.request_count(), 1, "取消之后不该再发请求");
        assert_eq!(seen.lock().unwrap().len(), 1, "第二个工具不该执行");
        assert!(!cancel.is_cancelled(), "令牌要复位，否则下一轮一进去就停");
        let results = thread
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|b| matches!(b, Block::ToolResult { .. }))
            .count();
        assert_eq!(results, 2, "每个 tool_use 都要有 tool_result");
    }

    /// 上游迟迟不给响应头时，取消也要立刻生效。
    #[tokio::test]
    async fn cancelling_while_waiting_for_headers_returns_at_once() {
        struct Hang;
        #[async_trait]
        impl LlmProvider for Hang {
            async fn stream(&self, _req: ChatRequest) -> crate::Result<EventStream> {
                std::future::pending().await
            }
        }
        let cancel = CancelToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            c.set();
        });
        let mut thread = crate::agent::Thread::new("x");
        let mut sink = VecSink::default();
        let (m, cfg, o, tools) = (
            model(100_000),
            AgentConfig::default(),
            opts(),
            ToolRegistry::empty(),
        );
        let run = run_turn(&mut thread, &Hang, &m, &cfg, &o, &tools, &mut sink, &cancel);
        let (outcome, _) = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("取消没有打断等待")
            .unwrap();
        assert!(matches!(outcome, TurnOutcome::Cancelled));
    }

    /// 一次请求拆成几帧报用量（后一帧把输入又报一遍）时，不能重复累加。
    #[tokio::test]
    async fn usage_split_across_frames_is_counted_once() {
        let frame = |input, output| StreamChunk::Usage {
            usage: Usage {
                input_tokens: input,
                output_tokens: output,
                ..Default::default()
            },
        };
        let provider = Scripted::new(vec![vec![
            frame(100, 1),
            StreamChunk::text("hi"),
            frame(100, 50),
            StreamChunk::Finish {
                reason: FinishReason::Stop,
            },
        ]]);
        let mut thread = crate::agent::Thread::new("x");
        let mut sink = VecSink::default();
        let (_, usage) = run_turn(
            &mut thread,
            &provider,
            &model(100_000),
            &AgentConfig::default(),
            &opts(),
            &ToolRegistry::empty(),
            &mut sink,
            &CancelToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 50);
    }

    /// 命中缓存的部分也算进规模：未命中只有一点点时同样要触发压缩。
    #[tokio::test]
    async fn cached_input_counts_towards_compaction() {
        let mut usage = Usage {
            input_tokens: 10,
            ..Default::default()
        };
        usage.cache.read_tokens = 90_000;
        let mut first = vec![StreamChunk::Usage { usage }];
        first.extend(tool_call("a", "bash"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tools = registry(vec![Probe {
            seen,
            cancel_on_run: None,
            name: "bash",
        }]);
        let provider = Scripted::new(vec![first, say("done")]);
        let mut thread = crate::agent::Thread::new("x");
        let mut sink = VecSink::default();
        run_turn(
            &mut thread,
            &provider,
            &model(100_000),
            &AgentConfig::default(),
            &opts(),
            &tools,
            &mut sink,
            &CancelToken::new(),
        )
        .await
        .unwrap();
        let compacted = sink
            .0
            .iter()
            .any(|e| matches!(e, UiEvent::Notice(m) if m.starts_with("[compact]")));
        assert!(compacted, "规模超线却没有压缩");
    }

    /// 「正文 → 思考 → 正文」各成一段：每段结束都要封口。
    #[tokio::test]
    async fn every_text_block_is_closed_on_its_own() {
        let provider = Scripted::new(vec![vec![
            StreamChunk::TextDelta {
                index: 0,
                text: "a".into(),
            },
            StreamChunk::BlockStop { index: 0 },
            StreamChunk::TextDelta {
                index: 1,
                text: "b".into(),
            },
            StreamChunk::BlockStop { index: 1 },
            StreamChunk::Finish {
                reason: FinishReason::Stop,
            },
        ]]);
        let mut thread = crate::agent::Thread::new("x");
        let mut sink = VecSink::default();
        run_turn(
            &mut thread,
            &provider,
            &model(100_000),
            &AgentConfig::default(),
            &opts(),
            &ToolRegistry::empty(),
            &mut sink,
            &CancelToken::new(),
        )
        .await
        .unwrap();
        let ends = sink
            .0
            .iter()
            .filter(|e| matches!(e, UiEvent::AssistantTextEnd))
            .count();
        assert_eq!(ends, 2);
    }

    // ---- 暂时性错误的自动重试 ----

    use llm_adapt_core::{ErrorContext, LLMError};

    /// 一次请求怎么收场：连不上、或给一串帧（帧里可以夹一个读流错误）。
    enum Step {
        Refuse(LLMError),
        Frames(Vec<std::result::Result<StreamChunk, LLMError>>),
    }

    /// 按顺序照着 `Step` 应答的 provider。步骤用完就报错 —— 多发一次请求会露馅。
    struct Flaky {
        steps: Mutex<Vec<Step>>,
        calls: Mutex<usize>,
    }
    impl Flaky {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                steps: Mutex::new(steps),
                calls: Mutex::new(0),
            }
        }
        fn calls(&self) -> usize {
            *self.calls.lock().unwrap()
        }
    }
    #[async_trait]
    impl LlmProvider for Flaky {
        async fn stream(&self, _req: ChatRequest) -> crate::Result<EventStream> {
            *self.calls.lock().unwrap() += 1;
            let mut steps = self.steps.lock().unwrap();
            assert!(!steps.is_empty(), "步骤用完了：多发了一次请求");
            match steps.remove(0) {
                Step::Refuse(e) => Err(e.into()),
                Step::Frames(frames) => Ok(Box::pin(futures::stream::iter(
                    frames.into_iter().map(|f| f.map_err(Into::into)),
                ))),
            }
        }
    }

    fn unavailable() -> LLMError {
        LLMError::Provider {
            message: "503 Service Unavailable".into(),
            ctx: ErrorContext::retryable().with_status(503),
        }
    }

    fn ok_frames(text: &str) -> Step {
        Step::Frames(say(text).into_iter().map(Ok).collect())
    }

    /// 退避压到 1ms，测试不用真等。
    fn fast_retry(max_retries: u32) -> AgentConfig {
        AgentConfig {
            max_retries,
            retry_backoff_ms: 1,
            ..Default::default()
        }
    }

    async fn run_flaky(
        provider: &Flaky,
        cfg: &AgentConfig,
    ) -> (
        crate::Result<(TurnOutcome, Usage)>,
        crate::agent::Thread,
        VecSink,
    ) {
        let mut thread = crate::agent::Thread::new("x");
        thread.append_user("hi");
        let mut sink = VecSink::default();
        let out = run_turn(
            &mut thread,
            provider,
            &model(100_000),
            cfg,
            &opts(),
            &ToolRegistry::empty(),
            &mut sink,
            &CancelToken::new(),
        )
        .await;
        (out, thread, sink)
    }

    fn retry_events(sink: &VecSink) -> Vec<(u32, u32)> {
        sink.0
            .iter()
            .filter_map(|e| match e {
                UiEvent::Retrying { attempt, max, .. } => Some((*attempt, *max)),
                _ => None,
            })
            .collect()
    }

    fn assistant_texts(thread: &crate::agent::Thread) -> Vec<String> {
        thread
            .messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .flat_map(|m| {
                m.content
                    .iter()
                    .filter_map(|b| b.as_text().map(String::from))
            })
            .collect()
    }

    /// 503 之后再发一次就好了：这一轮照常收尾，而不是把错误交给用户。
    #[tokio::test]
    async fn a_503_is_retried_and_the_turn_goes_on() {
        let provider = Flaky::new(vec![
            Step::Refuse(unavailable()),
            Step::Refuse(unavailable()),
            ok_frames("好了"),
        ]);
        let (out, thread, sink) = run_flaky(&provider, &fast_retry(5)).await;
        assert!(matches!(out.unwrap().0, TurnOutcome::Assistant));
        assert_eq!(provider.calls(), 3);
        assert_eq!(retry_events(&sink), vec![(1, 5), (2, 5)]);
        assert_eq!(assistant_texts(&thread), vec!["好了"]);
    }

    /// 流读到一半断了：那半截不进历史，重发之后只留完整的那一份。
    #[tokio::test]
    async fn a_stream_cut_midway_is_retried_without_keeping_the_partial() {
        let provider = Flaky::new(vec![
            Step::Frames(vec![
                Ok(StreamChunk::text("说到一")),
                Err(LLMError::Network {
                    message: "connection reset".into(),
                    // 读流时断线，这一位上游未必填对 —— 按类别也要认。
                    ctx: ErrorContext::default(),
                }),
            ]),
            ok_frames("完整的回答"),
        ]);
        let (out, thread, sink) = run_flaky(&provider, &fast_retry(5)).await;
        assert!(matches!(out.unwrap().0, TurnOutcome::Assistant));
        assert_eq!(assistant_texts(&thread), vec!["完整的回答"]);
        // 半截正文要先封口、再报重试：宿主靠这个顺序撤掉它。
        let order: Vec<&str> = sink
            .0
            .iter()
            .filter_map(|e| match e {
                UiEvent::AssistantTextDelta(_) => Some("delta"),
                UiEvent::AssistantTextEnd => Some("end"),
                UiEvent::Retrying { .. } => Some("retry"),
                _ => None,
            })
            .collect();
        assert_eq!(order, vec!["delta", "end", "retry", "delta", "end"]);
    }

    /// 厂商在流里报错、流也没正常收尾（Anthropic 的 overloaded_error）：同样重发。
    #[tokio::test]
    async fn an_in_stream_error_without_finish_is_retried() {
        let provider = Flaky::new(vec![
            Step::Frames(vec![Ok(StreamChunk::Error {
                error: "Overloaded".into(),
            })]),
            ok_frames("ok"),
        ]);
        let (out, thread, sink) = run_flaky(&provider, &fast_retry(5)).await;
        assert!(matches!(out.unwrap().0, TurnOutcome::Assistant));
        assert_eq!(retry_events(&sink).len(), 1);
        assert_eq!(assistant_texts(&thread), vec!["ok"]);
    }

    /// 鉴权错重发多少次都一样：只试一次，原样交出去。
    #[tokio::test]
    async fn hopeless_errors_are_not_retried() {
        let provider = Flaky::new(vec![Step::Refuse(LLMError::Auth {
            message: "bad key".into(),
            ctx: ErrorContext::default().with_status(401),
        })]);
        let (out, _, sink) = run_flaky(&provider, &fast_retry(5)).await;
        assert!(out.is_err());
        assert_eq!(provider.calls(), 1);
        assert!(retry_events(&sink).is_empty());
    }

    /// 额度用完还不行：把最后那次的错误交出去，一共发了 1 + max_retries 次。
    #[tokio::test]
    async fn gives_up_after_max_retries() {
        let provider = Flaky::new(vec![
            Step::Refuse(unavailable()),
            Step::Refuse(unavailable()),
            Step::Refuse(unavailable()),
        ]);
        let (out, _, sink) = run_flaky(&provider, &fast_retry(2)).await;
        let err = out.unwrap_err();
        assert!(err.to_string().contains("503"), "{err}");
        assert_eq!(provider.calls(), 3);
        assert_eq!(retry_events(&sink), vec![(1, 2), (2, 2)]);
    }

    /// `max_retries = 0` 关掉重试。
    #[tokio::test]
    async fn zero_max_retries_disables_retrying() {
        let provider = Flaky::new(vec![Step::Refuse(unavailable())]);
        let (out, _, sink) = run_flaky(&provider, &fast_retry(0)).await;
        assert!(out.is_err());
        assert_eq!(provider.calls(), 1);
        assert!(retry_events(&sink).is_empty());
    }

    /// 等重试的这段也听取消：按了停止不用把退避等完。
    #[tokio::test]
    async fn cancelling_during_backoff_stops_at_once() {
        let provider = Flaky::new(vec![Step::Refuse(unavailable())]);
        let cfg = AgentConfig {
            max_retries: 5,
            retry_backoff_ms: 20_000,
            ..Default::default()
        };
        let cancel = CancelToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            c.set();
        });
        let mut thread = crate::agent::Thread::new("x");
        let mut sink = VecSink::default();
        let (m, o, tools) = (model(100_000), opts(), ToolRegistry::empty());
        let run = run_turn(
            &mut thread,
            &provider,
            &m,
            &cfg,
            &o,
            &tools,
            &mut sink,
            &cancel,
        );
        let (outcome, _) = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("取消没有打断退避")
            .unwrap();
        assert!(matches!(outcome, TurnOutcome::Cancelled));
        assert_eq!(provider.calls(), 1);
    }

    /// 退避翻倍、有上限；上游点名要等更久时听它的（也有上限）。
    #[test]
    fn retry_delay_backs_off_and_honours_retry_after() {
        let cfg = AgentConfig {
            retry_backoff_ms: 1000,
            ..Default::default()
        };
        let ms = |attempt, err: Option<&crate::CarterError>| {
            retry_delay(&cfg, attempt, err).as_millis() as u64
        };
        assert_eq!(ms(1, None), 1000);
        assert_eq!(ms(2, None), 2000);
        assert_eq!(ms(3, None), 4000);
        assert_eq!(ms(20, None), MAX_RETRY_DELAY_MS);
        let limited = |after| {
            crate::CarterError::from(LLMError::RateLimit {
                message: "slow down".into(),
                retry_after_ms: Some(after),
                ctx: ErrorContext::retryable().with_status(429),
            })
        };
        assert_eq!(ms(1, Some(&limited(7000))), 7000);
        assert_eq!(ms(1, Some(&limited(600_000))), MAX_RETRY_AFTER_MS);
    }
}
