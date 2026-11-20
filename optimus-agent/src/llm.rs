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

/// Dependency-free splitmix64 — enough entropy to decorrelate retry jitter.
fn pseudo_random() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let mut x = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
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
    content: String,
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
    fn model_name(&self) -> &str;
    fn cost_config(&self) -> (f64, f64);
}

struct ProviderBase {
    api_key: String,
    base_url: String,
    model: String,
    max_tokens: u32,
    client: reqwest::Client,
    input_cost_per_1m: f64,
    output_cost_per_1m: f64,
    /// Additional request headers (e.g. OpenCode Go's session affinity).
    extra_headers: Vec<(String, String)>,
}

/// OpenCode Go requires a stable per-conversation `x-opencode-session` header;
/// requests without it are rejected with `MissingSessionID`. Allow an explicit
/// env value, otherwise derive a stable-per-process id for opencode.ai
/// endpoints. Other providers get no extra header.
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
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let base_url = config.base_url.trim_end_matches('/').to_string();
        let mut extra_headers = Vec::new();
        if let Some(session) = session_id_for(&base_url) {
            extra_headers.push(("x-opencode-session".to_string(), session));
        }
        Self {
            api_key: config.api_key.clone().unwrap_or_default(),
            base_url,
            model: config.model.clone(),
            max_tokens: config.max_tokens_per_call,
            client,
            input_cost_per_1m: config.input_cost_per_1m,
            output_cost_per_1m: config.output_cost_per_1m,
            extra_headers,
        }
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
        let endpoint = format!("{}/chat/completions", self.base.base_url);
        tracing::info!(
            "LLM request → {} | system={} chars | user={} chars | max_tokens={}",
            self.base.model,
            system.len(),
            user.len(),
            self.base.max_tokens,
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
            temperature: 0.1,
        };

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
                        .json(&body);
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
        let choice = resp
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("LLM response contained no choices"))?;
        let content = choice.message.content;
        if content.trim().is_empty() {
            // Reasoning models can spend the whole output budget on hidden
            // reasoning and return an empty `content`; silently compiling the
            // empty string wasted a full compile loop in testing.
            return Err(anyhow::anyhow!(
                "LLM returned empty content (finish_reason={:?}); increase max_tokens or lower reasoning effort",
                choice.finish_reason
            ));
        }

        let usage = if let Some(u) = resp.usage {
            let input_tokens = u.prompt_tokens.unwrap_or(0) as usize;
            let output_tokens = u.completion_tokens.unwrap_or(0) as usize;
            TokenUsage {
                input_tokens,
                output_tokens,
                estimated_cost_cents: self.base.compute_cost(input_tokens, output_tokens),
            }
        } else {
            self.base.fallback_usage(system, user, &content)
        };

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
        let endpoint = format!("{}/messages", self.base.base_url);
        tracing::info!(
            "LLM request → {} | system={} chars | user={} chars | max_tokens={}",
            self.base.model,
            system.len(),
            user.len(),
            self.base.max_tokens,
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
            temperature: 0.1,
        };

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
                        .json(&body);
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
        let content = resp
            .content
            .into_iter()
            .next()
            .map(|c| c.text)
            .ok_or_else(|| anyhow::anyhow!("Anthropic response contained no content blocks"))?;
        if content.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "Anthropic returned empty content (possibly truncated); increase max_tokens"
            ));
        }

        let usage = if let Some(u) = resp.usage {
            let input_tokens = u.input_tokens.unwrap_or(0) as usize;
            let output_tokens = u.output_tokens.unwrap_or(0) as usize;
            TokenUsage {
                input_tokens,
                output_tokens,
                estimated_cost_cents: self.base.compute_cost(input_tokens, output_tokens),
            }
        } else {
            self.base.fallback_usage(system, user, &content)
        };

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
}
