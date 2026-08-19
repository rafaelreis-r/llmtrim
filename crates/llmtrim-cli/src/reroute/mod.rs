//! Subscription reroute: send intercepted Anthropic `/v1/messages` traffic to a *different*
//! subscription's backend (ChatGPT/Codex, Kimi, or Grok) instead of Anthropic, translating the
//! request and streamed response between wire shapes.
//!
//! This is opt-in (`sub = "codex"|"kimi"|"grok"` in the config, off by default) and rides the
//! existing MITM path: [`crate::serve`] rewrites the intercepted request's URI authority to the
//! provider host and swaps in the translated body + provider auth, so hudsucker forwards it over
//! the same client and `handle_response` streams the translated reply back. Nothing here opens its
//! own socket except the one-time OAuth flows in [`auth`].
//!
//! **Terms of service:** driving a ChatGPT/Kimi/Grok *subscription* through a non-official client
//! is a gray area and can get that account restricted. Reroute is off by default and the
//! `auth login` commands print this warning. Use at your own risk.

pub mod auth;
pub mod catalog;
pub mod codex;
pub mod context_limit;
pub mod continuation;
pub mod custom;
pub mod grok;
pub mod kimi;
pub mod minimax;
pub mod quota;
pub mod read_rewrite;
pub mod route;
pub mod sse;
#[cfg(feature = "breakdown")]
pub mod tui;

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{Value, json};

/// The rewritten upstream request: how [`crate::serve`] should retarget the intercepted Anthropic
/// request at the provider. The caller sets the request URI authority to `host`, path to `path`,
/// replaces the body with `body`, and applies `headers` (after stripping the client's Anthropic
/// auth). `model` is the resolved upstream model (for the ledger + the response reducer).
pub struct UpstreamRewrite {
    /// URL scheme for the upstream request, `https` for every subscription backend llmtrim
    /// ships. `custom` may resolve `http` so a user-run endpoint on loopback is reachable; every
    /// call site must build its URL through [`UpstreamRewrite::url`] rather than hardcoding one.
    pub scheme: String,
    /// Authority, not a bare hostname: `custom` may carry `host:port`.
    pub host: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub model: String,
    pub provider: SubProvider,
}

impl UpstreamRewrite {
    /// The absolute upstream URL. The single place scheme, authority, and path are joined, so a
    /// non-443 or plaintext endpoint cannot be reachable on one path and silently reverted to
    /// `https` on another (the replay and compact-retry paths build their own copies).
    pub fn url(&self) -> String {
        format!("{}://{}{}", self.scheme, self.host, self.path)
    }
}

/// Translate an intercepted Anthropic `/v1/messages` body into a provider-targeted request, using
/// the resolved subscription token. Pure except that model resolution reads `overrides`.
pub fn build_upstream(
    provider: SubProvider,
    anthropic_body: &Value,
    overrides: &BTreeMap<String, String>,
    token: &auth::TokenSet,
    session_id: Option<&str>,
) -> Result<UpstreamRewrite> {
    build_upstream_for_model(provider, anthropic_body, None, overrides, token, session_id)
}

/// Internal variant that resolves a compact candidate without changing the client-visible model in
/// the Anthropic body. The public wrapper above retains its stable five-argument API.
pub(crate) fn build_upstream_for_model(
    provider: SubProvider,
    anthropic_body: &Value,
    logical_model: Option<&str>,
    overrides: &BTreeMap<String, String>,
    token: &auth::TokenSet,
    session_id: Option<&str>,
) -> Result<UpstreamRewrite> {
    build_upstream_with_model(
        provider,
        anthropic_body,
        logical_model,
        overrides,
        token,
        session_id,
        false,
    )
}

/// Build a request for a concrete model selected by a routed custom agent. Unlike compact/tier
/// routing, this never substitutes another model behind the explicit selection.
pub(crate) fn build_upstream_for_explicit_model(
    provider: SubProvider,
    anthropic_body: &Value,
    model: &str,
    overrides: &BTreeMap<String, String>,
    token: &auth::TokenSet,
    session_id: Option<&str>,
) -> Result<UpstreamRewrite> {
    build_upstream_with_model(
        provider,
        anthropic_body,
        Some(model),
        overrides,
        token,
        session_id,
        true,
    )
}

