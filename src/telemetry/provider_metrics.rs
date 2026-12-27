use axum::http::HeaderMap;
use serde_json::Value;
use std::time::Duration;
use tracing::debug;

/// Metrics collected from an AI provider response
#[derive(Debug, Default, Clone)]
pub struct ProviderMetrics {
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub total_tokens: Option<u32>,
    pub cost: Option<f64>,
    pub model: String,
    pub provider_latency: Duration,
    pub request_id: Option<String>,
    pub project_id: Option<String>,
    pub organization_id: Option<String>,
    pub user_id: Option<String>,
    pub experiment_id: Option<String>,
}

impl ProviderMetrics {
    /// Estimates the number of tokens in a text string
    ///
    /// This is a simple estimation based on the assumption that one token is
    /// approximately 4 characters in English text. This is not perfect but
    /// provides a reasonable fallback when exact token counts are not available.
    ///
    /// # Arguments
    /// * `text` - The text to estimate token count for
    ///
    /// # Returns
    /// Estimated token count as u32
    pub fn estimate_tokens_from_text(text: &str) -> u32 {
        // Simple estimation based on average token length
        // This is a fallback when the provider doesn't give us token counts
        let char_count = text.chars().count();

        // Average English token is about 4 characters
        // Round up to ensure we don't underestimate
        let estimated_tokens = (char_count as f32 / 4.0).ceil() as u32;

        debug!(
            "Estimated {} tokens from {} characters",
            estimated_tokens, char_count
        );
        estimated_tokens
    }

    /// Whether a model id is a real identifier (vs. an extractor placeholder
    /// like `"claude"`, `"llama"`, or `"unknown"` used when a chunk carries no
    /// model field).
    /// Ids that mean "this chunk did not name the model", not "the model is
    /// called this".
    ///
    /// Streaming extractors substitute one of these when an individual event
    /// carries no `model` field. None of them is a real catalog id, so letting
    /// one reach the pricing table is not a lookup miss on a real model — it is
    /// pricing a call whose model was never learned. That is how a Groq
    /// `llama-3.3-70b` stream came to be metered at the catalog maximum
    /// ($15/$60 per 1M), roughly 50x its real rate. The cure is to resolve the
    /// id from the request, not to weaken the unknown-model assumption; see
    /// `resolve_model_for_metering` in `crate::telemetry::middleware`.
    pub(crate) fn is_placeholder_model(model: &str) -> bool {
        matches!(model.trim(), "" | "unknown" | "claude" | "llama")
    }

    /// Fold metrics extracted from a later streaming chunk into this running
    /// accumulation. Streaming providers spread metrics across events (e.g.
    /// Anthropic sends the model + input tokens in `message_start` and the
    /// output tokens in `message_delta`), so a later chunk must never wipe
    /// fields an earlier chunk already supplied.
    pub fn merge_streaming(&mut self, newer: ProviderMetrics) {
        // A later chunk that changes a priced value without carrying a usable
        // cost invalidates any earlier cost. `None -> Some` counts as a change:
        // Anthropic commonly supplies the input and output halves in separate
        // events, so the first event's input-only cost is stale once output
        // tokens arrive.
        fn changes<T: PartialEq + Copy>(old: Option<T>, new: Option<T>) -> bool {
            matches!(new, Some(value) if old != Some(value))
        }
        let model_replaced = !Self::is_placeholder_model(&newer.model)
            && !Self::is_placeholder_model(&self.model)
            && newer.model != self.model;
        // Extractors use a placeholder when a chunk does not carry a model.
        // If the accumulator already has a real model, a cost calculated under
        // that placeholder is not authoritative for the model we retain.
        let placeholder_cost_mismatch = Self::is_placeholder_model(&newer.model)
            && !Self::is_placeholder_model(&self.model)
            && newer.cost.is_some();
        let priced_values_changed = model_replaced
            || changes(self.input_tokens, newer.input_tokens)
            || changes(self.output_tokens, newer.output_tokens);
        let cost_is_stale =
            priced_values_changed && (newer.cost.is_none() || placeholder_cost_mismatch);
        let newer_cost = if placeholder_cost_mismatch {
            None
        } else {
            newer.cost
        };

        if (!Self::is_placeholder_model(&newer.model) || Self::is_placeholder_model(&self.model))
            && !newer.model.is_empty()
        {
            self.model = newer.model;
        }
        self.input_tokens = newer.input_tokens.or(self.input_tokens);
        self.output_tokens = newer.output_tokens.or(self.output_tokens);
        self.total_tokens = newer.total_tokens.or(self.total_tokens);
        self.cost = if cost_is_stale {
            None // downstream recomputes from the merged model + tokens
        } else {
            newer_cost.or(self.cost)
        };
        self.request_id = newer.request_id.or(self.request_id.take());
        self.project_id = newer.project_id.or(self.project_id.take());
        self.organization_id = newer.organization_id.or(self.organization_id.take());
        self.user_id = newer.user_id.or(self.user_id.take());
        self.experiment_id = newer.experiment_id.or(self.experiment_id.take());
    }

