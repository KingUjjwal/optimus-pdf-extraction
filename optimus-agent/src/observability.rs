use crate::config::TokenUsage;
use crate::llm::LlmProvider;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LlmCallType {
    SchemaDiscovery,
    CodeGeneration,
    CompilationFix,
    ExtractionFix,
}

impl std::fmt::Display for LlmCallType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SchemaDiscovery => write!(f, "schema_discovery"),
            Self::CodeGeneration => write!(f, "code_generation"),
            Self::CompilationFix => write!(f, "compilation_fix"),
            Self::ExtractionFix => write!(f, "extraction_fix"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LlmErrorKind {
    Timeout,
    Auth,
    RateLimit,
    ParseError,
    Other(String),
}

impl std::fmt::Display for LlmErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "timeout"),
            Self::Auth => write!(f, "auth"),
            Self::RateLimit => write!(f, "rate_limit"),
            Self::ParseError => write!(f, "parse_error"),
            Self::Other(s) => write!(f, "other:{}", s),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// A recorded LLM API call with token usage and error info.
pub struct LlmCallRecord {
    pub call_type: LlmCallType,
    pub model: String,
    pub system_chars: usize,
    pub user_chars: usize,
    pub response_chars: usize,
    pub latency_ms: u64,
    pub token_usage: TokenUsage,
    pub success: bool,
    pub error_kind: Option<LlmErrorKind>,
    pub error_message: Option<String>,
    pub timestamp: String,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub response_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// Aggregated statistics across LLM calls.
pub struct LlmAggregateStats {
    pub total_calls: u64,
    pub successful_calls: u64,
    pub failed_calls: u64,
    pub total_input_tokens: usize,
    pub total_output_tokens: usize,
    pub total_cost_cents: u32,
    pub avg_latency_ms: f64,
}

/// In-memory and persistent LLM call history.
pub struct LlmCallHistory {
    inner: Arc<Mutex<VecDeque<LlmCallRecord>>>,
    max_entries: usize,
    persist_path: Option<std::path::PathBuf>,
    writer_tx: Option<std::sync::mpsc::SyncSender<String>>,
    stats_cache: Mutex<Option<LlmAggregateStats>>,
}

fn spawn_history_writer(path: std::path::PathBuf) -> std::sync::mpsc::SyncSender<String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(1024);
    let _ = std::thread::Builder::new()
        .name("optimus-llm-history-writer".into())
        .spawn(move || {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .ok();
            while let Ok(line) = rx.recv() {
                if file.is_none() {
                    file = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                        .ok();
                }
                if let Some(ref mut f) = file {
                    if let Err(e) = writeln!(f, "{}", line) {
                        tracing::warn!("Failed to persist LLM call record: {}", e);
                    }
                    // Batch flush when channel drains so back-to-back calls coalesce syscalls.
                    while let Ok(extra) = rx.try_recv() {
                        if let Err(e) = writeln!(f, "{}", extra) {
                            tracing::warn!("Failed to persist LLM call record: {}", e);
                            break;
                        }
                    }
                    let _ = f.flush();
                }
            }
        });
    tx
}