fn build_upstream_with_model(
    provider: SubProvider,
    anthropic_body: &Value,
    logical_model: Option<&str>,
    overrides: &BTreeMap<String, String>,
    token: &auth::TokenSet,
    session_id: Option<&str>,
    explicit: bool,
) -> Result<UpstreamRewrite> {
    let incoming = logical_model.unwrap_or_else(|| {
        anthropic_body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
    });
    let mut model = resolve_model(provider, incoming, overrides);
    // Hosted web_search needs the full Responses API; luna only exists on the lite lane and
    // 404s there as a `-free` id, so upgrade to the nearest full-lane sibling.
    if !explicit && provider == SubProvider::Codex && codex::has_hosted_web_search(anthropic_body) {
        model = codex::full_lane_web_search_model(&model).to_string();
    }
    let (host, path, body, headers) = match provider {
        SubProvider::Codex => {
            // `-fast` is a service-tier hint for Codex (not a model id); Grok ids keep `-fast`
            // literally and never take this path.
            let priority = incoming_wants_priority_tier(incoming);
            let b = codex::build_request_body_with_priority(
                anthropic_body,
                &model,
                session_id,
                priority,
            )?;
            let h = codex::request_headers_with_mode(
                &token.access,
                token.account_id.as_deref(),
                session_id,
                codex::uses_official_codex_client(&model),
            );
            (codex::HOST, codex::PATH, serde_json::to_vec(&b)?, h)
        }
        SubProvider::Kimi => {
            let b = kimi::build_request_body(anthropic_body, &model, session_id)?;
            let h = kimi::request_headers(&token.access, token.account_id.as_deref(), session_id);
            (kimi::HOST, kimi::PATH, serde_json::to_vec(&b)?, h)
        }
        SubProvider::Grok => {
            let b = grok::build_request_body(anthropic_body, &model, session_id)?;
            let h = grok::request_headers(&token.access, token.account_id.as_deref(), session_id);
            (grok::HOST, grok::PATH, serde_json::to_vec(&b)?, h)
        }
        SubProvider::Minimax => {
            let b = minimax::build_request_body(anthropic_body, &model, session_id)?;
            let h =
                minimax::request_headers(&token.access, token.account_id.as_deref(), session_id);
            (minimax::HOST, minimax::PATH, serde_json::to_vec(&b)?, h)
        }
        // Custom is the one provider whose destination is not a compile-time constant, so it
        // returns early with the configured scheme/authority/path instead of falling through to
        // the shared `https://HOST + PATH` tail below.
        SubProvider::Custom => {
            let endpoint = custom::configured().ok_or_else(|| {
                anyhow::anyhow!(
                    "llmtrim: `sub = \"custom\"` is active but no valid [sub.custom] endpoint is \
                     configured — run `llmtrim sub status` for the specific key"
                )
            })?;
            if model.is_empty() {
                anyhow::bail!(
                    "llmtrim: no upstream model resolved for the custom endpoint — set \
                     sub.custom.model"
                );
            }
            let b =
                custom::build_request_body(endpoint.format, anthropic_body, &model, session_id)?;
            let h = custom::request_headers(endpoint.format, &token.access);
            return Ok(UpstreamRewrite {
                scheme: endpoint.scheme.clone(),
                host: endpoint.authority.clone(),
                path: endpoint.path.clone(),
                headers: h,
                body: serde_json::to_vec(&b)?,
                model,
                provider,
            });
        }
    };
    Ok(UpstreamRewrite {
        // Every shipped provider is a public host reached over TLS on the default port.
        scheme: "https".to_string(),
        host: host.to_string(),
        path: path.to_string(),
        headers,
        body,
        model,
        provider,
    })
}

/// Provider-dispatching wrapper over the provider reducers, so [`crate::serve`] can hold one
/// reducer regardless of provider and stream the translated Anthropic SSE incrementally.
#[non_exhaustive]
pub enum StreamReducer {
    Codex(codex::Reducer),
    Kimi(kimi::Reducer),
    Grok(grok::Reducer),
    Minimax(minimax::Reducer),
    Custom(custom::Reducer),
}