    /// Extract tracking headers from the original request headers
    pub fn extract_tracking_headers(headers: &HeaderMap) -> Self {
        let mut metrics = Self::default();

        // Extract project ID
        if let Some(project_id) = headers.get("x-project-id").and_then(|v| v.to_str().ok()) {
            debug!("Found x-project-id header: {}", project_id);
            metrics.project_id = Some(project_id.to_string());
        }

        // Extract organization ID - handle both British and American spellings
        if let Some(org_id) = headers
            .get("x-organization-id")
            .or_else(|| headers.get("x-organisation-id")) // Try both spellings
            .and_then(|v| v.to_str().ok())
        {
            debug!("Found organization ID header: {}", org_id);
            metrics.organization_id = Some(org_id.to_string());
        }

        // Extract user ID
        if let Some(user_id) = headers.get("x-user-id").and_then(|v| v.to_str().ok()) {
            debug!("Found x-user-id header: {}", user_id);
            metrics.user_id = Some(user_id.to_string());
        }

        // Extract experiment ID
        if let Some(experiment_id) = headers.get("x-experiment-id").and_then(|v| v.to_str().ok()) {
            debug!("Found x-experiment-id header: {}", experiment_id);
            metrics.experiment_id = Some(experiment_id.to_string());
        }

        metrics
    }
}

/// The MetricsExtractor trait defines a layered approach to extracting metrics from provider responses
///
/// This architecture provides several key benefits:
/// 1. **Layered Extraction**: Tries provider-specific extraction first, falls back to common patterns
/// 2. **Extensibility**: New providers can be added by implementing just the parts they need to customize
/// 3. **Safety Net**: Common patterns catch metrics when provider-specific logic fails
/// 4. **Maintainability**: Clear separation between provider-specific and common logic
///
/// ## How to add a new provider:
/// 1. Create a new struct for your provider: `struct MyProviderMetricsExtractor;`
/// 2. Implement the required `extract_metrics` method
/// 3. Optionally override `try_extract_provider_specific_streaming_metrics` if your provider
///    needs special handling for streaming responses
/// 4. Update the `get_metrics_extractor` factory function to return your implementation
///
/// The default implementation will handle common patterns automatically.
pub trait MetricsExtractor: Send + Sync {
    /// Extract complete metrics from a full response body
    ///
    /// This is the primary method each provider must implement to extract
    /// metrics from a complete response.
    ///
    /// # Arguments
    /// * `response_body` - The JSON response body from the provider
    ///
    /// # Returns
    /// A ProviderMetrics instance with extracted data
    fn extract_metrics(&self, response_body: &Value) -> ProviderMetrics;

    /// Extract metrics from streaming chunks
    ///
    /// This method implements a layered approach:
    /// 1. First tries provider-specific extraction
    /// 2. Falls back to common extraction patterns if that returns None
    ///
    /// This layered approach allows new providers to work out-of-the-box
    /// while letting existing providers maintain their specialized logic.
    ///
    /// # Arguments
    /// * `chunk` - A string containing a streaming chunk from the provider
    ///
    /// # Returns
    /// `Option<ProviderMetrics>` with metrics if they could be extracted
    fn extract_streaming_metrics(&self, chunk: &str) -> Option<ProviderMetrics> {
        // First try provider-specific detection based on known patterns
        if let Some(metrics) = self.try_extract_provider_specific_streaming_metrics(chunk) {
            return Some(metrics);
        }

        // Then fall back to common extraction patterns as a safety net
        self.try_extract_common_streaming_metrics(chunk)
    }