impl LlmCallHistory {
    #[tracing::instrument(skip_all)]
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::new())),
            max_entries,
            persist_path: None,
            writer_tx: None,
            stats_cache: Mutex::new(None),
        }
    }

    #[tracing::instrument(skip_all)]
    pub fn with_persistence(max_entries: usize, path: &Path) -> Self {
        let mut history = Self::new(max_entries);
        history.load_from_disk(path);
        history.persist_path = Some(path.to_path_buf());
        history.writer_tx = Some(spawn_history_writer(path.to_path_buf()));
        history
    }

    /// Locks the in-memory history, recovering from a poisoned mutex. A panic
    /// anywhere while the lock was held must not turn every later LLM call into
    /// a panic — the recorded data is still structurally valid.
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, VecDeque<LlmCallRecord>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn load_from_disk(&self, path: &Path) {
        if !path.exists() {
            return;
        }
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(_) => return,
        };
        let line_count = content.lines().count();
        let retained: Vec<LlmCallRecord> = {
            let mut inner = self.lock_inner();
            for line in content.lines() {
                if let Ok(record) = serde_json::from_str::<LlmCallRecord>(line) {
                    inner.push_back(record);
                    if inner.len() > self.max_entries {
                        inner.pop_front();
                    }
                }
            }
            // The on-disk log was previously never compacted, so it grew without
            // bound even though memory is capped. If it is oversized, rewrite it
            // to exactly the records still retained.
            if line_count > self.max_entries {
                inner.iter().cloned().collect()
            } else {
                Vec::new()
            }
        };

        if line_count > self.max_entries {
            let compacted: String = retained
                .iter()
                .filter_map(|r| serde_json::to_string(r).ok())
                .map(|line| line + "\n")
                .collect();
            if let Err(e) = std::fs::write(path, compacted) {
                tracing::warn!("Failed to compact LLM history {:?}: {}", path, e);
            }
        }
    }

    #[tracing::instrument(skip_all)]
    pub fn push(&self, record: LlmCallRecord) {
        let serialized = if self.writer_tx.is_some() || self.persist_path.is_some() {
            serde_json::to_string(&record).ok()
        } else {
            None
        };
        {
            let mut inner = self.lock_inner();
            inner.push_back(record);
            while inner.len() > self.max_entries {
                inner.pop_front();
            }
        }
        *self.stats_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(json) = serialized {
            if let Some(ref tx) = self.writer_tx {
                let _ = tx.try_send(json);
            } else if let Some(ref path) = self.persist_path {
                if let Err(e) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .and_then(|mut f| writeln!(f, "{}", json))
                {
                    tracing::warn!("Failed to persist LLM call record: {}", e);
                }
            }
        }
    }

    #[tracing::instrument(skip_all)]
    pub fn recent(&self, n: usize) -> Vec<LlmCallRecord> {
        let inner = self.lock_inner();
        inner.iter().rev().take(n).cloned().collect()
    }

    #[tracing::instrument(skip_all)]
    pub fn aggregate(&self) -> LlmAggregateStats {
        if let Some(cached) = self
            .stats_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return cached.clone();
        }
        let computed = {
            let inner = self.lock_inner();
            let total_calls = inner.len() as u64;
            let successful_calls = inner.iter().filter(|r| r.success).count() as u64;
            let failed_calls = total_calls - successful_calls;
            let total_input_tokens = inner.iter().fold(0usize, |acc, r| {
                acc.saturating_add(r.token_usage.input_tokens)
            });
            let total_output_tokens = inner.iter().fold(0usize, |acc, r| {
                acc.saturating_add(r.token_usage.output_tokens)
            });
            let total_cost_cents = inner.iter().fold(0u32, |acc, r| {
                acc.saturating_add(r.token_usage.estimated_cost_cents)
            });
            let total_latency_ms = inner
                .iter()
                .fold(0u64, |acc, r| acc.saturating_add(r.latency_ms));
            let avg_latency_ms = if total_calls > 0 {
                total_latency_ms as f64 / total_calls as f64
            } else {
                0.0
            };
            LlmAggregateStats {
                total_calls,
                successful_calls,
                failed_calls,
                total_input_tokens,
                total_output_tokens,
                total_cost_cents,
                avg_latency_ms,
            }
        };
        *self.stats_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(computed.clone());
        computed
    }
}

/// Hard upper bound for one logical LLM call (including provider-side
/// retries). Large prompts on reasoning models can otherwise hang the compile
/// loop for many minutes; the outermost timeout guarantees the UI gets control
/// back and callers can fall back or report a repair failure.
pub fn llm_call_timeout(call_type: LlmCallType) -> std::time::Duration {
    let secs = match call_type {
        LlmCallType::SchemaDiscovery => 120,
        LlmCallType::CodeGeneration => 60,
        LlmCallType::CompilationFix | LlmCallType::ExtractionFix => 45,
    };
    std::time::Duration::from_secs(secs)
}