impl StreamReducer {
    pub fn new(provider: SubProvider, model: &str) -> Self {
        match provider {
            SubProvider::Codex => StreamReducer::Codex(codex::Reducer::new(model)),
            SubProvider::Kimi => StreamReducer::Kimi(kimi::Reducer::new(model)),
            SubProvider::Grok => StreamReducer::Grok(grok::Reducer::new(model)),
            SubProvider::Minimax => StreamReducer::Minimax(minimax::Reducer::new(model)),
            // The configured format decides which reducer runs. If the endpoint went away between
            // request and response, fall back to the Anthropic passthrough reducer: the request
            // could not have been built without a configured endpoint, so this is unreachable in
            // practice and only avoids a panic on a torn-down daemon.
            SubProvider::Custom => {
                let format = custom::configured()
                    .map(|e| e.format)
                    .unwrap_or(custom::Format::Anthropic);
                StreamReducer::Custom(custom::Reducer::new(format, model))
            }
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<sse::ReduceEvent> {
        match self {
            StreamReducer::Codex(r) => r.push(chunk),
            StreamReducer::Kimi(r) => r.push(chunk),
            StreamReducer::Grok(r) => r.push(chunk),
            StreamReducer::Minimax(r) => r.push(chunk),
            StreamReducer::Custom(r) => r.push(chunk),
        }
    }

    pub fn finish(&mut self) -> Vec<sse::ReduceEvent> {
        match self {
            StreamReducer::Codex(r) => r.finish(),
            StreamReducer::Kimi(r) => r.finish(),
            StreamReducer::Grok(r) => r.finish(),
            StreamReducer::Minimax(r) => r.finish(),
            StreamReducer::Custom(r) => r.finish(),
        }
    }

    /// For Codex continuation: take the assistant output items (text + function calls)
    /// accumulated during reduction for this turn, to append to the transcript for next-turn
    /// delta detection. Safe no-op for Kimi/Grok.
    pub fn take_codex_output_items(&mut self) -> Vec<Value> {
        match self {
            StreamReducer::Codex(r) => r.take_output_items(),
            StreamReducer::Kimi(_)
            | StreamReducer::Grok(_)
            | StreamReducer::Minimax(_)
            | StreamReducer::Custom(_) => vec![],
        }
    }
}

/// Answer Claude Code's `/v1/messages/count_tokens` locally (the request is being billed against
/// the sub provider, not Anthropic, so we can't proxy it). Returns the Anthropic-shaped
/// `{"input_tokens": N}` JSON. Deliberately biased to *over*-estimate: an undercount makes Claude
/// Code compact late and overflow the real upstream context window. We count the concatenated text
/// with the Anthropic tokenizer and add a small per-message + safety margin.
pub fn count_tokens_json(anthropic_body: &Value) -> Value {
    let mut text = String::new();
    if let Some(system) = anthropic_body.get("system") {
        collect_text(system, &mut text);
    }
    let mut messages = 0usize;
    if let Some(arr) = anthropic_body.get("messages").and_then(|v| v.as_array()) {
        messages = arr.len();
        for m in arr {
            if let Some(c) = m.get("content") {
                collect_text(c, &mut text);
            }
        }
    }
    if let Some(tools) = anthropic_body.get("tools") {
        collect_text(tools, &mut text);
    }
    let model = anthropic_body.get("model").and_then(|v| v.as_str());
    let base = count_text_tokens(&text, model);
    // +4 tokens/message envelope, then a 10% safety margin (never undercount).
    let est = (((base + messages as i64 * 4) as f64) * 1.1).ceil() as i64;
    json!({ "input_tokens": est })
}

/// Recursively harvest every string leaf's text from an Anthropic content value into `out`.
fn collect_text(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push(' ');
        }
        Value::Array(a) => a.iter().for_each(|e| collect_text(e, out)),
        Value::Object(o) => o.values().for_each(|e| collect_text(e, out)),
        _ => {}
    }
}

/// Token count of `text` via llmtrim's Anthropic tokenizer; falls back to a chars/3.5 estimate
/// (which over-counts typical English/code) if a counter can't be built.
fn count_text_tokens(text: &str, model: Option<&str>) -> i64 {
    use llmtrim_core::ir::ProviderKind;
    match llmtrim_core::tokenizer::counter_for(ProviderKind::Anthropic, model) {
        Ok(counter) => counter.count(text) as i64,
        Err(_) => (text.chars().count() as f64 / 3.5).ceil() as i64,
    }
}

/// Which subscription backend intercepted Anthropic traffic is rerouted to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubProvider {
    Codex,
    Kimi,
    Grok,
    Minimax,
    /// Generic user-configured endpoint: host, path, wire format, and credential all come from
    /// `[sub.custom]` rather than compile-time constants.
    Custom,
}

impl SubProvider {
    /// Parse the `sub` config value. `None` for unset/`off`/unknown (the serve layer logs an
    /// unknown value once; unknown never silently reroutes).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "codex" | "chatgpt" | "openai" => Some(SubProvider::Codex),
            "kimi" | "moonshot" => Some(SubProvider::Kimi),
            "grok" | "xai" | "x-ai" => Some(SubProvider::Grok),
            "minimax" | "mm" => Some(SubProvider::Minimax),
            // No short alias on purpose: an abbreviation would collide with a future real
            // provider whose name starts the same way.
            "custom" => Some(SubProvider::Custom),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SubProvider::Codex => "codex",
            SubProvider::Kimi => "kimi",
            SubProvider::Grok => "grok",
            SubProvider::Minimax => "minimax",
            SubProvider::Custom => "custom",
        }
    }
}

/// The four Claude model tiers Claude Code selects between (plus the background small/fast tier,
/// `haiku`). Every incoming model id classifies into one of these; the tier maps to a concrete
/// provider model via the preset + user overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Opus,
    Sonnet,
    Haiku,
    Fable,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Opus => "opus",
            Tier::Sonnet => "sonnet",
            Tier::Haiku => "haiku",
            Tier::Fable => "fable",
        }
    }

    /// Display / editor order: flagship first (Fable), then Opus → Sonnet → Haiku.
    pub const ALL: [Tier; 4] = [Tier::Fable, Tier::Opus, Tier::Sonnet, Tier::Haiku];
}

