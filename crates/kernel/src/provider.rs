//! Model-provider interface over canonical blocks.

use crate::types::{Block, CompiledContext};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Stable wire contracts supported by Medha. A protocol is a real HTTP/event
/// contract, not a vendor or deployment name: vLLM and compatible gateways use
/// `OpenAiChat`, while native APIs use their own variants.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    #[default]
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
    GeminiInteractions,
}

impl Protocol {
    /// Whether this wire contract carries user images. Says nothing about the
    /// selected model: an endpoint can speak a protocol that supports images
    /// while serving a model that cannot see them.
    pub const fn carries_images(self) -> bool {
        matches!(self, Self::OpenAiChat | Self::GeminiInteractions)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "open-ai-chat",
            Self::OpenAiResponses => "open-ai-responses",
            Self::AnthropicMessages => "anthropic-messages",
            Self::GeminiInteractions => "gemini-interactions",
        }
    }
}

impl std::str::FromStr for Protocol {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "open-ai-chat" | "openai-chat" => Ok(Self::OpenAiChat),
            "open-ai-responses" | "openai-responses" => Ok(Self::OpenAiResponses),
            "anthropic-messages" | "anthropic" => Ok(Self::AnthropicMessages),
            "gemini-interactions" | "gemini" => Ok(Self::GeminiInteractions),
            other => Err(format!("unsupported protocol '{other}'")),
        }
    }
}

/// How trustworthy a preflight input-token count is. Estimates must remain
/// visibly distinct from values produced by the provider's inference pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenCountQuality {
    Authoritative,
    ProviderEstimate,
    LocalEstimate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputTokenCount {
    pub tokens: u64,
    pub quality: TokenCountQuality,
    /// Hash of the exact prepared body this count describes. It prevents a
    /// count from being reused after tools, messages, reasoning, or model state
    /// changes the request.
    pub request_fingerprint: String,
}

#[derive(Debug, thiserror::Error)]
pub enum TokenCountError {
    #[error("token-count transport error: {0}")]
    Transport(String),
    #[error("token-count endpoint returned status {0}: {1}")]
    Status(u16, String),
    #[error("token-count response decode error: {0}")]
    Decode(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelLimits {
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_combined_tokens: Option<u64>,
}

impl ModelLimits {
    /// Input ceiling for this request. Reserve an explicitly requested output
    /// cap when present. A server-default output cap is unknown, but does not
    /// erase the known combined ceiling; proactive compaction must still run.
    pub fn input_allowance(self, requested_output: Option<u64>) -> Option<u64> {
        let combined = self
            .max_combined_tokens
            .map(|limit| limit.saturating_sub(requested_output.unwrap_or(0)));
        match (self.max_input_tokens, combined) {
            (Some(input), Some(combined)) => Some(input.min(combined)),
            (Some(input), None) => Some(input),
            (None, Some(combined)) => Some(combined),
            (None, None) => None,
        }
    }
}

#[cfg(test)]
mod model_limit_tests {
    use super::ModelLimits;

    #[test]
    fn combined_limit_remains_a_ceiling_without_an_output_allowance() {
        let limits = ModelLimits {
            max_input_tokens: None,
            max_output_tokens: Some(8_000),
            max_combined_tokens: Some(32_000),
        };
        assert_eq!(limits.input_allowance(Some(4_000)), Some(28_000));
        assert_eq!(limits.input_allowance(None), Some(32_000));
    }

    #[test]
    fn independent_input_limit_does_not_require_an_output_allowance() {
        let limits = ModelLimits {
            max_input_tokens: Some(24_000),
            max_output_tokens: None,
            max_combined_tokens: None,
        };
        assert_eq!(limits.input_allowance(None), Some(24_000));
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenAccountingMode {
    #[default]
    Adaptive,
    Strict,
}

/// The exact provider request selected for a model call. The kernel treats the
/// body as opaque: it may fingerprint and pass it back to the provider, but all
/// protocol-specific construction remains in the adapter.
#[derive(Debug, Clone)]
pub struct PreparedModelRequest {
    pub protocol: Protocol,
    pub model: String,
    pub body: serde_json::Value,
    pub context: CompiledContext,
    pub request_fingerprint: String,
    /// Headers this one request carries beyond the profile's own.
    pub headers: Vec<(String, String)>,
}

/// Which conversation a request belongs to, for servers that cache per conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestScope {
    /// One chat or one sub-agent; never shared between two.
    pub conversation: String,
    /// No person is typing: a sub-agent or a headless run.
    pub unattended: bool,
}

impl PreparedModelRequest {
    pub fn new(
        protocol: Protocol,
        model: impl Into<String>,
        body: serde_json::Value,
        context: CompiledContext,
    ) -> Self {
        let model = model.into();
        let request_fingerprint = request_fingerprint(protocol, &model, &body);
        Self {
            protocol,
            model,
            body,
            context,
            request_fingerprint,
            headers: Vec::new(),
        }
    }

    /// Provider adapters use this when applying a bounded retry adjustment,
    /// such as lowering an output cap. A changed body always gets a new hash.
    pub fn with_body(&self, body: serde_json::Value) -> Self {
        let mut changed = Self::new(
            self.protocol,
            self.model.clone(),
            body,
            self.context.clone(),
        );
        changed.headers = self.headers.clone();
        changed
    }
}

fn request_fingerprint(protocol: Protocol, model: &str, body: &serde_json::Value) -> String {
    let mut hash = Sha256::new();
    hash.update(protocol.as_str().as_bytes());
    hash.update([0]);
    hash.update(model.as_bytes());
    hash.update([0]);
    // Serialization of Value is deterministic with serde_json's default sorted
    // map representation. Failure is practically unreachable; hash a marker if
    // a future custom serializer makes it fallible rather than panicking.
    match serde_json::to_vec(body) {
        Ok(bytes) => hash.update(bytes),
        Err(error) => hash.update(error.to_string().as_bytes()),
    }
    format!("{:x}", hash.finalize())
}

/// How a provider produces schema-valid tool intents. The kernel always
/// receives a valid `ToolIntent` or a structured parse failure, whichever rung.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCallStrategy {
    /// Server + model support native tool calls well.
    Native,
    /// Constrained/guided decoding (grammar / JSON-schema) forces valid intents
    /// from models with weak native support.
    Guided,
    /// Structured JSON-in-text + parser. Last resort for the weakest endpoints.
    PromptFallback,
}

#[derive(Debug, Clone)]
pub struct ProviderCaps {
    /// Whether the selected model accepts images in user messages. `Unknown` is
    /// not `Unsupported`: a custom endpoint serving an unlisted vision model
    /// must stay attemptable rather than be refused on missing metadata.
    pub images: ImageSupport,
    pub caching: bool,
    /// Context-window size in tokens. `None` = **unknown** — not a guess. The
    /// context compiler must never trust a fabricated number (it sizes
    /// compaction against this). Resolved, in order: model-discovery
    /// response (OpenRouter `context_length`, vLLM `max_model_len`, Ollama
    /// `/api/show`) → config/`medha.lock` override → conservative fallback with
    /// a warning. `vision`/`caching` default `false` because that's a safe
    /// *capability* default; an unknown context window is not — hence `Option`.
    pub max_ctx: Option<u32>,
    pub tool_calls: ToolCallStrategy,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageSupport {
    Supported,
    Unsupported,
    #[default]
    Unknown,
}

/// Operator-selected policy for image input on one model profile.
///
/// `Auto` uses exact/observed capabilities, tries an unknown route natively,
/// and may fall back to auxiliary vision only when the provider rejects the
/// image before producing output. `Native` and `Text` never change strategy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageInputMode {
    #[default]
    Auto,
    Native,
    Text,
}

impl ImageInputMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Native => "native",
            Self::Text => "text",
        }
    }
}

