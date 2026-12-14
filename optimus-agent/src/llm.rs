use crate::config::{LlmConfig, TokenUsage};
use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Transient HTTP statuses worth retrying (rate limit + server errors).
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
}

/// Exponential backoff with ±20% jitter: 500ms, 1s, 2s, ... capped at 8s.
/// Jitter stops a batch of parallel documents from retrying in lockstep.
fn retry_backoff(attempt: u32) -> Duration {
    let base = 500u64
        .saturating_mul(1u64 << attempt.saturating_sub(1).min(4))
        .min(8_000);
    let jitter = base / 5;
    if jitter == 0 {
        return Duration::from_millis(base);
    }
    let offset = pseudo_random() % (jitter * 2 + 1);
    Duration::from_millis(base - jitter + offset)
}

/// Dependency-free splitmix64 seeded from runtime entropy — decorrelates retry
/// jitter and produces unique per-run OpenCode session IDs.
fn pseudo_random() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;
    use std::time::{SystemTime, UNIX_EPOCH};

    static STATE: OnceLock<AtomicU64> = OnceLock::new();
    let state = STATE.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64 ^ ((d.as_nanos() >> 64) as u64))
            .unwrap_or(0);
        let pid = std::process::id() as u64;
        let seed = nanos ^ pid.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x9E37_79B9_7F4A_7C15;
        AtomicU64::new(seed)
    });

    let mut x = state.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Honour a server-provided `Retry-After` (seconds form), capped so a hostile
/// or buggy value cannot stall the compile loop indefinitely.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let secs = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(Duration::from_secs(secs.min(60)))
}

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    max_tokens: u32,
    temperature: f32,
}

#[derive(Debug, Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
    usage: Option<UsageInfo>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatChoiceMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
}

/// Error returned when an LLM response is rejected (e.g. empty reasoning content)
/// after the provider still reported token consumption.
#[derive(Debug)]
pub(crate) struct LlmBilledError {
    pub message: String,
    pub usage: TokenUsage,
}

impl std::fmt::Display for LlmBilledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LlmBilledError {}

fn extract_chat_content(choice: ChatChoice) -> Result<String> {
    let has_reasoning = choice
        .message
        .reasoning_content
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || choice
            .message
            .reasoning
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    let content = choice.message.content.unwrap_or_default();
    if content.trim().is_empty() {
        // Reasoning models can spend the whole output budget on hidden
        // reasoning and return an empty or null `content`; silently compiling
        // the empty string wasted a full compile loop in testing.
        return Err(anyhow::anyhow!(
            "LLM returned empty content (finish_reason={:?}, has_reasoning={}); increase max_tokens or lower reasoning effort",
            choice.finish_reason,
            has_reasoning
        ));
    }
    Ok(content)
}

#[derive(Debug, Deserialize)]
struct UsageInfo {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
}

#[derive(Debug, Serialize)]
struct AnthropicRequest<'a> {
    model: &'a str,
    system: &'a str,
    messages: Vec<AnthropicMessage<'a>>,
    max_tokens: u32,
    temperature: f32,
}

#[derive(Debug, Serialize)]
struct AnthropicMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    content: Vec<AnthropicContent>,
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Deserialize)]
struct AnthropicContent {
    text: String,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(&self, system: &str, user: &str) -> Result<(String, TokenUsage)>;
    async fn complete_with_temperature(
        &self,
        system: &str,
        user: &str,
        _temperature: f32,
    ) -> Result<(String, TokenUsage)> {
        self.complete(system, user).await
    }
    fn model_name(&self) -> &str;
    fn cost_config(&self) -> (f64, f64);
}

struct ProviderBase {
    api_key: String,
    base_url: String,
    model: String,
    max_tokens: u32,
    temperature: f32,
    client: reqwest::Client,
    input_cost_per_1m: f64,
    output_cost_per_1m: f64,
    /// Additional request headers (e.g. OpenCode Go's session affinity).
    extra_headers: Vec<(String, String)>,
}