fn format_error_chain(err: &anyhow::Error) -> String {
    let mut out = err.to_string();
    for cause in err.chain().skip(1) {
        let cause = cause.to_string();
        if !cause.is_empty() && !out.contains(&cause) {
            out.push_str(": ");
            out.push_str(&cause);
        }
    }
    out
}

fn classify_llm_error(err: &anyhow::Error, message: &str) -> LlmErrorKind {
    let msg = message.to_lowercase();
    if err
        .downcast_ref::<reqwest::Error>()
        .is_some_and(|req| req.is_timeout())
        || msg.contains("timeout")
        || msg.contains("timed out")
        || msg.contains("timedout")
    {
        return LlmErrorKind::Timeout;
    }
    if msg.contains("401") || msg.contains("unauthorized") || msg.contains("auth") {
        return LlmErrorKind::Auth;
    }
    if msg.contains("429") || msg.contains("rate limit") || msg.contains("too many requests") {
        return LlmErrorKind::RateLimit;
    }
    if msg.contains("expected value")
        || msg.contains("invalid type")
        || msg.contains("parse error")
        || msg.contains("expected")
    {
        return LlmErrorKind::ParseError;
    }
    LlmErrorKind::Other(message.to_string())
}

const RESPONSE_PREVIEW_MAX_CHARS: usize = 240;

/// Returns a char-boundary-safe trimmed preview capped at `max_chars` Unicode scalar values.
pub(crate) fn preview_text(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if max_chars == 0 {
        return String::new();
    }
    match trimmed.char_indices().nth(max_chars) {
        Some(_) if max_chars > 1 => {
            let cut_idx = trimmed
                .char_indices()
                .nth(max_chars - 1)
                .map(|(idx, _)| idx)
                .unwrap_or(trimmed.len());
            format!("{}…", trimmed[..cut_idx].trim_end())
        }
        Some((idx, _)) => trimmed[..idx].to_string(),
        None => trimmed.to_string(),
    }
}