    /// Provider-specific implementation for streaming metrics
    ///
    /// Override this method to implement custom extraction logic for a specific provider.
    /// The default implementation returns None, which causes the common extraction to be used.
    ///
    /// # Arguments
    /// * `chunk` - A string containing a streaming chunk from the provider
    ///
    /// # Returns
    /// `Option<ProviderMetrics>` with metrics if they could be extracted
    fn try_extract_provider_specific_streaming_metrics(
        &self,
        _chunk: &str,
    ) -> Option<ProviderMetrics> {
        None // Default is to skip provider-specific extraction
    }

    /// Generic implementation that works for most providers
    ///
    /// This provides a safety net for new providers or when specific extraction fails.
    /// It uses common patterns found across most LLM providers to identify and extract
    /// whatever metrics information is available.
    ///
    /// # Arguments
    /// * `chunk` - A string containing a streaming chunk from the provider
    ///
    /// # Returns
    /// `Option<ProviderMetrics>` with metrics if they could be extracted
    fn try_extract_common_streaming_metrics(&self, chunk: &str) -> Option<ProviderMetrics> {
        debug!("Attempting common streaming metrics extraction for chunk");

        // Try to parse the chunk as JSON
        if let Ok(json) = serde_json::from_str::<Value>(chunk) {
            // If we have usage data, extract full metrics
            if json.get("usage").is_some() {
                debug!("Found usage in streaming chunk, extracting metrics");
                return Some(self.extract_metrics(&json));
            }

            // For any provider's streaming, extract what we can even if usage is missing
            let model = json
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown")
                .to_string();

            // Check for general indicators that this is a model output
            let is_llm_response = json.get("choices").is_some()
                || json.get("completion").is_some()
                || json.get("delta").is_some()
                || json.get("finish_reason").is_some();

            if is_llm_response {
                debug!(
                    "LLM streaming response detected in common handler, creating partial metrics"
                );
                return Some(ProviderMetrics {
                    model,
                    provider_latency: Duration::from_millis(0),
                    // Leave token counts and cost as None
                    ..Default::default()
                });
            }
        }

        debug!("No metrics data found in common streaming handler");
        None
    }
}