/// Classify an incoming Anthropic model id into a [`Tier`] by substring, matching both the family
/// aliases (`opus`) and the dated ids (`claude-opus-4-8`). `None` when the id names no known tier
/// (e.g. it is already a concrete provider id like `gpt-5.5`, or a future/unknown Claude id).
pub fn classify_tier(model: &str) -> Option<Tier> {
    let m = model.to_ascii_lowercase();
    // Order matters only in that each keyword is unique across tiers.
    if m.contains("opus") {
        Some(Tier::Opus)
    } else if m.contains("sonnet") {
        Some(Tier::Sonnet)
    } else if m.contains("haiku") {
        Some(Tier::Haiku)
    } else if m.contains("fable") {
        Some(Tier::Fable)
    } else {
        None
    }
}

/// The built-in default preset for Codex (the single `balanced` preset). Opus maps to the deep
/// reasoning flagship (`gpt-5.6-terra`), Sonnet to the balanced flagship (`gpt-5.6-luna`), Fable
/// to the fast flagship (`gpt-5.6-sol`), and Haiku to the small/fast model (Claude Code's
/// background title/token calls land on Haiku, so it should be cheap). Kimi has one model and
/// ignores tiers.
pub fn default_codex_tier_model(tier: Tier) -> &'static str {
    match tier {
        Tier::Opus => "gpt-5.6-terra",
        Tier::Sonnet => "gpt-5.6-luna",
        Tier::Haiku => "gpt-5.4-mini",
        Tier::Fable => "gpt-5.6-sol",
    }
}

/// Built-in Grok tier preset: flagship for heavy tiers, composer-fast for Haiku (background
/// title/token calls).
pub fn default_grok_tier_model(tier: Tier) -> &'static str {
    match tier {
        Tier::Opus | Tier::Sonnet | Tier::Fable => "grok-4.6",
        Tier::Haiku => "grok-composer-2.5-fast",
    }
}

/// Kimi exposes a single wire model; every tier and alias collapses to it.
pub const KIMI_MODEL: &str = "kimi-for-coding";

/// MiniMax's sole flagship (Anthropic-native Token Plan endpoint); every tier collapses to it.
pub const MINIMAX_MODEL: &str = "MiniMax-M3";

/// Grok models the CLI subscription endpoint accepts.
pub const GROK_MODELS: [&str; 2] = ["grok-4.6", "grok-composer-2.5-fast"];

/// Resolve the incoming Anthropic model id to the upstream provider model for `provider`, applying
/// (in order): an exact-id override, then the tier's override, then the preset default. `overrides`
/// is [`llmtrim_core::config::RuntimeConfig::sub_tiers`] (keys lowercased: tier names or exact ids).
///
/// - A model already in concrete provider form (no tier keyword) with no exact override passes
///   through unchanged after `[1m]`/`-fast` normalization by the caller — here it falls back to the
///   `sonnet` tier only if it also isn't a provider id. See [`normalize_incoming`].
pub fn resolve_model(
    provider: SubProvider,
    incoming: &str,
    overrides: &std::collections::BTreeMap<String, String>,
) -> String {
    let (base, fast) = normalize_incoming(incoming);
    // Codex uses a trailing `-fast` as a service-tier hint. Grok model ids include it literally
    // (`grok-composer-2.5-fast`), so reattach it for Grok before any lookup/passthrough.
    let base = if provider == SubProvider::Grok && fast {
        format!("{base}-fast")
    } else {
        base
    };
    if provider == SubProvider::Kimi {
        return KIMI_MODEL.to_string();
    }
    if provider == SubProvider::Minimax {
        return MINIMAX_MODEL.to_string();
    }
    if provider == SubProvider::Custom {
        // llmtrim ships no catalog for a user-run endpoint, so the mapping is the only source of
        // truth. The config reader pre-fills every unset tier with `sub.custom.model` (KTD9), so
        // an exact-id or tier hit is the normal path and an empty map means unconfigured — which
        // the dispatch reports by key rather than sending a Claude id upstream.
        let key = base.to_ascii_lowercase();
        if let Some(m) = overrides.get(&key) {
            return m.clone();
        }
        if let Some(tier) = classify_tier(&base)
            && let Some(m) = overrides.get(tier.as_str())
        {
            return m.clone();
        }
        // A hand-edited config can leave a tier unmapped. Fall back to `sonnet` like the Codex and
        // Grok arms do, rather than to whichever key sorts first, which would make the choice
        // depend on the alphabet. Empty means unconfigured, which the dispatch reports by key.
        return overrides
            .get(Tier::Sonnet.as_str())
            .or_else(|| overrides.values().next())
            .cloned()
            .unwrap_or_default();
    }
    let key = base.to_ascii_lowercase();
    // 1. Exact-id override (only if it is a model this provider can actually serve — a window
    //    `/sub on grok` with global `sub = codex` must not apply `opus = "gpt-5.6-terra"`).
    if let Some(m) = overrides.get(&key)
        && model_ok_for(provider, m)
    {
        return m.clone();
    }
    // 2. Tier override, then preset default.
    if let Some(tier) = classify_tier(&base) {
        if let Some(m) = overrides.get(tier.as_str())
            && model_ok_for(provider, m)
        {
            return m.clone();
        }
        return match provider {
            SubProvider::Codex => default_codex_tier_model(tier).to_string(),
            SubProvider::Grok => default_grok_tier_model(tier).to_string(),
            SubProvider::Kimi => KIMI_MODEL.to_string(),
            SubProvider::Minimax => MINIMAX_MODEL.to_string(),
            // Custom has no built-in preset and returned above.
            SubProvider::Custom => unreachable!("custom resolves from overrides earlier"),
        };
    }
    // 3. Not a Claude tier: pass through known provider ids; otherwise fall back to sonnet.
    match provider {
        SubProvider::Codex if is_codex_model(&base) => base,
        SubProvider::Grok if is_grok_model(&base) => base,
        SubProvider::Codex => overrides
            .get(Tier::Sonnet.as_str())
            .filter(|m| model_ok_for(SubProvider::Codex, m))
            .cloned()
            .unwrap_or_else(|| default_codex_tier_model(Tier::Sonnet).to_string()),
        SubProvider::Grok => overrides
            .get(Tier::Sonnet.as_str())
            .filter(|m| model_ok_for(SubProvider::Grok, m))
            .cloned()
            .unwrap_or_else(|| default_grok_tier_model(Tier::Sonnet).to_string()),
        SubProvider::Kimi => KIMI_MODEL.to_string(),
        SubProvider::Minimax => MINIMAX_MODEL.to_string(),
        // Custom has no built-in preset and returned above.
        SubProvider::Custom => unreachable!("custom resolves from overrides earlier"),
    }
}