/// Invalid model output, rejected before any calls from the response execute.
#[derive(Debug, thiserror::Error)]
#[error(
    "invalid tool call '{tool}' ({call_id}): {reason}; no tools from this response were executed"
)]
pub struct InvalidToolCall {
    pub tool: String,
    pub call_id: String,
    pub reason: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("connection failed before request submission: {0}")]
    NotSent(String),
    #[error("transport error: {0}")]
    Transport(String),
    /// The request may already be executing upstream. Replaying the same large
    /// prompt automatically can multiply both the wait and the billed work.
    #[error(
        "the model did not return response headers within {waited_secs}s; the request was stopped without automatically resending it. Retry manually or check the model server"
    )]
    ResponseTimeout { waited_secs: u64 },
    #[error(
        "the model made no progress for {waited_secs}s; stopped without automatically resending the request"
    )]
    ProgressTimeout { waited_secs: u64 },
    /// An open response stream delivered nothing for this long. A fresh
    /// connection often clears it, so the request is resent a bounded number
    /// of times; see [`is_stream_stall`](Self::is_stream_stall).
    #[error("the model sent nothing for {waited_secs}s")]
    StreamStalled { waited_secs: u64 },
    #[error("decode error: {0}")]
    Decode(String),
    /// The server sent a reply that could not be read. It may come through
    /// whole on another try, so it is asked for again, a few times only.
    #[error("{0}")]
    Garbled(String),
    /// The model or its server declined to answer this request, in its own words.
    #[error("{0}")]
    Refused(String),
    /// The server's security certificate could not be verified. Trying again
    /// cannot change that, so it is never retried or waited for.
    #[error("{0}")]
    Certificate(String),
    #[error(transparent)]
    InvalidToolCall(InvalidToolCall),
    #[error(
        "model response was truncated at its output limit; no tools from this response were executed. Retry with smaller writes or adjust the output allowance"
    )]
    Truncated,
    #[error("provider returned status {0}: {1}")]
    Status(u16, String),
    /// A rate limit or server error which stated when to come back. Held apart
    /// from [`ProviderError::Status`] so the wait is the provider's number
    /// rather than our guess — backing off less than asked earns another 429.
    #[error("provider returned status {status}: {body}")]
    Throttled {
        status: u16,
        retry_after: std::time::Duration,
        body: String,
    },
    /// An error object delivered inside an otherwise-successful HTTP response.
    #[error("provider response error: {0}")]
    Response(String),
    #[error("provider stream error: {0}")]
    Stream(String),
    /// OpenAI declined to use the ChatGPT plan, with its code; never handed to another model unasked.
    #[error("ChatGPT plan: {message} ({code})")]
    ChatGptPlan { code: String, message: String },
}

