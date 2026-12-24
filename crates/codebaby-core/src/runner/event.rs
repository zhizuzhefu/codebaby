//! 运行期事件协议：CLI（`run --json-stream` 逐行 NDJSON）与 Desktop（进程内 channel）共用。
//!
//! 事件序列：`runStarted` → [`stepStarted`] (`caseStarted` → `log`* → [`uiStep` | `loopProgress`]* → `caseFinished`)* [`stepFinished`] … → `notice`* → `runFinished`
//! （`uiStep` 仅 Web / Android 界面用例出现：每做完一步就发一条，不必等用例结束；截图已写入证据目录）
//! （`loopProgress`：界面用例里最外层 `repeat` 每开始一轮一条，循环里的步骤本身不逐条推送）
//! （`stepStarted` / `stepFinished` 仅流程 / verify 运行出现）
use crate::engine::ui::StepRecord;
use crate::engine::{Frame, StreamFormat};
use crate::report::{CaseReport, RunReport};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "camelCase")]
pub enum RunEvent {
    #[serde(rename_all = "camelCase")]
    RunStarted {
        id: String,
        env: String,
        source: String,
        planned: usize,
    },
    /// 流程步骤开始（index 从 0 起）
    #[serde(rename_all = "camelCase")]
    StepStarted {
        index: usize,
        total: usize,
        label: String,
        run: String,
        planned: usize,
    },
    #[serde(rename_all = "camelCase")]
    StepFinished {
        index: usize,
        passed: usize,
        failed: usize,
        skipped: usize,
    },
    #[serde(rename_all = "camelCase")]
    CaseStarted { file: String, name: String },
    #[serde(rename_all = "camelCase")]
    Log { file: String, line: String },
    /// HTTP 流式响应头到达（TTFB 时刻发出，不等流结束）
    #[serde(rename_all = "camelCase")]
    StreamStarted {
        file: String,
        status: u16,
        format: StreamFormat,
        ttfb_ms: u64,
        headers: Vec<(String, String)>,
    },
    /// HTTP 流式响应解析到单帧（实时推送）
    #[serde(rename_all = "camelCase")]
    StreamFrame { file: String, frame: Frame },
    /// 界面用例刚完成的一步（`dir` 是证据目录，`step.screenshot` 在其中；用例结束后同样的记录在 `caseFinished` 的 `response.evidence` 里）
    #[serde(rename_all = "camelCase")]
    UiStep {
        file: String,
        dir: String,
        step: StepRecord,
    },
    /// 最外层 `repeat` 每开始一轮发一条：长时间监控时循环里的步骤不逐条推送，实时面板 / 终端靠它看出还在跑、跑到哪了
    #[serde(rename_all = "camelCase")]
    LoopProgress {
        file: String,
        dir: String,
        round: u32,
        elapsed_ms: u64,
        text: String,
    },
    #[serde(rename_all = "camelCase")]
    CaseFinished { result: CaseReport },
    /// 非用例级提示（teardown 失败等）
    #[serde(rename_all = "camelCase")]
    Notice { message: String },
    #[serde(rename_all = "camelCase")]
    RunFinished { report: RunReport },
}

/// 事件回调（跨线程：并行模式下由工作线程触发）
pub type EventHook = Arc<dyn Fn(&RunEvent) + Send + Sync>;

/// 协作式取消：在用例/数据行边界检查，进行中的单个请求不打断
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}