/// Whether `model` is a wire id the given subscription backend can accept. Foreign ids (Codex
/// models under a Grok window override, etc.) are rejected so the tier preset fills in instead.
fn model_ok_for(provider: SubProvider, model: &str) -> bool {
    match provider {
        SubProvider::Codex => is_codex_model(model),
        SubProvider::Grok => is_grok_model(model),
        SubProvider::Kimi => model == KIMI_MODEL || model.starts_with("kimi"),
        SubProvider::Minimax => {
            model == MINIMAX_MODEL || model.starts_with("MiniMax") || model.starts_with("minimax")
        }
        // llmtrim cannot know a private endpoint's id space, and rejecting a valid id would
        // strand a working config. Any non-empty id is accepted.
        SubProvider::Custom => !model.is_empty(),
    }
}

/// System text blocks beginning with this marker are Claude Code billing metadata smuggled as a
/// system block, not prompt content. Its `cch=` field changes every turn, so forwarding it poisons
/// the head of the provider's cached prefix and every turn pays a cold prompt cache.
pub const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";

/// Flatten an Anthropic `system` (string or block array) into one string for providers that take a
/// single system/instructions field, dropping [`BILLING_HEADER_PREFIX`] blocks. `None` when nothing
/// survives.
pub fn flatten_system_text(system: Option<&Value>) -> Option<String> {
    let texts: Vec<&str> = match system? {
        Value::String(s) => vec![s.as_str()],
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect(),
        _ => return None,
    };
    let kept: Vec<&str> = texts
        .into_iter()
        .filter(|t| !t.starts_with(BILLING_HEADER_PREFIX) && !t.is_empty())
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("\n\n"))
    }
}

/// The Codex models the ChatGPT backend actually accepts. A model outside this set 400s upstream;
/// the caller can still send it (forward-compat) but the mapping editor picks from this list.
pub const CODEX_MODELS: [&str; 9] = [
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.6-sol",
    "gpt-5.2",
    "gpt-5.3-codex",
    "gpt-5.3-codex-spark",
    "gpt-5.4",
    "gpt-5.4-mini",
    "gpt-5.5",
];

fn is_codex_model(m: &str) -> bool {
    let m = m.to_ascii_lowercase();
    CODEX_MODELS.contains(&m.as_str()) || m.starts_with("gpt-")
}

fn is_grok_model(m: &str) -> bool {
    let m = m.to_ascii_lowercase();
    GROK_MODELS.contains(&m.as_str()) || m.starts_with("grok-")
}

/// Strip Claude Code's local `[1m]` context-window hint and a trailing `-fast` service-tier
/// suffix, returning `(base_model, fast_requested)`. The `[1m]` suffix is a client-only compaction
/// hint and must never reach upstream; `-fast` maps to a priority service tier, not a model id.
pub fn normalize_incoming(model: &str) -> (String, bool) {
    let mut m = model.trim();
    // `[1m]` is case-insensitive per Claude Code.
    if m.len() >= 4 && m[m.len() - 4..].eq_ignore_ascii_case("[1m]") {
        m = m[..m.len() - 4].trim();
    }
    if let Some(base) = m.strip_suffix("-fast") {
        (base.to_string(), true)
    } else {
        (m.to_string(), false)
    }
}