/// Actionable provider failure classes. Keeping these separate prevents the
/// common but destructive mistake of compacting history for an output-cap or
/// raw HTTP-body-size error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFailure {
    InputContextOverflow {
        reported_limit: Option<u64>,
    },
    OutputLimit {
        available_output: Option<u64>,
    },
    PayloadTooLarge,
    /// This model/endpoint cannot accept the image modality.
    UnsupportedImage,
    /// It takes images, but not this one: too large, or it could not decode it.
    ImageUnfit,
    /// Requires model-visible correction, not a replay of the same request.
    InvalidToolCall,
    Transient,
    Fatal,
}

impl ProviderError {
    /// Only typed connection failures and explicit request rejections are free.
    pub fn billing_rejected(&self) -> bool {
        match self {
            Self::NotSent(_) | Self::Certificate(_) => true,
            Self::Status(status, _) | Self::Throttled { status, .. } => {
                matches!(status, 400 | 401 | 403 | 404 | 405 | 413 | 415 | 422 | 429)
            }
            _ => false,
        }
    }

    pub fn invalid_tool_call(tool: &str, call_id: &str, reason: impl Into<String>) -> Self {
        Self::InvalidToolCall(InvalidToolCall {
            tool: tool.into(),
            call_id: call_id.into(),
            reason: reason.into(),
        })
    }

    /// Worth sending again after a wait: dropped connections, rate limits and
    /// server errors. Read from the one table in [`crate::recovery`].
    pub fn is_retryable(&self) -> bool {
        use crate::recovery::First;
        matches!(self.recovery().first, First::Retry | First::Reconnect)
    }

    /// The provider rejected the request for exceeding the model's context
    /// window (usually a 400/413 whose message mentions context/token length).
    /// The fix is to compact and retry, not to back off — so this is classified
    /// apart from [`is_retryable`](Self::is_retryable).
    pub fn is_context_overflow(&self) -> bool {
        matches!(
            self.classify(),
            ProviderFailure::InputContextOverflow { .. }
        )
    }

    /// A stream that went silent. Resending it repeats the whole request, so it
    /// is given fewer tries than a dropped connection or a rate limit.
    pub fn is_stream_stall(&self) -> bool {
        self.recovery().first == crate::recovery::First::Reconnect
    }

    /// How long the provider asked us to wait, when it said so. The retry
    /// schedule prefers this over its own backoff curve.
    pub fn retry_after(&self) -> Option<std::time::Duration> {
        match self {
            ProviderError::Throttled { retry_after, .. } => Some(*retry_after),
            _ => None,
        }
    }

    pub fn classify(&self) -> ProviderFailure {
        match self {
            ProviderError::InvalidToolCall(_) => ProviderFailure::InvalidToolCall,
            ProviderError::NotSent(_)
            | ProviderError::Transport(_)
            | ProviderError::Stream(_)
            | ProviderError::Garbled(_)
            | ProviderError::StreamStalled { .. } => ProviderFailure::Transient,
            ProviderError::Throttled { status, body, .. } => {
                if *status == 429 || (500..600).contains(status) {
                    ProviderFailure::Transient
                } else {
                    classify_rejection(Some(*status), body)
                }
            }
            ProviderError::Decode(_)
            | ProviderError::Refused(_)
            | ProviderError::Certificate(_)
            | ProviderError::Truncated
            | ProviderError::ResponseTimeout { .. }
            | ProviderError::ProgressTimeout { .. } => ProviderFailure::Fatal,
            ProviderError::Response(message) => classify_rejection(None, message),
            // OpenAI asks for a later retry only when availability could not be checked.
            ProviderError::ChatGptPlan { code, .. } if code.ends_with("_unavailable") => {
                ProviderFailure::Transient
            }
            ProviderError::ChatGptPlan { .. } => ProviderFailure::Fatal,
            ProviderError::Status(code, message) => {
                if *code == 429 || (500..600).contains(code) {
                    return ProviderFailure::Transient;
                }
                classify_rejection(Some(*code), message)
            }
        }
    }
}