/// OpenCode Go requires an `x-opencode-session` header; requests without it
/// are rejected with `MissingSessionID`. Allow an explicit
/// `OPTIMUS_LLM_SESSION_ID` env override; otherwise derive a unique
/// per-provider-instance session ID for `opencode.ai` endpoints. Other
/// providers get no extra header.
fn session_id_for(base_url: &str) -> Option<String> {
    if let Ok(id) = std::env::var("OPTIMUS_LLM_SESSION_ID") {
        let id = id.trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    if base_url.contains("opencode.ai") {
        Some(format!("{:016x}{:016x}", pseudo_random(), pseudo_random()))
    } else {
        None
    }
}

impl ProviderBase {
    fn new(config: &LlmConfig) -> Self {
        // A hung provider must not stall the compile loop forever: bound the
        // whole request and the connect phase.
        // Code generation (especially a full table extractor) routinely takes
        // over 90 seconds on reasoning-capable models; time out only after a
        // generous window so the compile loop is not starved by transport.
        static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        let client = CLIENT
            .get_or_init(|| {
                reqwest::Client::builder()
                    .timeout(Duration::from_secs(180))
                    .connect_timeout(Duration::from_secs(10))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new())
            })
            .clone();
        let base_url = config.base_url.trim_end_matches('/').to_string();
        let mut extra_headers = Vec::new();
        if let Some(session) = session_id_for(&base_url) {
            extra_headers.push(("x-opencode-session".to_string(), session));
        }
        let temperature = crate::config::sanitize_temperature(config.temperature)
            .unwrap_or(crate::config::DEFAULT_LLM_TEMPERATURE);
        Self {
            api_key: config.api_key.clone().unwrap_or_default(),
            base_url,
            model: config.model.clone(),
            max_tokens: config.max_tokens_per_call,
            temperature,
            client,
            input_cost_per_1m: config.input_cost_per_1m,
            output_cost_per_1m: config.output_cost_per_1m,
            extra_headers,
        }
    }

    fn resolve_temperature(&self, temperature: f32) -> f32 {
        crate::config::sanitize_temperature(temperature).unwrap_or(self.temperature)
    }

    /// Sends a request built by `make`, retrying transient failures (429/5xx,
    /// timeouts, connection resets) with exponential backoff.
    async fn send_with_retry(
        &self,
        make: impl Fn() -> reqwest::RequestBuilder,
        max_attempts: u32,
    ) -> Result<reqwest::Response> {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match make().send().await {
                Ok(resp) => {
                    if resp.status().is_success() || !is_retryable_status(resp.status()) {
                        return Ok(resp);
                    }
                    if attempt >= max_attempts {
                        return Ok(resp);
                    }
                    let delay =
                        retry_after(resp.headers()).unwrap_or_else(|| retry_backoff(attempt));
                    tracing::warn!(
                        "LLM request got {} (attempt {}/{}), retrying in {:?}",
                        resp.status(),
                        attempt,
                        max_attempts,
                        delay,
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(e) => {
                    let transient = e.is_timeout() || e.is_connect() || e.is_request();
                    if !transient || attempt >= max_attempts {
                        return Err(e.into());
                    }
                    let delay = retry_backoff(attempt);
                    tracing::warn!(
                        "LLM request failed (attempt {}/{}): {} — retrying in {:?}",
                        attempt,
                        max_attempts,
                        e,
                        delay,
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    fn estimate_tokens(&self, text: &str) -> usize {
        let chars = text.chars().count();
        let cjk = text.chars().filter(|c| c > &'\u{2E80}').count();
        let ascii = chars - cjk;
        (ascii / 4) + (cjk / 2)
    }

    /// Converts token usage to cents, rounding **up** (a conservative upper
    /// bound). Rounding to nearest meant any call cheaper than half a cent
    /// recorded 0, so the per-layout budget could never trigger. The result is
    /// saturated at `u32::MAX` rather than wrapping on absurd usage/pricing.
    fn compute_cost(&self, input_tokens: usize, output_tokens: usize) -> u32 {
        let input_cost = (input_tokens as f64 / 1_000_000.0) * self.input_cost_per_1m;
        let output_cost = (output_tokens as f64 / 1_000_000.0) * self.output_cost_per_1m;
        let cents = ((input_cost + output_cost) * 100.0).ceil();
        if cents.is_nan() || cents <= 0.0 {
            // Zero usage (and nonsense negative/NaN pricing) costs nothing.
            return 0;
        }
        // `f64 -> u32` casts saturate, but clamp explicitly so the intent is
        // obvious and independent of cast semantics.
        cents.min(u32::MAX as f64) as u32
    }

    fn fallback_usage(&self, system: &str, user: &str, response: &str) -> TokenUsage {
        let input_tokens = self.estimate_tokens(system) + self.estimate_tokens(user);
        let output_tokens = self.estimate_tokens(response);
        TokenUsage {
            input_tokens,
            output_tokens,
            estimated_cost_cents: self.compute_cost(input_tokens, output_tokens),
        }
    }
}

/// OpenAI-compatible chat completion provider.
pub struct ChatProvider {
    base: ProviderBase,
}

impl ChatProvider {
    #[tracing::instrument(skip_all)]
    pub fn new(config: &LlmConfig) -> Self {
        Self {
            base: ProviderBase::new(config),
        }
    }
}

#[async_trait]
impl LlmProvider for ChatProvider {
    #[tracing::instrument(skip(self, system, user), fields(model = %self.base.model))]
    async fn complete(&self, system: &str, user: &str) -> Result<(String, TokenUsage)> {
        self.complete_with_temperature(system, user, self.base.temperature)
            .await
    }

    #[tracing::instrument(skip(self, system, user), fields(model = %self.base.model, temperature = %temperature))]
    async fn complete_with_temperature(
        &self,
        system: &str,
        user: &str,
        temperature: f32,
    ) -> Result<(String, TokenUsage)> {
        let temperature = self.base.resolve_temperature(temperature);
        let endpoint = format!("{}/chat/completions", self.base.base_url);
        tracing::info!(
            "LLM request → {} | system={} chars | user={} chars | max_tokens={} | temp={}",
            self.base.model,
            system.len(),
            user.len(),
            self.base.max_tokens,
            temperature,
        );
        tracing::debug!("LLM system prompt:\n{}", system);
        tracing::debug!("LLM user prompt:\n{}", user);

        let messages = vec![
            ChatMessage {
                role: "system",
                content: system,
            },
            ChatMessage {
                role: "user",
                content: user,
            },
        ];

        let body = ChatRequest {
            model: &self.base.model,
            messages,
            max_tokens: self.base.max_tokens,
            temperature,
        };
        // Serialize once outside the retry loop instead of re-serializing on every 429/5xx retry.
        let body_bytes = serde_json::to_vec(&body)?;

        let response = self
            .base
            .send_with_retry(
                || {
                    let mut req = self
                        .base
                        .client
                        .post(&endpoint)
                        .header("Authorization", format!("Bearer {}", self.base.api_key))
                        .header("Content-Type", "application/json")
                        .body(body_bytes.clone());
                    for (name, value) in &self.base.extra_headers {
                        req = req.header(name, value);
                    }
                    req
                },
                3,
            )
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            tracing::error!("LLM API error {} from {}: {}", status, endpoint, text);
            return Err(anyhow::anyhow!(
                "LLM API error {} from {}: {}",
                status,
                endpoint,
                text
            ));
        }

        let resp: ChatResponse = response.json().await?;
        let reported_usage = resp.usage.as_ref().map(|u| {
            let input_tokens = u.prompt_tokens.unwrap_or(0) as usize;
            let output_tokens = u.completion_tokens.unwrap_or(0) as usize;
            TokenUsage {
                input_tokens,
                output_tokens,
                estimated_cost_cents: self.base.compute_cost(input_tokens, output_tokens),
            }
        });
        let choice = resp.choices.into_iter().next().ok_or_else(|| {
            let msg = "LLM response contained no choices".to_string();
            if let Some(usage) = reported_usage.clone() {
                anyhow::Error::new(LlmBilledError {
                    message: msg,
                    usage,
                })
            } else {
                anyhow::anyhow!(msg)
            }
        })?;
        let content = match extract_chat_content(choice) {
            Ok(c) => c,
            Err(e) => {
                if let Some(usage) = reported_usage {
                    return Err(anyhow::Error::new(LlmBilledError {
                        message: e.to_string(),
                        usage,
                    }));
                }
                return Err(e);
            }
        };

        let usage =
            reported_usage.unwrap_or_else(|| self.base.fallback_usage(system, user, &content));

        tracing::info!(
            "LLM response ← {} | {} chars | in={} tok | out={} tok | ~${:.4}",
            self.base.model,
            content.len(),
            usage.input_tokens,
            usage.output_tokens,
            usage.estimated_cost_cents as f64 / 100.0,
        );
        tracing::debug!("LLM response body:\n{}", content);

        Ok((content, usage))
    }

    fn model_name(&self) -> &str {
        &self.base.model
    }
    fn cost_config(&self) -> (f64, f64) {
        (self.base.input_cost_per_1m, self.base.output_cost_per_1m)
    }
}

/// Anthropic Claude API provider.
pub struct AnthropicProvider {
    base: ProviderBase,
}

impl AnthropicProvider {
    #[tracing::instrument(skip_all)]
    pub fn new(config: &LlmConfig) -> Self {
        Self {
            base: ProviderBase::new(config),
        }
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    #[tracing::instrument(skip(self, system, user), fields(model = %self.base.model))]
    async fn complete(&self, system: &str, user: &str) -> Result<(String, TokenUsage)> {
        self.complete_with_temperature(system, user, self.base.temperature)
            .await
    }

    #[tracing::instrument(skip(self, system, user), fields(model = %self.base.model, temperature = %temperature))]
    async fn complete_with_temperature(
        &self,
        system: &str,
        user: &str,
        temperature: f32,
    ) -> Result<(String, TokenUsage)> {
        let temperature = self.base.resolve_temperature(temperature);
        let endpoint = format!("{}/messages", self.base.base_url);
        tracing::info!(
            "LLM request → {} | system={} chars | user={} chars | max_tokens={} | temp={}",
            self.base.model,
            system.len(),
            user.len(),
            self.base.max_tokens,
            temperature,
        );
        tracing::debug!("LLM system prompt:\n{}", system);
        tracing::debug!("LLM user prompt:\n{}", user);

        let messages = vec![AnthropicMessage {
            role: "user",
            content: user,
        }];

        let body = AnthropicRequest {
            model: &self.base.model,
            system,
            messages,
            max_tokens: self.base.max_tokens,
            temperature,
        };
        let body_bytes = serde_json::to_vec(&body)?;

        let response = self
            .base
            .send_with_retry(
                || {
                    let mut req = self
                        .base
                        .client
                        .post(&endpoint)
                        .header("x-api-key", &self.base.api_key)
                        .header("anthropic-version", "2023-06-01")
                        .header("Content-Type", "application/json")
                        .body(body_bytes.clone());
                    for (name, value) in &self.base.extra_headers {
                        req = req.header(name, value);
                    }
                    req
                },
                3,
            )
            .await?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            tracing::error!("Anthropic API error {} from {}: {}", status, endpoint, text);
            return Err(anyhow::anyhow!(
                "Anthropic API error {} from {}: {}",
                status,
                endpoint,
                text
            ));
        }

        let resp: AnthropicResponse = response.json().await?;
        let reported_usage = resp.usage.as_ref().map(|u| {
            let input_tokens = u.input_tokens.unwrap_or(0) as usize;
            let output_tokens = u.output_tokens.unwrap_or(0) as usize;
            TokenUsage {
                input_tokens,
                output_tokens,
                estimated_cost_cents: self.base.compute_cost(input_tokens, output_tokens),
            }
        });
        let content = resp
            .content
            .into_iter()
            .next()
            .map(|c| c.text)
            .ok_or_else(|| {
                let msg = "Anthropic response contained no content blocks".to_string();
                if let Some(usage) = reported_usage.clone() {
                    anyhow::Error::new(LlmBilledError {
                        message: msg,
                        usage,
                    })
                } else {
                    anyhow::anyhow!(msg)
                }
            })?;
        if content.trim().is_empty() {
            let msg = "Anthropic returned empty content (possibly truncated); increase max_tokens"
                .to_string();
            return Err(if let Some(usage) = reported_usage {
                anyhow::Error::new(LlmBilledError {
                    message: msg,
                    usage,
                })
            } else {
                anyhow::anyhow!(msg)
            });
        }

        let usage =
            reported_usage.unwrap_or_else(|| self.base.fallback_usage(system, user, &content));

        tracing::info!(
            "LLM response ← {} | {} chars | in={} tok | out={} tok | ~${:.4}",
            self.base.model,
            content.len(),
            usage.input_tokens,
            usage.output_tokens,
            usage.estimated_cost_cents as f64 / 100.0,
        );
        tracing::debug!("LLM response body:\n{}", content);

        Ok((content, usage))
    }

    fn model_name(&self) -> &str {
        &self.base.model
    }
    fn cost_config(&self) -> (f64, f64) {
        (self.base.input_cost_per_1m, self.base.output_cost_per_1m)
    }
}

#[tracing::instrument(skip_all)]
pub fn create_provider(config: &LlmConfig) -> Option<Box<dyn LlmProvider>> {
    // `provider_enabled` alone is not enough: an enabled provider with a missing
    // or blank API key produces guaranteed 401s on every call. Require a real key.
    let has_api_key = config
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty());
    if config.provider_enabled && has_api_key {
        if config.base_url.contains("anthropic.com") {
            Some(Box::new(AnthropicProvider::new(config)))
        } else {
            Some(Box::new(ChatProvider::new(config)))
        }
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// Result of testing connectivity and completion against an LLM provider.
pub struct LlmConnectionTest {
    pub model: String,
    pub base_url: String,
    pub latency_ms: u64,
    pub reply_preview: String,
}

const CONNECTION_TEST_TIMEOUT: Duration = Duration::from_secs(20);

#[tracing::instrument(skip_all)]
pub async fn test_llm_connection(config: &LlmConfig) -> Result<LlmConnectionTest> {
    let provider = create_provider(config)
        .ok_or_else(|| anyhow::anyhow!("LLM provider not configured or missing API key"))?;
    test_provider_connection_with_timeout(
        provider.as_ref(),
        &config.base_url,
        CONNECTION_TEST_TIMEOUT,
    )
    .await
}

async fn test_provider_connection_with_timeout(
    provider: &dyn LlmProvider,
    base_url: &str,
    timeout: Duration,
) -> Result<LlmConnectionTest> {
    let start = std::time::Instant::now();
    let (reply, _usage) =
        tokio::time::timeout(timeout, provider.complete("Reply with OK.", "ping"))
            .await
            .map_err(|_| anyhow::anyhow!("LLM connection test timed out after {:?}", timeout))??;
    let latency_ms = start.elapsed().as_millis() as u64;
    Ok(LlmConnectionTest {
        model: provider.model_name().to_string(),
        base_url: base_url.trim_end_matches('/').to_string(),
        latency_ms,
        reply_preview: crate::observability::preview_text(&reply, 240),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_costs(input: f64, output: f64) -> LlmConfig {
        LlmConfig {
            api_key: Some("test-key".into()),
            provider_enabled: true,
            input_cost_per_1m: input,
            output_cost_per_1m: output,
            ..LlmConfig::default()
        }
    }

    #[test]
    fn compute_cost_rounds_up_and_charges_tiny_calls() {
        // $0.15 / 1M tokens: one token is a tiny fraction of a cent. Nearest
        // rounding recorded 0, letting the per-layout budget run forever.
        let base = ProviderBase::new(&config_with_costs(0.15, 0.60));
        assert_eq!(base.compute_cost(1, 0), 1);
        assert_eq!(base.compute_cost(0, 1), 1);
        // Zero usage still costs zero.
        assert_eq!(base.compute_cost(0, 0), 0);
    }

    #[test]
    fn compute_cost_saturates_instead_of_wrapping() {
        let base = ProviderBase::new(&config_with_costs(f64::MAX, f64::MAX));
        assert_eq!(base.compute_cost(usize::MAX, usize::MAX), u32::MAX);
    }

    #[test]
    fn create_provider_requires_enabled_non_empty_key() {
        let mut cfg = config_with_costs(0.15, 0.60);

        cfg.api_key = Some("   ".into());
        assert!(create_provider(&cfg).is_none(), "blank key must not enable");

        cfg.api_key = None;
        assert!(
            create_provider(&cfg).is_none(),
            "missing key must not enable"
        );

        cfg.api_key = Some("sk-test".into());
        assert!(create_provider(&cfg).is_some());

        cfg.provider_enabled = false;
        assert!(create_provider(&cfg).is_none(), "disabled must not enable");
    }

    #[test]
    fn chat_choice_message_deserializes_null_content_and_reports_finish_reason() {
        let raw = r#"{
            "choices": [{
                "message": {
                    "content": null,
                    "reasoning_content": "thought process here"
                },
                "finish_reason": "length"
            }]
        }"#;
        let resp: ChatResponse =
            serde_json::from_str(raw).expect("null content should deserialize");
        let choice = resp.choices.into_iter().next().unwrap();
        assert!(choice.message.content.is_none());
        assert_eq!(
            choice.message.reasoning_content.as_deref(),
            Some("thought process here")
        );

        let err = extract_chat_content(choice).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("empty content"), "{msg}");
        assert!(msg.contains("length"), "{msg}");
    }

    #[test]
    fn chat_choice_message_deserializes_missing_content_and_reasoning() {
        let raw = r#"{
            "choices": [{
                "message": {
                    "reasoning": "hidden"
                },
                "finish_reason": "stop"
            }]
        }"#;
        let resp: ChatResponse =
            serde_json::from_str(raw).expect("missing content should deserialize");
        let choice = resp.choices.into_iter().next().unwrap();
        let err = extract_chat_content(choice).unwrap_err();
        assert!(err.to_string().contains("empty content"));
        assert!(err.to_string().contains("stop"));
    }

    #[test]
    fn provider_base_clamps_and_defaults_temperature() {
        let mut cfg = config_with_costs(0.15, 0.60);
        cfg.temperature = f32::NAN;
        assert!((ProviderBase::new(&cfg).temperature - 0.3).abs() < 1e-6);

        cfg.temperature = 9.0;
        let base = ProviderBase::new(&cfg);
        assert!((base.temperature - 2.0).abs() < 1e-6);
        assert!((base.resolve_temperature(-1.0) - 0.0).abs() < 1e-6);
        assert!((base.resolve_temperature(f32::NAN) - 2.0).abs() < 1e-6);
    }

    #[test]
    fn session_id_for_generates_unique_ids_and_honors_env_override() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        struct EnvGuard {
            key: &'static str,
            prev: Option<String>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }

        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = EnvGuard {
            key: "OPTIMUS_LLM_SESSION_ID",
            prev: std::env::var("OPTIMUS_LLM_SESSION_ID").ok(),
        };
        std::env::remove_var("OPTIMUS_LLM_SESSION_ID");

        assert!(session_id_for("https://api.openai.com/v1").is_none());

        let s1 = session_id_for("https://opencode.ai/inference/go/openai/v1")
            .expect("opencode.ai should receive a session ID");
        let s2 = session_id_for("https://opencode.ai/inference/go/openai/v1")
            .expect("opencode.ai should receive a session ID");
        assert_eq!(s1.len(), 32);
        assert_ne!(
            s1, s2,
            "consecutive generated session IDs should be distinct"
        );

        std::env::set_var("OPTIMUS_LLM_SESSION_ID", "  custom-session-42  ");
        assert_eq!(
            session_id_for("https://api.openai.com/v1").as_deref(),
            Some("custom-session-42")
        );
        assert_eq!(
            session_id_for("https://opencode.ai/inference/go/openai/v1").as_deref(),
            Some("custom-session-42")
        );
    }

    #[tokio::test]
    async fn test_llm_connection_errors_when_disabled_or_missing_key() {
        let mut cfg = LlmConfig {
            provider_enabled: false,
            api_key: Some("sk-test".into()),
            ..LlmConfig::default()
        };
        let err = test_llm_connection(&cfg)
            .await
            .expect_err("disabled provider must error");
        assert!(
            err.to_string()
                .contains("LLM provider not configured or missing API key"),
            "{err}"
        );

        cfg.provider_enabled = true;
        cfg.api_key = Some("   ".into());
        let err = test_llm_connection(&cfg)
            .await
            .expect_err("blank API key must error");
        assert!(
            err.to_string()
                .contains("LLM provider not configured or missing API key"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn test_provider_connection_succeeds_with_mock_provider() {
        struct MockPingProvider;

        #[async_trait]
        impl LlmProvider for MockPingProvider {
            async fn complete(&self, system: &str, user: &str) -> Result<(String, TokenUsage)> {
                assert_eq!(system, "Reply with OK.");
                assert_eq!(user, "ping");
                Ok(("  OK  \n".to_string(), TokenUsage::default()))
            }

            fn model_name(&self) -> &str {
                "mock-ping-model"
            }

            fn cost_config(&self) -> (f64, f64) {
                (0.0, 0.0)
            }
        }

        let res = test_provider_connection_with_timeout(
            &MockPingProvider,
            "https://example.invalid/v1/",
            CONNECTION_TEST_TIMEOUT,
        )
        .await
        .expect("mock provider connection test should succeed");
        assert_eq!(res.model, "mock-ping-model");
        assert_eq!(res.base_url, "https://example.invalid/v1");
        assert_eq!(res.reply_preview, "OK");
    }

    #[tokio::test]
    async fn test_provider_connection_times_out_on_stalled_provider() {
        struct StalledProvider;

        #[async_trait]
        impl LlmProvider for StalledProvider {
            async fn complete(&self, _system: &str, _user: &str) -> Result<(String, TokenUsage)> {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(("OK".to_string(), TokenUsage::default()))
            }

            fn model_name(&self) -> &str {
                "stalled-model"
            }

            fn cost_config(&self) -> (f64, f64) {
                (0.0, 0.0)
            }
        }

        let err = test_provider_connection_with_timeout(
            &StalledProvider,
            "https://example.invalid/v1",
            Duration::from_millis(30),
        )
        .await
        .expect_err("stalled provider must time out");
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    #[tokio::test]
    async fn test_llm_connection_succeeds_with_local_http_mock() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let body = r#"{"choices":[{"message":{"content":"OK"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        let cfg = LlmConfig {
            provider_enabled: true,
            api_key: Some("test-key".into()),
            base_url: format!("http://{}/v1", addr),
            model: "local-mock-model".into(),
            ..LlmConfig::default()
        };

        let res = test_llm_connection(&cfg)
            .await
            .expect("local mock server connection test should succeed");
        assert_eq!(res.model, "local-mock-model");
        assert_eq!(res.base_url, format!("http://{}/v1", addr));
        assert_eq!(res.reply_preview, "OK");
        let _ = server.await;
    }
}