/// Whether the incoming Anthropic model id requested Codex priority service tier via a trailing
/// `-fast` (after stripping `[1m]`). Callers must only apply this on the Codex path — Grok model
/// ids can literally contain `-fast` (e.g. `grok-composer-2.5-fast`).
pub fn incoming_wants_priority_tier(incoming: &str) -> bool {
    normalize_incoming(incoming).1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn classify_handles_aliases_and_dated_ids() {
        assert_eq!(classify_tier("opus"), Some(Tier::Opus));
        assert_eq!(classify_tier("claude-opus-4-8"), Some(Tier::Opus));
        assert_eq!(classify_tier("claude-sonnet-5"), Some(Tier::Sonnet));
        assert_eq!(
            classify_tier("claude-haiku-4-5-20251001"),
            Some(Tier::Haiku)
        );
        assert_eq!(classify_tier("claude-fable-5"), Some(Tier::Fable));
        assert_eq!(classify_tier("gpt-5.5"), None);
    }

    #[test]
    fn normalize_strips_1m_and_fast() {
        assert_eq!(normalize_incoming("gpt-5.5[1m]"), ("gpt-5.5".into(), false));
        assert_eq!(normalize_incoming("gpt-5.5[1M]"), ("gpt-5.5".into(), false));
        assert_eq!(
            normalize_incoming("gpt-5.4-mini-fast"),
            ("gpt-5.4-mini".into(), true)
        );
        assert_eq!(
            normalize_incoming("claude-opus-4-8[1m]"),
            ("claude-opus-4-8".into(), false)
        );
    }

    #[test]
    fn default_preset_maps_fable_to_flagship() {
        let ov = BTreeMap::new();
        assert_eq!(
            resolve_model(SubProvider::Codex, "claude-opus-4-8", &ov),
            "gpt-5.6-terra"
        );
        assert_eq!(
            resolve_model(SubProvider::Codex, "sonnet", &ov),
            "gpt-5.6-luna"
        );
        assert_eq!(
            resolve_model(SubProvider::Codex, "claude-sonnet-5", &ov),
            "gpt-5.6-luna"
        );
        assert_eq!(
            resolve_model(SubProvider::Codex, "haiku", &ov),
            "gpt-5.4-mini"
        );
        assert_eq!(
            resolve_model(SubProvider::Codex, "claude-fable-5", &ov),
            "gpt-5.6-sol"
        );
    }

    #[test]
    fn overrides_win_over_preset() {
        let mut ov = BTreeMap::new();
        ov.insert("sonnet".to_string(), "gpt-5.3-codex".to_string());
        assert_eq!(
            resolve_model(SubProvider::Codex, "claude-sonnet-5", &ov),
            "gpt-5.3-codex"
        );
        // exact-id override beats the tier
        ov.insert("claude-sonnet-5".to_string(), "gpt-5.5".to_string());
        assert_eq!(
            resolve_model(SubProvider::Codex, "claude-sonnet-5", &ov),
            "gpt-5.5"
        );
    }

    #[test]
    fn kimi_collapses_every_tier() {
        let ov = BTreeMap::new();
        assert_eq!(
            resolve_model(SubProvider::Kimi, "claude-opus-4-8", &ov),
            KIMI_MODEL
        );
        assert_eq!(resolve_model(SubProvider::Kimi, "gpt-5.5", &ov), KIMI_MODEL);
    }

    #[test]
    fn minimax_collapses_every_tier() {
        let ov = BTreeMap::new();
        assert_eq!(
            resolve_model(SubProvider::Minimax, "claude-opus-4-8", &ov),
            MINIMAX_MODEL
        );
        assert_eq!(
            resolve_model(SubProvider::Minimax, "gpt-5.5", &ov),
            MINIMAX_MODEL
        );
        // Even a tier override can't swap the sole model (foreign id rejected).
        let mut ov2 = BTreeMap::new();
        ov2.insert("opus".to_string(), "gpt-5.6-terra".to_string());
        assert_eq!(
            resolve_model(SubProvider::Minimax, "claude-opus-4-8", &ov2),
            MINIMAX_MODEL
        );
    }

    #[test]
    fn parse_accepts_custom_without_a_short_alias() {
        assert_eq!(SubProvider::parse("custom"), Some(SubProvider::Custom));
        assert_eq!(SubProvider::parse("  CUSTOM "), Some(SubProvider::Custom));
        assert_eq!(SubProvider::as_str(SubProvider::Custom), "custom");
        // No short alias: an abbreviation would collide with a future real provider name.
        assert_eq!(SubProvider::parse("c"), None);
        assert_eq!(SubProvider::parse("cust"), None);
    }

    #[test]
    fn parse_still_rejects_unknown_values() {
        // An unknown provider must never silently become Custom.
        for unknown in ["cursor", "vllm", "localhost", "", "  "] {
            assert_eq!(SubProvider::parse(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn parse_accepts_minimax_aliases() {
        assert_eq!(SubProvider::parse("minimax"), Some(SubProvider::Minimax));
        assert_eq!(SubProvider::parse("mm"), Some(SubProvider::Minimax));
        assert_eq!(SubProvider::as_str(SubProvider::Minimax), "minimax");
    }

    #[test]
    fn default_grok_preset_maps_tiers() {
        let ov = BTreeMap::new();
        assert_eq!(
            resolve_model(SubProvider::Grok, "claude-opus-4-8", &ov),
            "grok-4.6"
        );
        assert_eq!(resolve_model(SubProvider::Grok, "sonnet", &ov), "grok-4.6");
        assert_eq!(
            resolve_model(SubProvider::Grok, "claude-fable-5", &ov),
            "grok-4.6"
        );
        assert_eq!(
            resolve_model(SubProvider::Grok, "haiku", &ov),
            "grok-composer-2.5-fast"
        );
        assert_eq!(
            resolve_model(SubProvider::Grok, "grok-composer-2.5-fast", &ov),
            "grok-composer-2.5-fast"
        );
    }

    #[test]
    fn parse_accepts_grok_aliases() {
        assert_eq!(SubProvider::parse("grok"), Some(SubProvider::Grok));
        assert_eq!(SubProvider::parse("xai"), Some(SubProvider::Grok));
        assert_eq!(SubProvider::as_str(SubProvider::Grok), "grok");
    }

    #[test]
    fn grok_ignores_codex_tier_overrides() {
        // Global `sub on codex` writes opus→gpt-5.6-terra; a window `/sub on grok` must not
        // forward that Codex model id to the Grok backend.
        let mut ov = BTreeMap::new();
        ov.insert("opus".to_string(), "gpt-5.6-terra".to_string());
        ov.insert("sonnet".to_string(), "gpt-5.6-luna".to_string());
        ov.insert("haiku".to_string(), "gpt-5.4-mini".to_string());
        assert_eq!(
            resolve_model(SubProvider::Grok, "claude-opus-4-8", &ov),
            "grok-4.6"
        );
        assert_eq!(
            resolve_model(SubProvider::Grok, "haiku", &ov),
            "grok-composer-2.5-fast"
        );
        // A legitimate Grok override still wins.
        ov.insert("opus".to_string(), "grok-4.6".to_string());
        assert_eq!(
            resolve_model(SubProvider::Grok, "claude-opus-4-8", &ov),
            "grok-4.6"
        );
    }

    #[test]
    fn codex_ignores_grok_tier_overrides() {
        let mut ov = BTreeMap::new();
        ov.insert("opus".to_string(), "grok-4.6".to_string());
        assert_eq!(
            resolve_model(SubProvider::Codex, "claude-opus-4-8", &ov),
            "gpt-5.6-terra"
        );
    }

    #[test]
    fn concrete_codex_model_passes_through() {
        let ov = BTreeMap::new();
        assert_eq!(
            resolve_model(SubProvider::Codex, "gpt-5.3-codex", &ov),
            "gpt-5.3-codex"
        );
        assert_eq!(
            resolve_model(SubProvider::Codex, "gpt-5.5[1m]", &ov),
            "gpt-5.5"
        );
    }

    #[test]
    fn unknown_non_codex_falls_back_to_sonnet() {
        let ov = BTreeMap::new();
        assert_eq!(
            resolve_model(SubProvider::Codex, "mystery-model", &ov),
            "gpt-5.6-luna"
        );
    }

    #[test]
    fn codex_web_search_upgrades_luna_to_sol() {
        let token = auth::TokenSet {
            access: "tok".into(),
            account_id: None,
        };
        let body = serde_json::json!({
            "model": "claude-sonnet-5",
            "messages": [],
            "tools": [{ "type": "web_search_20250305", "name": "web_search" }],
            "tool_choice": { "type": "tool", "name": "web_search" }
        });
        let up = build_upstream(SubProvider::Codex, &body, &BTreeMap::new(), &token, None)
            .expect("build");
        assert_eq!(up.model, "gpt-5.6-sol");
        let parsed: serde_json::Value = serde_json::from_slice(&up.body).expect("json");
        assert_eq!(parsed["model"], "gpt-5.6-sol");
        assert_eq!(parsed["tool_choice"]["type"], "allowed_tools");
        assert_eq!(
            parsed["tool_choice"]["tools"],
            serde_json::json!([{ "type": "web_search" }])
        );
    }

    #[test]
    fn explicit_codex_model_is_not_upgraded_for_web_search() {
        let token = auth::TokenSet {
            access: "tok".into(),
            account_id: None,
        };
        let body = serde_json::json!({
            "model": "claude-sonnet-5",
            "messages": [],
            "tools": [{ "type": "web_search_20250305", "name": "web_search" }]
        });
        let up = build_upstream_for_explicit_model(
            SubProvider::Codex,
            &body,
            "gpt-5.6-luna",
            &BTreeMap::new(),
            &token,
            None,
        )
        .expect("build");
        assert_eq!(up.model, "gpt-5.6-luna");
    }

    #[test]
    fn codex_fast_suffix_sets_priority_service_tier() {
        let token = auth::TokenSet {
            access: "tok".into(),
            account_id: None,
        };
        let body = serde_json::json!({
            "model": "gpt-5.4-mini-fast",
            "messages": []
        });
        let up = build_upstream(SubProvider::Codex, &body, &BTreeMap::new(), &token, None)
            .expect("build");
        assert_eq!(up.model, "gpt-5.4-mini");
        let parsed: serde_json::Value = serde_json::from_slice(&up.body).expect("json");
        assert_eq!(parsed["model"], "gpt-5.4-mini");
        assert_eq!(parsed["service_tier"], "priority");
    }

    #[test]
    fn codex_non_fast_omits_service_tier() {
        let token = auth::TokenSet {
            access: "tok".into(),
            account_id: None,
        };
        let body = serde_json::json!({
            "model": "gpt-5.4-mini",
            "messages": []
        });
        let up = build_upstream(SubProvider::Codex, &body, &BTreeMap::new(), &token, None)
            .expect("build");
        let parsed: serde_json::Value = serde_json::from_slice(&up.body).expect("json");
        assert_eq!(parsed["model"], "gpt-5.4-mini");
        assert!(parsed.get("service_tier").is_none());
    }

    #[test]
    fn grok_fast_model_id_keeps_literal_suffix_without_service_tier() {
        let token = auth::TokenSet {
            access: "tok".into(),
            account_id: None,
        };
        let body = serde_json::json!({
            "model": "grok-composer-2.5-fast",
            "messages": []
        });
        let up = build_upstream(SubProvider::Grok, &body, &BTreeMap::new(), &token, None)
            .expect("build");
        assert_eq!(up.model, "grok-composer-2.5-fast");
        let parsed: serde_json::Value = serde_json::from_slice(&up.body).expect("json");
        assert_eq!(parsed["model"], "grok-composer-2.5-fast");
        assert!(parsed.get("service_tier").is_none());
    }

    #[test]
    fn incoming_wants_priority_tier_detects_fast_suffix() {
        assert!(incoming_wants_priority_tier("gpt-5.4-mini-fast"));
        assert!(incoming_wants_priority_tier("gpt-5.5-fast[1m]"));
        assert!(!incoming_wants_priority_tier("gpt-5.4-mini"));
        // Grok ids also end in -fast; the helper reports true, but only the Codex path applies it.
        assert!(incoming_wants_priority_tier("grok-composer-2.5-fast"));
    }

    fn rewrite_at(scheme: &str, host: &str, path: &str) -> UpstreamRewrite {
        UpstreamRewrite {
            scheme: scheme.to_string(),
            host: host.to_string(),
            path: path.to_string(),
            headers: vec![],
            body: vec![],
            model: "m".into(),
            provider: SubProvider::Codex,
        }
    }

    #[test]
    fn url_reproduces_the_https_form_for_the_shipped_providers() {
        // Every pre-existing provider is a public host on 443; the URL must be byte-identical to
        // the `format!("https://{host}{path}")` the call sites used before the scheme existed.
        for (host, path) in [
            (codex::HOST, codex::PATH),
            (kimi::HOST, kimi::PATH),
            (grok::HOST, grok::PATH),
            (minimax::HOST, minimax::PATH),
        ] {
            assert_eq!(
                rewrite_at("https", host, path).url(),
                format!("https://{host}{path}")
            );
        }
    }

    #[test]
    fn url_carries_scheme_and_port_for_a_local_endpoint() {
        assert_eq!(
            rewrite_at("http", "127.0.0.1:8765", "/v1/messages").url(),
            "http://127.0.0.1:8765/v1/messages"
        );
        assert_eq!(
            rewrite_at("https", "llm.internal:8443", "/anthropic/v1/messages").url(),
            "https://llm.internal:8443/anthropic/v1/messages"
        );
    }

    #[test]
    fn build_upstream_marks_the_shipped_providers_https() {
        let token = auth::TokenSet {
            access: "tok".into(),
            account_id: None,
        };
        let body = serde_json::json!({"model": "claude-sonnet-5", "messages": []});
        for provider in [
            SubProvider::Codex,
            SubProvider::Kimi,
            SubProvider::Grok,
            SubProvider::Minimax,
        ] {
            let up =
                build_upstream(provider, &body, &BTreeMap::new(), &token, None).expect("build");
            assert_eq!(
                up.scheme,
                "https",
                "{} must stay on https",
                up.provider.as_str()
            );
            assert!(up.url().starts_with("https://"));
        }
    }
}