fn classify_rejection(code: Option<u16>, message: &str) -> ProviderFailure {
    let lower = message.to_ascii_lowercase();
    let input_shaped = lower.contains("context_length_exceeded")
        || lower.contains("maximum context")
        || (lower.contains("context")
            && (lower.contains("length") || lower.contains("window"))
            && (lower.contains("exceed")
                || lower.contains("too long")
                || lower.contains("maximum")))
        || lower.contains("too many tokens in the prompt")
        || lower.contains("input tokens exceed")
        // Local servers name the KV cache rather than a "context length" or
        // "context window", so the phrasings above all miss them. Failing to
        // classify these is expensive: the overflow retry never fires, so the
        // turn dies instead of compacting once and succeeding.
        || lower.contains("max_kv_size")
        || lower.contains("context tokens");
    if code.is_none_or(|code| code == 400 || code == 413 || code == 422) && input_shaped {
        return ProviderFailure::InputContextOverflow {
            reported_limit: number_after_any(
                &lower,
                &[
                    "maximum context length is",
                    "maximum context length:",
                    "max context length:",
                    "context window is",
                    "context window:",
                    "context_length:",
                    // mlx-vlm: "…but MAX_KV_SIZE is 32768." The value covers
                    // prompt *and* generation, so it slightly overstates the
                    // input allowance; the budget's safety margin absorbs that,
                    // and a known limit still beats falling back to a guess.
                    "max_kv_size is",
                    "max_kv_size:",
                ],
            ),
        };
    }
    // Combined-window errors often mention max_tokens as well as input. Their
    // explicit context evidence above takes precedence over output wording.
    let output_shaped = (lower.contains("max_tokens")
        || lower.contains("max_completion_tokens")
        || lower.contains("max_output_tokens")
        || lower.contains("max output")
        || lower.contains("output token"))
        && (lower.contains("too large")
            || lower.contains("exceed")
            || lower.contains("maximum")
            || lower.contains("available"));
    if code.is_none_or(|code| code == 400 || code == 422) && output_shaped {
        let available_output = number_after_any(
            &lower,
            &["available_tokens", "available tokens", "available output"],
        );
        // No room for even one generated token requires reducing input.
        if available_output == Some(0) {
            return ProviderFailure::InputContextOverflow {
                reported_limit: None,
            };
        }
        return ProviderFailure::OutputLimit { available_output };
    }
    // Checked before "cannot see": a model that names one image as too large
    // or damaged reads images, and must not be remembered as one that does not.
    let unfit_shaped = [
        "image exceeds",
        "image too large",
        "image_too_large",
        "image size exceeds",
        "image dimensions exceed",
        "dimensions exceed max allowed size",
        "max allowed size: 8000",
        "patches after processing",
        "media exceeds",
        "media too large",
        "make sure your payload is below",
        "streamreadconstraints.getmaxstringlength",
        "invalid png image",
        "invalid jpeg image",
        "provided image cannot be decoded",
        "does not contain a valid jpg, png, webp, or ico image",
    ]
    .iter()
    .any(|said| lower.contains(said));
    if code.is_none_or(|code| matches!(code, 400 | 413 | 415 | 422)) && unfit_shaped {
        return ProviderFailure::ImageUnfit;
    }
    // Deliberately narrow: ordinary "unsupported" request errors must not
    // reroute pixels through another model. Require both image/vision evidence
    // and an explicit capability rejection from a client-error response.
    let image_shaped = lower.contains("image") || lower.contains("vision");
    let unsupported_shaped = lower.contains("unsupported modality")
        || lower.contains("unsupported content type")
        || lower.contains("does not support")
        || lower.contains("doesn't support")
        || lower.contains("not support image")
        || lower.contains("image input is not supported")
        || lower.contains("image input not supported")
        || lower.contains("images are not supported")
        || lower.contains("vision is not supported")
        // A server set to take no images says how many it allows: none.
        || lower.contains("at most 0 image");
    if code.is_none_or(|code| matches!(code, 400 | 415 | 422)) && image_shaped && unsupported_shaped
    {
        return ProviderFailure::UnsupportedImage;
    }
    // Retry HTTP-200 error objects only for explicit transient declarations.
    let transient_shaped = structured_google_rpc_transient_status(message)
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("rate limited")
        || lower.contains("resource_exhausted")
        || lower.contains("overloaded")
        || lower.contains("temporarily unavailable")
        || lower.contains("service unavailable")
        || lower.contains("server_error")
        || lower.contains("internal_error");
    if code.is_none() && transient_shaped {
        return ProviderFailure::Transient;
    }
    if code == Some(413) {
        return ProviderFailure::PayloadTooLarge;
    }
    ProviderFailure::Fatal
}

/// Match exact `google.rpc.Status` tokens; broad text matching retries
/// application errors that merely mention internal state.
fn structured_google_rpc_transient_status(message: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(message) else {
        return false;
    };
    let status = value
        .get("status")
        .or_else(|| value.pointer("/error/status"))
        .and_then(Value::as_str);
    matches!(
        status,
        Some("INTERNAL" | "UNAVAILABLE" | "DEADLINE_EXCEEDED" | "ABORTED" | "RESOURCE_EXHAUSTED")
    )
}

fn number_after_any(text: &str, markers: &[&str]) -> Option<u64> {
    markers.iter().find_map(|marker| {
        let tail = text.split_once(marker)?.1.trim_start();
        let digits: String = tail
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit() || *c == ',' || *c == '_')
            .filter(|c| c.is_ascii_digit())
            .collect();
        (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
    })
}

#[cfg(test)]
mod error_class_tests {
    use super::{ProviderError, ProviderFailure};