#[tracing::instrument(skip_all)]
pub async fn record_llm_call(
    provider: &dyn LlmProvider,
    call_type: LlmCallType,
    system: &str,
    user: &str,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<(String, TokenUsage)> {
    record_llm_call_with_temperature(provider, call_type, system, user, None, history, event_tx)
        .await
}

#[tracing::instrument(skip_all)]
pub async fn record_llm_call_with_temperature(
    provider: &dyn LlmProvider,
    call_type: LlmCallType,
    system: &str,
    user: &str,
    temperature: Option<f32>,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<(String, TokenUsage)> {
    let temperature = temperature.and_then(crate::config::sanitize_temperature);
    let start = Instant::now();
    let timeout = llm_call_timeout(call_type);
    let timed = match temperature {
        Some(t) => {
            tokio::time::timeout(timeout, provider.complete_with_temperature(system, user, t)).await
        }
        None => tokio::time::timeout(timeout, provider.complete(system, user)).await,
    };
    let result = timed.unwrap_or_else(|_| {
        Err(anyhow::anyhow!(
            "LLM call timed out after {}s ({} on {})",
            timeout.as_secs(),
            call_type,
            provider.model_name()
        ))
    });
    let latency_ms = start.elapsed().as_millis() as u64;

    let record = match &result {
        Ok((response, usage)) => {
            tracing::info!(
                llm.call_type = %call_type,
                llm.model = %provider.model_name(),
                llm.latency_ms = latency_ms,
                llm.input_tokens = usage.input_tokens,
                llm.output_tokens = usage.output_tokens,
                llm.cost_cents = usage.estimated_cost_cents,
                llm.status = "success",
                "LLM call completed",
            );
            LlmCallRecord {
                call_type,
                model: provider.model_name().to_string(),
                system_chars: system.len(),
                user_chars: user.len(),
                response_chars: response.len(),
                latency_ms,
                token_usage: usage.clone(),
                success: true,
                error_kind: None,
                error_message: None,
                timestamp: chrono::Utc::now().to_rfc3339(),
                temperature,
                response_preview: Some(preview_text(response, RESPONSE_PREVIEW_MAX_CHARS)),
            }
        }
        Err(e) => {
            let error_message = format_error_chain(e);
            let error_kind = classify_llm_error(e, &error_message);
            let billed_usage = e
                .downcast_ref::<crate::llm::LlmBilledError>()
                .map(|b| b.usage.clone())
                .unwrap_or_default();
            tracing::warn!(
                llm.call_type = %call_type,
                llm.model = %provider.model_name(),
                llm.latency_ms = latency_ms,
                llm.input_tokens = billed_usage.input_tokens,
                llm.output_tokens = billed_usage.output_tokens,
                llm.cost_cents = billed_usage.estimated_cost_cents,
                llm.status = "error",
                llm.error_kind = %error_kind,
                llm.error = %error_message,
                "LLM call failed",
            );
            LlmCallRecord {
                call_type,
                model: provider.model_name().to_string(),
                system_chars: system.len(),
                user_chars: user.len(),
                response_chars: 0,
                latency_ms,
                token_usage: billed_usage,
                success: false,
                error_kind: Some(error_kind),
                error_message: Some(error_message),
                timestamp: chrono::Utc::now().to_rfc3339(),
                temperature,
                response_preview: None,
            }
        }
    };

    if let Some(history) = history {
        history.push(record.clone());
    }
    if let Some(tx) = event_tx {
        let _ = tx.send(record);
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(cost_cents: u32) -> LlmCallRecord {
        LlmCallRecord {
            call_type: LlmCallType::SchemaDiscovery,
            model: "test-model".into(),
            system_chars: 1,
            user_chars: 1,
            response_chars: 1,
            latency_ms: 10,
            token_usage: TokenUsage {
                input_tokens: 1,
                output_tokens: 1,
                estimated_cost_cents: cost_cents,
            },
            success: true,
            error_kind: None,
            error_message: None,
            timestamp: "2026-01-01T00:00:00Z".into(),
            temperature: None,
            response_preview: None,
        }
    }

    #[test]
    fn poisoned_lock_is_recovered() {
        let history = LlmCallHistory::new(8);
        let inner = history.inner.clone();
        // Panic while holding the mutex, poisoning it.
        let _ = std::thread::spawn(move || {
            let _guard = inner.lock().unwrap();
            panic!("poison the history lock");
        })
        .join();

        // All public entry points must recover instead of panicking.
        history.push(sample_record(1));
        assert_eq!(history.recent(5).len(), 1);
        assert_eq!(history.aggregate().total_calls, 1);
    }

    #[test]
    fn aggregate_saturates_totals() {
        let history = LlmCallHistory::new(8);
        let mut record = sample_record(0);
        record.token_usage = TokenUsage {
            input_tokens: usize::MAX,
            output_tokens: usize::MAX,
            estimated_cost_cents: u32::MAX,
        };
        history.push(record.clone());
        history.push(record);

        let agg = history.aggregate();
        assert_eq!(agg.total_input_tokens, usize::MAX);
        assert_eq!(agg.total_output_tokens, usize::MAX);
        assert_eq!(agg.total_cost_cents, u32::MAX);
    }

    #[test]
    fn load_from_disk_compacts_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("llm_history.jsonl");
        let lines: Vec<String> = (0..5)
            .map(|i| serde_json::to_string(&sample_record(i)).unwrap())
            .collect();
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let history = LlmCallHistory::with_persistence(2, &path);
        assert_eq!(history.recent(10).len(), 2);
        // The file is rewritten to exactly the retained (last two) records.
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on_disk.lines().count(), 2);
        assert_eq!(history.aggregate().total_cost_cents, 3 + 4);
    }

    #[test]
    fn legacy_llm_call_record_deserializes_without_new_fields() {
        let legacy_json = r#"{"call_type":"SchemaDiscovery","model":"gpt-4o","system_chars":100,"user_chars":200,"response_chars":50,"latency_ms":321,"token_usage":{"input_tokens":10,"output_tokens":20,"estimated_cost_cents":2},"success":true,"error_kind":null,"error_message":null,"timestamp":"2026-01-01T00:00:00Z"}"#;
        let record: LlmCallRecord =
            serde_json::from_str(legacy_json).expect("legacy LlmCallRecord should deserialize");
        assert_eq!(record.model, "gpt-4o");
        assert!(record.temperature.is_none());
        assert!(record.response_preview.is_none());
    }

    #[tokio::test]
    async fn record_llm_call_with_temperature_populates_metadata_and_safe_preview() {
        struct MockLlm {
            reply: String,
        }

        #[async_trait::async_trait]
        impl LlmProvider for MockLlm {
            async fn complete(&self, _system: &str, _user: &str) -> Result<(String, TokenUsage)> {
                Ok((self.reply.clone(), TokenUsage::default()))
            }

            async fn complete_with_temperature(
                &self,
                _system: &str,
                _user: &str,
                _temperature: f32,
            ) -> Result<(String, TokenUsage)> {
                Ok((self.reply.clone(), TokenUsage::default()))
            }

            fn model_name(&self) -> &str {
                "mock-obs"
            }

            fn cost_config(&self) -> (f64, f64) {
                (0.0, 0.0)
            }
        }

        let long_utf8 = "é".repeat(300);
        let llm = MockLlm { reply: long_utf8 };
        let history = LlmCallHistory::new(4);

        let _ = record_llm_call_with_temperature(
            &llm,
            LlmCallType::SchemaDiscovery,
            "sys",
            "usr",
            Some(0.8),
            Some(&history),
            None,
        )
        .await
        .unwrap();

        let recent = history.recent(1);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].temperature, Some(0.8));
        let preview = recent[0]
            .response_preview
            .as_deref()
            .expect("preview should be populated");
        assert!(preview.chars().count() <= RESPONSE_PREVIEW_MAX_CHARS);
        assert!(preview.ends_with('…'));

        // NaN and out-of-range values must be sanitized before persisting.
        let _ = record_llm_call_with_temperature(
            &llm,
            LlmCallType::SchemaDiscovery,
            "sys",
            "usr",
            Some(f32::NAN),
            Some(&history),
            None,
        )
        .await
        .unwrap();
        assert_eq!(history.recent(1)[0].temperature, None);

        let _ = record_llm_call_with_temperature(
            &llm,
            LlmCallType::SchemaDiscovery,
            "sys",
            "usr",
            Some(99.0),
            Some(&history),
            None,
        )
        .await
        .unwrap();
        assert_eq!(history.recent(1)[0].temperature, Some(2.0));
    }

    #[tokio::test]
    async fn record_llm_call_preserves_billed_tokens_on_error() {
        struct BilledErrorLlm;

        #[async_trait::async_trait]
        impl LlmProvider for BilledErrorLlm {
            async fn complete(&self, _system: &str, _user: &str) -> Result<(String, TokenUsage)> {
                Err(crate::llm::LlmBilledError {
                    usage: TokenUsage {
                        input_tokens: 120,
                        output_tokens: 45,
                        estimated_cost_cents: 3,
                    },
                    message: "empty completion".into(),
                }
                .into())
            }

            fn model_name(&self) -> &str {
                "mock-billed-err"
            }

            fn cost_config(&self) -> (f64, f64) {
                (0.0, 0.0)
            }
        }

        let history = LlmCallHistory::new(4);
        let res = record_llm_call_with_temperature(
            &BilledErrorLlm,
            LlmCallType::CodeGeneration,
            "sys",
            "usr",
            None,
            Some(&history),
            None,
        )
        .await;
        assert!(res.is_err());

        let agg = history.aggregate();
        assert_eq!(agg.total_calls, 1);
        assert_eq!(agg.failed_calls, 1);
        assert_eq!(agg.total_input_tokens, 120);
        assert_eq!(agg.total_output_tokens, 45);
        assert_eq!(agg.total_cost_cents, 3);
    }
}