// Factory function for creating metrics extractors
pub fn get_metrics_extractor(provider: &str) -> Box<dyn MetricsExtractor> {
    use crate::providers::anthropic::AnthropicMetricsExtractor;
    use crate::providers::bedrock::BedrockMetricsExtractor;
    use crate::providers::fireworks::FireworksMetricsExtractor;
    use crate::providers::groq::GroqMetricsExtractor;
    use crate::providers::openai::OpenAIMetricsExtractor;
    use crate::providers::openai_compatible::OpenAICompatibleMetricsExtractor;

    // Normalize the provider name (the `x-provider` header is forwarded as-is,
    // but provider construction lowercases it) so a header like `Gemini` or
    // `OpenRouter` dispatches to the right extractor instead of silently falling
    // back to the OpenAI one and skewing telemetry.
    match provider.to_lowercase().as_str() {
        "anthropic" => Box::new(AnthropicMetricsExtractor),
        "bedrock" => Box::new(BedrockMetricsExtractor),
        "groq" => Box::new(GroqMetricsExtractor),
        "fireworks" => Box::new(FireworksMetricsExtractor), // Fireworks-specific extractor
        // All generic OpenAI-compatible providers share one extractor that reads
        // the standard `usage` object and costs via the shared pricing table.
        "together" | "mistral" | "cohere" | "google" | "gemini" | "deepseek" | "xai" | "grok"
        | "openrouter" | "perplexity" | "greenpt" => Box::new(OpenAICompatibleMetricsExtractor),
        _ => Box::new(OpenAIMetricsExtractor), // Default to OpenAI format
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greenpt_extracts_billed_output_from_total_tokens() {
        let frame = serde_json::json!({
            "usage": {"prompt_tokens": 11, "completion_tokens": 4, "total_tokens": 18}
        });
        let metrics = get_metrics_extractor("GreenPT").extract_metrics(&frame);
        assert_eq!(metrics.output_tokens, Some(7));
    }

    #[test]
    fn greenpt_meters_buffered_and_streamed_usage_without_a_done_marker() {
        use crate::policy::metering::{extract_actual_usage_priced, StreamUsageScanner};
        use crate::policy::pricing::{parse_usage, price_usage, BillableUsage};

        let extractor = get_metrics_extractor("GreenPT");
        for model in ["deepseek-v4.1-flash-1214", "glm-5.4"] {
            let frame = serde_json::json!({
                "model": model, "choices": [],
                "usage": {
                    "prompt_tokens": 11, "completion_tokens": 4, "total_tokens": 15,
                    "prompt_tokens_details": {"cached_tokens": 7}
                }
            });
            let buffered = extractor.extract_metrics(&frame);
            let streamed = extractor
                .extract_streaming_metrics(&frame.to_string())
                .unwrap();
            for metrics in [buffered, streamed] {
                assert_eq!(metrics.model, model);
                assert_eq!(metrics.input_tokens, Some(11));
                assert_eq!(metrics.output_tokens, Some(4));
            }

            // GreenPT can close the stream after the usage frame.
            let mut scanner = StreamUsageScanner::new();
            for chunk in format!("data: {frame}\n\n").as_bytes().chunks(7) {
                scanner.push(chunk);
            }
            scanner.finish();
            let usage = extract_actual_usage_priced(model, "greenpt", &frame).unwrap();
            let parsed = parse_usage(model, "greenpt", &frame).unwrap();
            assert_eq!(parsed.uncached_input_tokens, 4);
            assert_eq!(parsed.cache_read_tokens, 7);
            assert_eq!(usage.input_tokens, 11);
            let expected = BillableUsage {
                cache_read_tokens: 7,
                ..BillableUsage::from_tokens(4, 4)
            };
            assert_eq!(
                usage.cost_usd,
                Some(price_usage(model, &expected).total_usd)
            );
            assert_eq!(scanner.usage_priced(model, "greenpt"), Some(usage));
        }
    }

    #[test]
    fn extractor_dispatch_is_case_insensitive() {
        // `x-provider` reaches us exactly as the client typed it, so `Anthropic`
        // must dispatch to the Anthropic extractor and not fall through to the
        // OpenAI default. Asserted behaviorally on an Anthropic-shaped SSE
        // event, whose token counts the OpenAI extractor does not understand.
        let event = r#"{"type":"message_start","message":{"model":"claude-sonnet-5","usage":{"input_tokens":13,"output_tokens":4}}}"#;
        let lower = get_metrics_extractor("anthropic").extract_streaming_metrics(event);
        assert!(
            lower.as_ref().is_some_and(|m| m.input_tokens == Some(13)),
            "baseline: lowercase `anthropic` reads the event, got {lower:?}"
        );
        for spelling in ["Anthropic", "ANTHROPIC", "aNtHrOpIc"] {
            let got = get_metrics_extractor(spelling).extract_streaming_metrics(event);
            assert_eq!(
                got.map(|m| (m.model, m.input_tokens, m.output_tokens)),
                lower
                    .clone()
                    .map(|m| (m.model, m.input_tokens, m.output_tokens)),
                "{spelling} must dispatch like `anthropic`"
            );
        }
        // Sanity: the dispatch really is what differentiates — the default
        // (OpenAI) extractor does not read Anthropic's token shape.
        let default = get_metrics_extractor("openai").extract_streaming_metrics(event);
        assert_ne!(
            default.map(|m| m.input_tokens),
            Some(Some(13)),
            "test would pass vacuously if every extractor read this event"
        );
    }

    #[test]
    fn merge_streaming_combines_fields_across_chunks() {
        // Anthropic shape: message_start carries model + input tokens, a later
        // message_delta carries output tokens under the placeholder model
        // "claude". The merge must keep the real model and both token counts.
        let mut acc = ProviderMetrics::default();
        acc.merge_streaming(ProviderMetrics {
            model: "claude-sonnet-5".to_string(),
            input_tokens: Some(13),
            ..Default::default()
        });
        acc.merge_streaming(ProviderMetrics {
            model: "claude".to_string(), // placeholder — must not clobber
            output_tokens: Some(4),
            ..Default::default()
        });
        assert_eq!(acc.model, "claude-sonnet-5");
        assert_eq!(acc.input_tokens, Some(13));
        assert_eq!(acc.output_tokens, Some(4));
    }

    #[test]
    fn merge_streaming_rejects_a_placeholder_models_cost_for_a_real_model() {
        let mut acc = ProviderMetrics {
            model: "claude-sonnet-5".to_string(),
            input_tokens: Some(13),
            cost: Some(0.000_039),
            ..Default::default()
        };

        acc.merge_streaming(ProviderMetrics {
            model: "claude".to_string(),
            cost: Some(9.99),
            ..Default::default()
        });

        assert_eq!(acc.model, "claude-sonnet-5");
        assert_eq!(
            acc.cost,
            Some(0.000_039),
            "a cost computed for a placeholder model must not replace the real model's cost"
        );
    }

    #[test]
    fn merge_streaming_clears_cost_when_a_placeholder_chunk_adds_priced_tokens() {
        // Anthropic's message_start can price the input side under the real
        // model, while message_delta adds output tokens under the extractor's
        // `claude` placeholder. The placeholder chunk's own cost cannot be
        // paired with the retained real model; the merged view must be repriced.
        let mut acc = ProviderMetrics {
            model: "claude-sonnet-5".to_string(),
            input_tokens: Some(13),
            cost: Some(0.000_039),
            ..Default::default()
        };

        acc.merge_streaming(ProviderMetrics {
            model: "claude".to_string(),
            output_tokens: Some(4),
            cost: Some(9.99),
            ..Default::default()
        });

        assert_eq!(acc.model, "claude-sonnet-5");
        assert_eq!(acc.input_tokens, Some(13));
        assert_eq!(acc.output_tokens, Some(4));
        assert_eq!(
            acc.cost, None,
            "changed billable tokens must force downstream repricing"
        );
    }

    #[test]
    fn merge_streaming_invalidates_cost_when_tokens_are_replaced() {
        // A later chunk replaces a populated token count without carrying a new
        // cost: the earlier cost is now stale and must be cleared so the
        // middleware recomputes it from the merged view.
        let mut acc = ProviderMetrics {
            model: "gpt-4o".to_string(),
            input_tokens: Some(10),
            cost: Some(0.01),
            ..Default::default()
        };
        acc.merge_streaming(ProviderMetrics {
            model: "unknown".to_string(),
            input_tokens: Some(12), // a later, better value wins
            ..Default::default()
        });
        assert_eq!(acc.model, "gpt-4o");
        assert_eq!(acc.input_tokens, Some(12));
        assert_eq!(acc.cost, None, "replaced tokens must invalidate the cost");
    }

    #[test]
    fn merge_streaming_keeps_cost_when_nothing_it_priced_changes() {
        let mut acc = ProviderMetrics {
            model: "gpt-4o".to_string(),
            input_tokens: Some(10),
            output_tokens: Some(5),
            cost: Some(0.01),
            ..Default::default()
        };
        // Same values re-reported, plus a field that was previously None.
        acc.merge_streaming(ProviderMetrics {
            model: "gpt-4o".to_string(),
            input_tokens: Some(10),
            total_tokens: Some(15),
            ..Default::default()
        });
        assert_eq!(acc.cost, Some(0.01), "unchanged tokens keep the cost");
        // A newer chunk carrying its own cost always wins.
        acc.merge_streaming(ProviderMetrics {
            model: "gpt-4o".to_string(),
            output_tokens: Some(9),
            cost: Some(0.02),
            ..Default::default()
        });
        assert_eq!(acc.cost, Some(0.02));
        assert_eq!(acc.output_tokens, Some(9));
    }
}