    #[test]
    fn explicit_context_overflow_wins_over_output_cap_wording() {
        for body in [
            "context_length_exceeded: maximum context length is 128000 tokens; input plus max_tokens exceeds this limit",
            "maximum context length is 128000 tokens, max_completion_tokens is too large for this input",
        ] {
            assert_eq!(
                ProviderError::Status(400, body.into()).classify(),
                ProviderFailure::InputContextOverflow {
                    reported_limit: Some(128_000)
                }
            );
        }
        assert_eq!(
            ProviderError::Status(400, "max_tokens exceeds available_tokens: 0".into()).classify(),
            ProviderFailure::InputContextOverflow {
                reported_limit: None
            }
        );
        assert_eq!(
            ProviderError::Status(
                400,
                "max_completion_tokens exceeds available output: 2048".into()
            )
            .classify(),
            ProviderFailure::OutputLimit {
                available_output: Some(2048)
            }
        );
        assert_eq!(
            ProviderError::Status(401, "max_tokens exceeds available output: 2048".into())
                .classify(),
            ProviderFailure::Fatal
        );
    }

    #[test]
    fn transient_failures_are_retryable() {
        assert!(ProviderError::Transport("connection reset".into()).is_retryable());
        assert!(ProviderError::Status(429, "rate limited".into()).is_retryable());
        assert!(ProviderError::Status(500, "internal".into()).is_retryable());
        assert!(ProviderError::Status(503, "unavailable".into()).is_retryable());
        assert!(ProviderError::Stream("mid-stream cutoff".into()).is_retryable());
    }

    #[test]
    fn client_errors_and_decode_are_not_retryable() {
        assert!(!ProviderError::Status(400, "bad request".into()).is_retryable());
        assert!(!ProviderError::Status(401, "unauthorized".into()).is_retryable());
        assert!(!ProviderError::Status(404, "not found".into()).is_retryable());
        assert!(!ProviderError::Decode("bad json".into()).is_retryable());
    }

    #[test]
    fn only_explicit_pre_output_image_rejections_enable_fallback() {
        for error in [
            ProviderError::Status(400, "this model does not support image input".into()),
            ProviderError::Status(415, "unsupported content type: image/gif".into()),
            ProviderError::Response("vision is not supported by this model".into()),
            // A text-only local server, exactly as its gateway words it.
            ProviderError::Status(
                400,
                r#"{"error":{"code":"400","message":"litellm.BadRequestError: Hosted_vllmException - {\"error\":{\"message\":\"At most 0 image(s) may be provided in one prompt. (parameter=image)\",\"type\":\"BadRequestError\",\"param\":\"image\",\"code\":400}}"}}"#.into(),
            ),
        ] {
            assert_eq!(error.classify(), ProviderFailure::UnsupportedImage);
            assert!(!error.is_retryable());
        }
        // A server that does take images but was sent too many is another matter.
        assert_eq!(
            ProviderError::Status(
                400,
                "At most 4 image(s) may be provided in one prompt".into()
            )
            .classify(),
            ProviderFailure::Fatal
        );
        // One that names an image as too large or damaged does read images.
        for said in [
            "image exceeds 5 MB maximum: 6000000 bytes > 5242880 bytes",
            "Invalid PNG image: this model does not support it",
            "At least one of the image dimensions exceed max allowed size: 8000 pixels",
        ] {
            assert_eq!(
                ProviderError::Status(400, said.into()).classify(),
                ProviderFailure::ImageUnfit,
                "{said}"
            );
        }

        assert_eq!(
            ProviderError::Status(400, "unsupported tool choice".into()).classify(),
            ProviderFailure::Fatal
        );
        assert_eq!(
            ProviderError::Status(500, "server does not support image input".into()).classify(),
            ProviderFailure::Transient,
            "server errors remain ordinary transient failures"
        );
    }

    #[test]
    fn context_overflow_is_detected_and_kept_separate_from_retry() {
        for msg in [
            "This model's maximum context length is 128000 tokens",
            "context_length_exceeded",
            "requested tokens exceed the context window",
            "too many tokens in the prompt",
        ] {
            let e = ProviderError::Status(400, msg.into());
            assert!(e.is_context_overflow(), "should flag: {msg}");
            assert!(!e.is_retryable(), "overflow is NOT a plain retry: {msg}");
        }
        // A generic 400 is neither.
        let generic = ProviderError::Status(400, "invalid parameter 'foo'".into());
        assert!(!generic.is_context_overflow());
        // A 429 is retryable but not an overflow.
        assert!(!ProviderError::Status(429, "slow down".into()).is_context_overflow());
    }

