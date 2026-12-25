pub(crate) mod environment;
use crate::telemetry::dc_log;
use environment::WorkspaceIdentity;
use crate::prom_stub::{IntCounterVec, IntGauge, register_int_counter_vec, register_int_gauge};
use std::sync::Arc;
use std::sync::LazyLock;
use xai_file_utils::queue::{EnqueueOutcome, UploadQueue};
/// `…_pending_bytes` is the series the mandatory queue-memory alert fires on.
static UPLOAD_QUEUE_PENDING_BYTES: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "grok_workspace_upload_queue_pending_bytes",
        "Bytes spilled to the upload queue and not yet uploaded"
    )
    .unwrap()
});
static UPLOAD_QUEUE_PENDING: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "grok_workspace_upload_queue_pending",
        "Items in the upload queue not yet uploaded"
    )
    .unwrap()
});
/// Per-phase terminal upload outcome: `succeeded` (bytes accepted, not GCS-confirmed) / `failed` / `skipped`.
static UPLOAD_OUTCOME_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "grok_workspace_upload_outcome_total",
        "Workspace upload terminal outcomes, by phase and outcome",
        &["phase", "outcome"]
    )
    .unwrap()
});
/// Per-phase upload failures, by error category (`archive_failed` / `enqueue_failed` / `upload_failed`).
static UPLOAD_FAILED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "grok_workspace_upload_failed_total",
        "Workspace upload failures, by phase and error category",
        &["phase", "error_category"]
    )
    .unwrap()
});
/// Per-phase deliberate upload skips (policy / missing-config only).
/// Failure declines are counted as failures, not here.
static UPLOAD_SKIPPED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "grok_workspace_upload_skipped_total",
        "Workspace uploads deliberately skipped, by phase and skip reason",
        &["phase", "skip_reason"]
    )
    .unwrap()
});
/// Record a terminal upload outcome; call sites pair it with the matching [`record_upload_failed`] / [`record_upload_skipped`] when one applies.
pub(crate) fn record_upload_outcome(phase: &str, outcome: &str) {
    UPLOAD_OUTCOME_TOTAL
        .with_label_values(&[phase, outcome])
        .inc();
}
pub(crate) fn record_upload_failed(phase: &str, error_category: &str) {
    UPLOAD_FAILED_TOTAL
        .with_label_values(&[phase, error_category])
        .inc();
}
pub(crate) fn record_upload_skipped(phase: &str, skip_reason: &str) {
    UPLOAD_SKIPPED_TOTAL
        .with_label_values(&[phase, skip_reason])
        .inc();
}
/// Zero-init this module's metric families. See [`crate::init_metrics`].
pub(crate) fn init_metrics() {
    UPLOAD_QUEUE_PENDING_BYTES.set(UPLOAD_QUEUE_PENDING_BYTES.get());
    UPLOAD_QUEUE_PENDING.set(UPLOAD_QUEUE_PENDING.get());
    for outcome in ["succeeded", "failed", "skipped"] {
        UPLOAD_OUTCOME_TOTAL
            .with_label_values(&["tool_state", outcome])
            .inc_by(0);
    }
    UPLOAD_FAILED_TOTAL
        .with_label_values(&["tool_state", "enqueue_failed"])
        .inc_by(0);
    for reason in ["no_upload_queue", "no_session"] {
        UPLOAD_SKIPPED_TOTAL
            .with_label_values(&["tool_state", reason])
            .inc_by(0);
    }
    for outcome in ["succeeded", "failed"] {
        UPLOAD_OUTCOME_TOTAL
            .with_label_values(&["workspace_environment", outcome])
            .inc_by(0);
    }
    UPLOAD_FAILED_TOTAL
        .with_label_values(&["workspace_environment", "enqueue_failed"])
        .inc_by(0);
}
pub(crate) struct QueueStatsSamplerGuard {
    task: tokio::task::JoinHandle<()>,
}
impl QueueStatsSamplerGuard {
    pub(crate) fn abort(&self) {
        self.task.abort();
    }
}
impl Drop for QueueStatsSamplerGuard {
    fn drop(&mut self) {
        self.abort();
    }
}
/// Spawn a sampler that mirrors the queue's pending/pending-bytes stats into the Prometheus gauges every `interval`.
/// It also emits a matching queue-aggregate telemetry snapshot so queue pressure is visible in the same log stream as upload outcomes.
pub(crate) fn spawn_queue_stats_sampler(
    queue: Arc<UploadQueue>,
    interval: std::time::Duration,
) -> QueueStatsSamplerGuard {
    let stats = queue.stats_arc();
    let sample_period_secs = interval.as_secs();
    let task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let pending_bytes = stats
                .pending_bytes
                .load(std::sync::atomic::Ordering::Relaxed);
            let pending = stats.pending.load(std::sync::atomic::Ordering::Relaxed);
            UPLOAD_QUEUE_PENDING_BYTES.set(pending_bytes as i64);
            UPLOAD_QUEUE_PENDING.set(pending as i64);
            dc_log!(
                info,
                pending,
                pending_bytes,
                sample_period_secs,
                "workspace: upload queue pending stats"
            );
        }
    });
    QueueStatsSamplerGuard { task }
}
/// Enqueue the flushed tool-state bytes at `"{session_id}/turn_{turn_number}/tool_state.json"`.
/// The local spill file is named `resources_state.json`, but the durable artifact is `tool_state.json` to match the environment naming scheme.
/// `Enqueued`/`FellBackToInline` are success; `Failed` is an error.
pub(crate) async fn upload_tool_state_queued(
    state_bytes: Vec<u8>,
    session_id: String,
    turn_number: u64,
    upload_queue: Arc<UploadQueue>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let object_path = format!("{session_id}/turn_{turn_number}/tool_state.json");
    let bytes_len = state_bytes.len();
    let region = xai_grok_telemetry::region::Region::from_span(tracing::info_span!(
        "workspace.tool_state_upload",
        bytes = tracing::field::Empty,
    ));
    region.span().record("bytes", bytes_len as i64);
    match upload_queue
        .enqueue_bytes_blocking(
            &state_bytes,
            &object_path,
            "application/json",
            "tool_state",
            &session_id,
            turn_number,
        )
        .await
    {
        EnqueueOutcome::Enqueued => {
            dc_log!(
                info,
                session_id = %session_id,
                turn_number,
                bytes = bytes_len,
                "workspace: tool_state upload enqueued"
            );
            record_upload_outcome("tool_state", "succeeded");
            Ok(())
        }
        EnqueueOutcome::FellBackToInline => {
            dc_log!(
                info,
                session_id = %session_id,
                turn_number,
                bytes = bytes_len,
                "workspace: tool_state upload fell back to inline"
            );
            record_upload_outcome("tool_state", "succeeded");
            Ok(())
        }
        EnqueueOutcome::Deduplicated => {
            dc_log!(
                info,
                session_id = %session_id,
                turn_number,
                "workspace: tool_state upload deduplicated, identical upload already in flight"
            );
            record_upload_outcome("tool_state", "succeeded");
            Ok(())
        }
        EnqueueOutcome::Skipped { reason } => {
            dc_log!(
                info,
                session_id = %session_id,
                turn_number,
                skip_reason = reason.as_str(),
                "workspace: tool_state upload skipped"
            );
            record_upload_skipped("tool_state", &reason);
            record_upload_outcome("tool_state", "skipped");
            Ok(())
        }
        EnqueueOutcome::Failed { reason } => Err(reason.into()),
    }
}