    /// Local servers describe the same condition in terms of their KV cache, so
    /// none of the "context length"/"context window" phrasings match. Missing
    /// the classification skips the overflow retry entirely — the turn fails
    /// instead of compacting once and succeeding — so it is worth pinning.
    #[test]
    fn kv_cache_phrasings_from_local_servers_are_context_overflow() {
        let mlx_vlm = ProviderError::Status(
            400,
            "Request needs 34402 context tokens (32354 prompt + 2048 max generation), \
             but MAX_KV_SIZE is 32768."
                .into(),
        );
        assert!(
            mlx_vlm.is_context_overflow(),
            "mlx-vlm overflow must classify"
        );
        assert!(
            !mlx_vlm.is_retryable(),
            "overflow compacts, it does not retry as-is"
        );
        assert_eq!(
            mlx_vlm.classify(),
            ProviderFailure::InputContextOverflow {
                reported_limit: Some(32_768)
            },
            "the KV budget is the only limit the server reports"
        );

        // An output-shaped rejection must NOT be swept up by the new patterns.
        let output =
            ProviderError::Status(400, "max_tokens is too large: available_tokens 512".into());
        assert!(
            !output.is_context_overflow(),
            "output limits stay output limits"
        );
    }

    #[test]
    fn in_band_rejections_are_classified_from_their_payload() {
        let overflow = ProviderError::Response(
            "context_length_exceeded: maximum context length is 32,768 tokens".into(),
        );
        assert_eq!(
            overflow.classify(),
            ProviderFailure::InputContextOverflow {
                reported_limit: Some(32_768)
            }
        );
        assert!(
            !overflow.is_retryable(),
            "the same overlong input must compact"
        );

        let generic = ProviderError::Response("invalid request parameter".into());
        assert_eq!(generic.classify(), ProviderFailure::Fatal);
        assert!(
            !generic.is_retryable(),
            "a declared rejection is not a transport retry"
        );

        let limited = ProviderError::Response("rate limited (rate_limit_error)".into());
        assert_eq!(limited.classify(), ProviderFailure::Transient);
        assert!(limited.is_retryable());

        for status in [
            "INTERNAL",
            "UNAVAILABLE",
            "DEADLINE_EXCEEDED",
            "ABORTED",
            "RESOURCE_EXHAUSTED",
        ] {
            let error = ProviderError::Response(
                serde_json::json!({ "code": 500, "status": status, "message": "request failed" })
                    .to_string(),
            );
            assert_eq!(error.classify(), ProviderFailure::Transient, "{status}");
            assert!(error.is_retryable(), "{status}");
        }
        let invalid = ProviderError::Response(
            serde_json::json!({
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "invalid request parameter"
            })
            .to_string(),
        );
        assert_eq!(invalid.classify(), ProviderFailure::Fatal);
    }

    #[test]
    fn failure_classes_keep_output_payload_and_input_recovery_separate() {
        let input = ProviderError::Status(
            400,
            "This model's maximum context length is 128,000 tokens".into(),
        );
        assert_eq!(
            input.classify(),
            ProviderFailure::InputContextOverflow {
                reported_limit: Some(128_000)
            }
        );

        let output = ProviderError::Status(
            400,
            "max_tokens: 32768 exceeds available_tokens: 10000".into(),
        );
        assert_eq!(
            output.classify(),
            ProviderFailure::OutputLimit {
                available_output: Some(10_000)
            }
        );
        assert!(!output.is_context_overflow());

        assert_eq!(
            ProviderError::Status(413, "request body too large".into()).classify(),
            ProviderFailure::PayloadTooLarge
        );
    }

    #[test]
    fn retry_after_metadata_cannot_reclassify_a_fatal_or_overflow_rejection() {
        let auth = ProviderError::Throttled {
            status: 401,
            retry_after: std::time::Duration::from_secs(1),
            body: "unauthorized".into(),
        };
        assert_eq!(auth.classify(), ProviderFailure::Fatal);
        assert!(!auth.is_retryable());

        let overflow = ProviderError::Throttled {
            status: 400,
            retry_after: std::time::Duration::from_secs(1),
            body: "maximum context length is 32768 tokens".into(),
        };
        assert!(matches!(
            overflow.classify(),
            ProviderFailure::InputContextOverflow { .. }
        ));
        assert!(!overflow.is_retryable());
    }
}

/// Exact request-side reasoning level. Absence means server default; `None`
/// explicitly disables reasoning where supported. Adapters must not silently
/// substitute a different level, since this affects cost and latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
}

impl ReasoningEffort {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
        Self::Ultra,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }
}

impl std::str::FromStr for ReasoningEffort {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim().to_ascii_lowercase();
        Self::ALL.iter().copied().find(|effort| effort.as_str() == value)
            .ok_or_else(|| format!("unknown reasoning effort '{value}'; use auto, none, minimal, low, medium, high, xhigh, max, or ultra (model support varies)"))
    }
}

/// Profile/model-level reasoning controls known to be accepted. `Unknown`
/// permits an explicit effort request but surfaces that support is unverified;
/// it is never presented as a confirmed capability.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReasoningSupport {
    #[default]
    Unknown,
    Unsupported,
    Effort,
}

impl ReasoningSupport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unverified",
            Self::Unsupported => "unsupported",
            Self::Effort => "effort",
        }
    }
}

/// Reasoning/thinking control for subsequent calls. `enabled: None` /
/// `effort: None` mean "don't touch the server's own default" — this is a
/// request-side control (distinct from parsing reasoning back out of the
/// response, which is the `Block::Reasoning` / `<think>` path). Config-file
/// and slash-command control both go through this one canonical type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReasoningConfig {
    pub enabled: Option<bool>,
    pub effort: Option<ReasoningEffort>,
}

impl ReasoningConfig {
    /// Shared parser for configuration, CLI arguments, and interactive commands.
    pub fn from_effort_text(value: &str) -> Result<Self, String> {
        if matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "auto" | "default"
        ) {
            return Ok(Self::default());
        }
        let effort = value.parse::<ReasoningEffort>()?;
        Ok(Self {
            enabled: Some(effort != ReasoningEffort::None),
            effort: (effort != ReasoningEffort::None).then_some(effort),
        })
    }
}

#[async_trait]
pub trait Provider: Send + Sync + 'static {
    fn capabilities(&self) -> &ProviderCaps;

    /// Context window for the connection currently serving requests. Most
    /// providers are immutable and use their declared capabilities; adapters
    /// that support an explicit between-turn profile switch may override this
    /// with their active connection's value.
    fn context_window(&self) -> Option<u32> {
        self.capabilities().max_ctx
    }

    /// Image support for the connection currently serving requests. Adapters
    /// that allow a between-turn profile switch override this so a switch to a
    /// text-only model takes effect on the next turn.
    fn image_support(&self) -> ImageSupport {
        self.capabilities().images
    }

    /// Saved routing policy for the active model profile.
    fn image_input_mode(&self) -> ImageInputMode {
        ImageInputMode::Auto
    }

    /// Remember exact runtime evidence for this endpoint/protocol/model.
    /// Providers without a switchable capability cache may ignore it.
    fn observe_image_support(&self, _support: ImageSupport) {}

    /// Scope for usage calibration. Adapters include their endpoint so counts
    /// from one deployment are not carried into another serving the same model.
    fn context_identity(&self) -> String {
        self.protocol().as_str().to_string()
    }

    fn protocol(&self) -> Protocol {
        Protocol::OpenAiChat
    }

    fn model_limits(&self) -> ModelLimits {
        ModelLimits {
            max_input_tokens: None,
            max_output_tokens: None,
            max_combined_tokens: self.context_window().map(u64::from),
        }
    }

    /// Output cap requested on each call. `None` means the provider's default;
    /// no made-up reservation is subtracted from a combined context window.
    fn requested_output_tokens(&self) -> Option<u64> {
        None
    }

    /// Output cap sent when none is requested; the kernel lowers it to the room left at send time.
    fn default_output_cap(&self) -> Option<u64> {
        None
    }

    /// Learn a concrete limit reported by the provider. Implementations must
    /// ignore guesses; the kernel only calls this with an explicitly parsed
    /// value from the rejected response.
    fn update_context_limit(&self, _tokens: u64) {}

    fn token_accounting_mode(&self) -> TokenAccountingMode {
        TokenAccountingMode::Adaptive
    }

    /// Lower canonical context into the actual request body once. Counting and
    /// generation receive this same value, eliminating parallel request builders.
    fn prepare_request(
        &self,
        ctx: &CompiledContext,
    ) -> Result<PreparedModelRequest, ProviderError> {
        let body = serde_json::json!({
            "model": ctx.model,
            "messages": ctx.messages,
            "tools": ctx.tools,
        });
        Ok(PreparedModelRequest::new(
            self.protocol(),
            ctx.model.clone(),
            body,
            ctx.clone(),
        ))
    }

    /// Switch to the next model the user listed, because `failed` cannot be used,
    /// and leave that one alone for `rest`. Returns the names of the one left
    /// and the one now used; `None` when no other is left. When another caller
    /// sharing this connection already left `failed`, nothing further is switched.
    /// An empty `failed` means the model in use now.
    fn fall_back(&self, _failed: &str, _rest: crate::recovery::Rest) -> Option<(String, String)> {
        None
    }

    /// This request with its tool descriptions free of `pattern` and `format`
    /// rules, which some local servers cannot turn into a grammar. Later requests
    /// leave them out too. `None` when there was nothing to remove.
    fn with_plain_schemas(
        &self,
        _request: &PreparedModelRequest,
    ) -> Result<Option<PreparedModelRequest>, ProviderError> {
        Ok(None)
    }

    /// This request without the sealed reasoning it carried back; later requests
    /// leave out what was sealed before now. `None` when it carried none.
    fn without_replayed_reasoning(
        &self,
        _request: &PreparedModelRequest,
    ) -> Result<Option<PreparedModelRequest>, ProviderError> {
        Ok(None)
    }

    /// This request without the thinking fields the server `refused`; later requests in this
    /// process leave them out too. `None` when it carried none of them.
    fn without_thinking_field(
        &self,
        _request: &PreparedModelRequest,
        _refused: crate::ThinkingFields,
    ) -> Result<Option<PreparedModelRequest>, ProviderError> {
        Ok(None)
    }

    /// The request sent without refused thinking fields succeeded: remember the refusal.
    fn keep_thinking_refusal(&self) {}

    /// Whether this server is sent a model's earlier thinking back with each request.
    fn replays_reasoning(&self) -> bool {
        false
    }

    /// Whether another saved key for this server could be used right now.
    fn another_key(&self) -> bool {
        false
    }

    /// Rest the key that the server just answered `status` to, for as long as
    /// it `asked` or as that failure calls for, and turn to the next saved key
    /// that is not resting. Returns that key's place and how many are saved;
    /// `None` when there is no other to turn to.
    fn next_key(
        &self,
        _status: u16,
        _asked: Option<std::time::Duration>,
    ) -> Option<(usize, usize)> {
        None
    }

    /// The user's own model and the one answering for it, while one stands in.
    fn standing_in(&self) -> Option<(String, String)> {
        None
    }

    /// The list price of the model in use right now, when the adapter knows
    /// one. Asked per call: a chat that changes model is not billed at its old rate.
    fn list_price(&self) -> Option<crate::types::Pricing> {
        None
    }

    /// Whether a model the user listed could still take over from this one.
    fn stand_in_left(&self) -> bool {
        false
    }

    /// Return to the user's own model after a turn that fell back. While that
    /// model is still resting, stay: the names of it and of the one standing in.
    fn restore_primary(&self) -> Option<(String, String)> {
        None
    }

    /// Prepare a request as part of one conversation, so a server that caches
    /// per conversation can be told which. Without an override, the scope is unused.
    fn prepare_request_in(
        &self,
        ctx: &CompiledContext,
        _scope: &RequestScope,
    ) -> Result<PreparedModelRequest, ProviderError> {
        self.prepare_request(ctx)
    }

    /// Stream canonical blocks for one model call.
    async fn stream(
        &self,
        ctx: &CompiledContext,
    ) -> Result<BoxStream<'static, Result<Block, ProviderError>>, ProviderError>;

    /// Send a previously prepared request. Providers with an opaque/wire-level
    /// preparation override this; existing/test providers safely delegate to
    /// their canonical `stream` implementation.
    async fn stream_prepared(
        &self,
        request: &PreparedModelRequest,
    ) -> Result<BoxStream<'static, Result<Block, ProviderError>>, ProviderError> {
        self.stream(&request.context).await
    }

    /// Apply an output-cap correction reported by the provider. The adapter
    /// owns the wire field; the kernel never inserts vendor JSON keys.
    fn with_output_limit(
        &self,
        _request: &PreparedModelRequest,
        _max_output_tokens: u64,
    ) -> Result<Option<PreparedModelRequest>, ProviderError> {
        Ok(None)
    }

    fn reasoning_support(&self) -> ReasoningSupport {
        ReasoningSupport::Unsupported
    }

    /// Override reasoning for this prepared request only. Auxiliary work such
    /// as summarization must not change the interactive session's setting.
    /// `None` means the adapter has no safe per-request override.
    fn with_request_reasoning(
        &self,
        _request: &PreparedModelRequest,
        _config: &ReasoningConfig,
    ) -> Result<Option<PreparedModelRequest>, ProviderError> {
        Ok(None)
    }

    /// Choices accepted by this adapter/profile. An unverified model may still
    /// reject a choice; exact model restrictions belong in its profile.
    fn reasoning_efforts(&self) -> Vec<ReasoningEffort> {
        if self.reasoning_support() == ReasoningSupport::Unsupported {
            Vec::new()
        } else {
            ReasoningEffort::ALL.to_vec()
        }
    }

    /// Adjust reasoning/thinking behavior for calls made after this returns.
    /// Unsupported controls must fail visibly; a provider may never silently
    /// keep a UI value which it will not lower onto the wire.
    fn set_reasoning(&self, config: ReasoningConfig) -> Result<(), ProviderError> {
        if config == ReasoningConfig::default() {
            Ok(())
        } else {
            Err(ProviderError::Decode(
                "reasoning controls are unsupported by this provider".into(),
            ))
        }
    }

    /// Current reasoning config, for `/think status` and similar UIs.
    fn reasoning(&self) -> ReasoningConfig {
        ReasoningConfig::default()
    }

    /// Toggle SSE streaming for calls made after this returns. With streaming
    /// off the provider makes one blocking request and yields the whole response
    /// as a single batch of blocks — the loop is unchanged, only the arrival
    /// shape differs. Some gateways only populate `reasoning_content` (or
    /// structured output) in the non-streaming response, so this is the escape
    /// hatch to see it. Default no-op for providers without the concept.
    fn set_streaming(&self, _on: bool) {}

    /// Whether SSE streaming is currently on, for status UIs. Default true —
    /// streaming is the norm.
    fn streaming(&self) -> bool {
        true
    }

    /// Count the complete prepared input when this explicit profile declares a
    /// supported counter. Generic compatible endpoints are never blind-probed.
    async fn count_input_tokens(
        &self,
        _request: &PreparedModelRequest,
    ) -> Result<Option<InputTokenCount>, TokenCountError> {
        Ok(None)
    }
}
