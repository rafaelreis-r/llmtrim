//! Generic user-configured reroute provider.
//!
//! Every other subscription backend pins its host, path, wire format, and auth as compile-time
//! constants. `custom` reads all four from `[sub.custom]`, so `/sub` can reach an endpoint the
//! user runs: a local model server, a company gateway, or any service speaking one of the two
//! formats below. llmtrim neither ships nor supervises that endpoint.
//!
//! Two wire formats:
//!
//! - [`Format::Anthropic`] — near-identity passthrough, delegating to [`crate::reroute::minimax`].
//!   `thinking` and `cache_control` survive, so prompt caching survives the reroute.
//! - [`Format::OpenAiChat`] — chat-completions translation built from the generic message builders
//!   [`crate::reroute::kimi`] already owns, with the user's model id and none of the Moonshot
//!   extensions.
//!
//! Auth is an optional static credential. Unlike every other provider, a missing credential is not
//! an error: a loopback endpoint usually wants no `Authorization` header at all.

use anyhow::{Result, bail};

use llmtrim_core::config::SubCustom;

/// The wire shape the configured endpoint speaks. Declared in config, never probed: detecting it
/// would cost a network round-trip on a path that is otherwise pure, and the format is a stable
/// property of the endpoint the user configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Anthropic `/v1/messages`, forwarded near-verbatim.
    Anthropic,
    /// OpenAI-compatible `/v1/chat/completions`.
    OpenAiChat,
}

impl Format {
    /// Accepted `sub.custom.format` values, in the order the error message lists them.
    pub const ACCEPTED: [&'static str; 2] = ["anthropic", "openai-chat"];

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "anthropic" => Some(Format::Anthropic),
            "openai-chat" | "openai_chat" | "chat-completions" => Some(Format::OpenAiChat),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Format::Anthropic => "anthropic",
            Format::OpenAiChat => "openai-chat",
        }
    }
}

/// A validated custom endpoint: everything the reroute layer needs to build one upstream request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// `http` or `https`.
    pub scheme: String,
    /// Host with optional port, e.g. `127.0.0.1:8765`.
    pub authority: String,
    /// Request path, always beginning with `/`.
    pub path: String,
    pub format: Format,
    /// Upstream model id for any tier without an explicit override.
    pub model: String,
}

/// Host text normalized for comparisons. `hyper::Uri::host()` preserves IPv6 brackets on the
/// version we use; loop/interception matchers store plain addresses.
fn normalized_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// Parse an explicit authority port and reject an opaque/non-numeric one. `hyper::Uri` accepts
/// `host:abc` as an authority but exposes no `port_u16`; sending it fails later in the connector.
fn authority_port(authority: &str) -> Result<Option<u16>> {
    let raw = if let Some(rest) = authority.strip_prefix('[') {
        let (_, suffix) = rest.split_once(']').ok_or_else(|| {
            anyhow::anyhow!("llmtrim: sub.custom.base_url has an unterminated IPv6 host")
        })?;
        suffix.strip_prefix(':')
    } else {
        authority.rsplit_once(':').map(|(_, port)| port)
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_empty() {
        bail!("llmtrim: sub.custom.base_url has an empty port");
    }
    raw.parse::<u16>()
        .map(Some)
        .map_err(|_| anyhow::anyhow!("llmtrim: sub.custom.base_url port `{raw}` is not numeric"))
}

/// Validate `[sub.custom]` into an [`Endpoint`].
///
/// `listen_port` is llmtrim's own listener and `is_intercepted` reports whether a host is one
/// llmtrim MITMs; both come from the serve layer, which is the only place that knows them. They
/// implement the loop guard: an endpoint pointing back at llmtrim would spin forever, and one on
/// an intercepted host would have llmtrim intercept its own outbound request.
///
/// Every failure names the offending config key, so a misconfiguration is reported before any turn
/// is rerouted rather than as an opaque upstream error mid-stream.
pub fn endpoint(
    raw: Option<&SubCustom>,
    listen_port: Option<u16>,
    is_intercepted: impl Fn(&str) -> bool,
) -> Result<Endpoint> {
    endpoint_inner(raw, listen_port, None, is_intercepted)
}

/// [`endpoint`] with llmtrim's full listen address rather than just its port.
///
/// A daemon bound to a non-loopback address is reachable there too, so pointing the endpoint back
/// at that exact address loops the same way `127.0.0.1` does. Under a wildcard bind (`0.0.0.0` or
/// `[::]`), every local interface on that port is llmtrim; because std has no portable interface
/// enumeration, any same-port custom endpoint is rejected conservatively.
pub fn endpoint_at(
    raw: Option<&SubCustom>,
    listen: Option<std::net::SocketAddr>,
    is_intercepted: impl Fn(&str) -> bool,
) -> Result<Endpoint> {
    endpoint_inner(raw, listen.map(|a| a.port()), listen, is_intercepted)
}

fn endpoint_inner(
    raw: Option<&SubCustom>,
    listen_port: Option<u16>,
    listen: Option<std::net::SocketAddr>,
    is_intercepted: impl Fn(&str) -> bool,
) -> Result<Endpoint> {
    let Some(raw) = raw else {
        bail!(
            "llmtrim: `sub = \"custom\"` needs a [sub.custom] table — set sub.custom.base_url, \
             sub.custom.format and sub.custom.model"
        );
    };

    let Some(base_url) = raw
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        bail!(
            "llmtrim: sub.custom.base_url is not set (for example `http://127.0.0.1:8765/v1/messages`)"
        );
    };

    // Reject userinfo before parsing or echoing the URL: it can contain a plaintext credential.
    // Credentials belong in ~/.llmtrim/custom/auth.json, and userinfo also obscures the real host
    // from the loop guard.
    if base_url
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(rest).contains('@'))
        .unwrap_or(false)
    {
        bail!(
            "llmtrim: sub.custom.base_url must not contain userinfo — store the key with \
             `llmtrim sub auth custom login`"
        );
    }

    // Parse the same URI type the hot path assigns to `parts.uri`. Manual `://` splitting accepted
    // malformed authorities such as spaces; the later URI parse then failed, leaving the original
    // Anthropic destination in place *after* custom headers/body had been applied. Fail closed here
    // instead, before a credential can be attached to the wrong request.
    let uri = base_url.parse::<hudsucker::hyper::Uri>().map_err(|e| {
        anyhow::anyhow!("llmtrim: sub.custom.base_url `{base_url}` is not a valid HTTP URI: {e}")
    })?;
    let scheme = uri.scheme_str().unwrap_or_default().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        bail!(
            "llmtrim: sub.custom.base_url scheme `{scheme}` is not supported — expected http or https"
        );
    }
    let authority = uri
        .authority()
        .ok_or_else(|| anyhow::anyhow!("llmtrim: sub.custom.base_url `{base_url}` has no host"))?;
    let authority = authority.as_str();
    // Credentials belong in ~/.llmtrim/custom/auth.json. URI userinfo would be printed in startup
    // and status output, and it also obscures the real host from the loop guard.
    if authority.contains('@') {
        bail!(
            "llmtrim: sub.custom.base_url must not contain userinfo — store the key with \
             `llmtrim sub auth custom login`"
        );
    }
    let host = uri
        .host()
        .ok_or_else(|| anyhow::anyhow!("llmtrim: sub.custom.base_url `{base_url}` has no host"))?;
    let host = normalized_host(host);
    // An omitted port still resolves to the scheme default, so the loop guard must compare against
    // that rather than treat "no port" as "cannot match llmtrim's listener".
    let scheme_default_port = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    let effective_port = authority_port(authority)?.or(scheme_default_port);
    if uri.query().is_some() {
        bail!("llmtrim: sub.custom.base_url `{base_url}` must not carry a query string");
    }
    let path = uri.path();
    let path = if path.is_empty() { "/" } else { path };

    let same_port = listen_port.is_some() && effective_port == listen_port;
    let bind_is_wildcard = listen.is_some_and(|a| a.ip().is_unspecified());
    let is_own_bind_host =
        listen.is_some_and(|a| !a.ip().is_unspecified() && host == a.ip().to_string());
    // A wildcard listener owns every local interface on this port. std has no portable interface
    // enumeration, so fail closed for *any* same-port custom endpoint under a wildcard bind. A
    // remote endpoint on that exact port must use a non-wildcard llmtrim bind or a different port.
    if same_port
        && (crate::transport::is_loopback_host(host) || is_own_bind_host || bind_is_wildcard)
    {
        bail!(
            "llmtrim: sub.custom.base_url `{base_url}` points at llmtrim's own listener — \
             the reroute would loop forever"
        );
    }
    if is_intercepted(host) {
        bail!(
            "llmtrim: sub.custom.base_url host `{host}` is a host llmtrim intercepts — \
             llmtrim would MITM its own upstream request"
        );
    }

    let Some(format) = raw
        .format
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        bail!(
            "llmtrim: sub.custom.format is not set — expected one of: {}",
            Format::ACCEPTED.join(", ")
        );
    };
    let Some(format) = Format::parse(format) else {
        bail!(
            "llmtrim: sub.custom.format `{format}` is not supported — expected one of: {}",
            Format::ACCEPTED.join(", ")
        );
    };

    let Some(model) = raw
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        bail!(
            "llmtrim: sub.custom.model is not set — llmtrim ships no model catalog for a custom \
             endpoint, so the upstream model id must be configured"
        );
    };

    Ok(Endpoint {
        scheme,
        authority: authority.to_string(),
        path: path.to_string(),
        format,
        model: model.to_string(),
    })
}

/// The endpoint the daemon validated at start-up.
///
/// Resolution needs llmtrim's own listen port and its interception set, which only the serve layer
/// knows, so serve validates once at boot and publishes the result here. Mirrors how the rest of
/// the crate reaches process-wide settings through `RuntimeConfig::get()`. The translation
/// functions below stay pure and take `format`/`model` directly, so they are testable without it.
static CONFIGURED: std::sync::RwLock<Option<Endpoint>> = std::sync::RwLock::new(None);

/// Publish the validated endpoint. Called once by the serve layer at start-up.
pub fn set_configured(endpoint: Option<Endpoint>) {
    if let Ok(mut slot) = CONFIGURED.write() {
        *slot = endpoint;
    }
}

/// The validated endpoint, or `None` when `sub = "custom"` is not active or failed validation.
pub fn configured() -> Option<Endpoint> {
    CONFIGURED.read().ok().and_then(|slot| slot.clone())
}

/// Headers to SET on the rewritten upstream request.
///
/// A blank credential means the user configured no auth, which is ordinary for a loopback
/// endpoint. In that case no `Authorization` header is emitted at all: an empty `Bearer ` is a
/// malformed credential that many servers reject outright, which would look like a llmtrim bug.
pub fn request_headers(format: Format, access_token: &str) -> Vec<(String, String)> {
    let mut headers = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("accept".to_string(), "application/json".to_string()),
        ("user-agent".to_string(), "llmtrim".to_string()),
    ];
    if format == Format::Anthropic {
        // The reroute layer strips the client's `anthropic-*` headers, so the passthrough has to
        // re-assert a version the same way the MiniMax provider does.
        headers.push((
            "anthropic-version".to_string(),
            crate::reroute::minimax::ANTHROPIC_VERSION.to_string(),
        ));
    }
    if !access_token.is_empty() {
        headers.push((
            "authorization".to_string(),
            format!("Bearer {access_token}"),
        ));
    }
    headers
}

fn validate_image_source(source: Option<&serde_json::Value>, location: &str) -> Result<()> {
    let source = source.ok_or_else(|| anyhow::anyhow!("{location}: image source is missing"))?;
    match source.get("type").and_then(serde_json::Value::as_str) {
        Some("base64")
            if source
                .get("data")
                .and_then(serde_json::Value::as_str)
                .is_some() =>
        {
            Ok(())
        }
        Some("url")
            if source
                .get("url")
                .and_then(serde_json::Value::as_str)
                .is_some() =>
        {
            Ok(())
        }
        Some(kind) => bail!("{location}: unsupported or incomplete image source `{kind}`"),
        None => bail!("{location}: image source type is missing"),
    }
}

fn validate_tool_result_content(content: Option<&serde_json::Value>, location: &str) -> Result<()> {
    match content {
        Some(serde_json::Value::String(_)) | None => Ok(()),
        Some(serde_json::Value::Array(blocks)) => {
            for (index, block) in blocks.iter().enumerate() {
                let nested = format!("{location}.content[{index}]");
                match block.get("type").and_then(serde_json::Value::as_str) {
                    Some("text")
                        if block
                            .get("text")
                            .and_then(serde_json::Value::as_str)
                            .is_some() => {}
                    Some("image") => validate_image_source(block.get("source"), &nested)?,
                    Some(kind) => {
                        bail!("{nested}: unsupported content block `{kind}` for openai-chat")
                    }
                    None => bail!("{nested}: content block type is missing"),
                }
            }
            Ok(())
        }
        Some(_) => bail!("{location}.content must be a string or block array"),
    }
}

/// Verify every Anthropic message block has a faithful chat-completions representation. The Kimi
/// translator intentionally ignores provider-specific and future block types; a generic endpoint
/// must fail closed instead of silently losing context and producing an answer to a different
/// conversation.
fn validate_openai_chat_input(anthropic: &serde_json::Value) -> Result<()> {
    let Some(messages) = anthropic
        .get("messages")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(());
    };
    for (message_index, message) in messages.iter().enumerate() {
        let role = message
            .get("role")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("messages[{message_index}].role is missing"))?;
        if !matches!(role, "user" | "assistant") {
            bail!("messages[{message_index}]: unsupported role `{role}` for openai-chat");
        }
        let Some(content) = message.get("content") else {
            bail!("messages[{message_index}].content is missing");
        };
        if content.is_string() {
            continue;
        }
        let blocks = content.as_array().ok_or_else(|| {
            anyhow::anyhow!("messages[{message_index}].content must be a string or block array")
        })?;
        for (block_index, block) in blocks.iter().enumerate() {
            let location = format!("messages[{message_index}].content[{block_index}]");
            let kind = block
                .get("type")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("{location}: content block type is missing"))?;
            match (role, kind) {
                ("user", "text")
                    if block
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .is_some() => {}
                ("user", "image") => validate_image_source(block.get("source"), &location)?,
                ("user", "tool_result") => {
                    if block
                        .get("tool_use_id")
                        .and_then(serde_json::Value::as_str)
                        .is_none()
                    {
                        bail!("{location}: tool_result.tool_use_id is missing");
                    }
                    validate_tool_result_content(block.get("content"), &location)?;
                }
                ("assistant", "text")
                    if block
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .is_some() => {}
                ("assistant", "thinking")
                    if block
                        .get("thinking")
                        .and_then(serde_json::Value::as_str)
                        .is_some() => {}
                // Encrypted/redacted thought carries no model-visible text and is intentionally
                // omitted from chat history.
                ("assistant", "redacted_thinking") => {}
                ("assistant", "tool_use") => {
                    if block
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .is_none()
                        || block
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .is_none()
                    {
                        bail!("{location}: tool_use id/name is missing");
                    }
                }
                (_, supported) if matches!(supported, "text" | "thinking") => {
                    bail!("{location}: incomplete `{supported}` content block")
                }
                _ => bail!("{location}: unsupported content block `{kind}` for openai-chat"),
            }
        }
    }
    Ok(())
}

/// Anthropic `/v1/messages` body -> the configured endpoint's request body.
pub fn build_request_body(
    format: Format,
    anthropic: &serde_json::Value,
    model: &str,
    session_id: Option<&str>,
) -> Result<serde_json::Value> {
    match format {
        // Near-identity passthrough. Identical to the MiniMax provider, which is already
        // vendor-neutral once host, path, and headers are supplied by the caller.
        Format::Anthropic => {
            crate::reroute::minimax::build_request_body(anthropic, model, session_id)
        }
        Format::OpenAiChat => {
            validate_openai_chat_input(anthropic)?;
            let mut body =
                crate::reroute::kimi::build_chat_request_body(anthropic, model, session_id)?;
            // Kimi accepts `reasoning_content` on assistant history. It is not part of generic
            // OpenAI chat-completions and strict endpoints reject it, so thoughts are omitted from
            // custom chat history after validation rather than leaked as a Moonshot extension.
            if let Some(messages) = body
                .get_mut("messages")
                .and_then(serde_json::Value::as_array_mut)
            {
                for message in messages {
                    if let Some(object) = message.as_object_mut() {
                        object.remove("reasoning_content");
                    }
                }
            }
            Ok(body)
        }
    }
}

/// Format-dispatching reducer over the two provider reducers this module reuses.
pub enum Reducer {
    Anthropic(crate::reroute::minimax::Reducer),
    OpenAiChat(crate::reroute::kimi::Reducer),
}

impl Reducer {
    pub fn new(format: Format, model: &str) -> Self {
        match format {
            Format::Anthropic => Reducer::Anthropic(crate::reroute::minimax::Reducer::new(model)),
            Format::OpenAiChat => Reducer::OpenAiChat(crate::reroute::kimi::Reducer::new(model)),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<crate::reroute::sse::ReduceEvent> {
        match self {
            Reducer::Anthropic(r) => r.push(chunk),
            Reducer::OpenAiChat(r) => r.push(chunk),
        }
    }

    pub fn finish(&mut self) -> Vec<crate::reroute::sse::ReduceEvent> {
        match self {
            Reducer::Anthropic(r) => r.finish(),
            Reducer::OpenAiChat(r) => r.finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(base_url: &str, format: &str, model: &str) -> SubCustom {
        SubCustom {
            base_url: Some(base_url.to_string()),
            format: Some(format.to_string()),
            model: Some(model.to_string()),
            label: None,
        }
    }

    fn nothing_intercepted(_: &str) -> bool {
        false
    }

    #[test]
    fn parses_a_loopback_anthropic_endpoint() {
        let cfg = raw(
            "http://127.0.0.1:8765/v1/messages",
            "anthropic",
            "local-model",
        );
        let e = endpoint(Some(&cfg), Some(43117), nothing_intercepted).expect("valid");
        assert_eq!(e.scheme, "http");
        assert_eq!(e.authority, "127.0.0.1:8765");
        assert_eq!(e.path, "/v1/messages");
        assert_eq!(e.format, Format::Anthropic);
        assert_eq!(e.model, "local-model");
    }

    #[test]
    fn parses_an_https_gateway_with_a_port() {
        let cfg = raw(
            "https://gw.internal:8443/v1/chat/completions",
            "openai-chat",
            "gw-model",
        );
        let e = endpoint(Some(&cfg), Some(43117), nothing_intercepted).expect("valid");
        assert_eq!(e.scheme, "https");
        assert_eq!(e.authority, "gw.internal:8443");
        assert_eq!(e.path, "/v1/chat/completions");
        assert_eq!(e.format, Format::OpenAiChat);
    }

    #[test]
    fn a_base_url_without_a_path_gets_root() {
        let cfg = raw("http://127.0.0.1:8765", "anthropic", "m");
        let e = endpoint(Some(&cfg), Some(43117), nothing_intercepted).expect("valid");
        assert_eq!(e.path, "/");
    }

    #[test]
    fn missing_table_names_the_keys_to_set() {
        let err = endpoint(None, Some(43117), nothing_intercepted)
            .unwrap_err()
            .to_string();
        assert!(err.contains("[sub.custom]"), "{err}");
        assert!(err.contains("sub.custom.base_url"), "{err}");
    }

    #[test]
    fn each_missing_key_is_named() {
        let cases = [
            (
                SubCustom {
                    base_url: None,
                    format: Some("anthropic".into()),
                    model: Some("m".into()),
                    label: None,
                },
                "sub.custom.base_url",
            ),
            (
                SubCustom {
                    base_url: Some("http://127.0.0.1:8765/v1/messages".into()),
                    format: None,
                    model: Some("m".into()),
                    label: None,
                },
                "sub.custom.format",
            ),
            (
                SubCustom {
                    base_url: Some("http://127.0.0.1:8765/v1/messages".into()),
                    format: Some("anthropic".into()),
                    model: None,
                    label: None,
                },
                "sub.custom.model",
            ),
        ];
        for (cfg, key) in cases {
            let err = endpoint(Some(&cfg), Some(43117), nothing_intercepted)
                .unwrap_err()
                .to_string();
            assert!(err.contains(key), "expected {key} in: {err}");
        }
    }

    #[test]
    fn a_bad_scheme_is_rejected_by_name() {
        for bad in [
            "ftp://host/v1/messages",
            "127.0.0.1:8765/v1/messages",
            "://host/x",
        ] {
            let cfg = raw(bad, "anthropic", "m");
            let err = endpoint(Some(&cfg), Some(43117), nothing_intercepted)
                .unwrap_err()
                .to_string();
            assert!(err.contains("sub.custom.base_url"), "{bad}: {err}");
        }
    }

    #[test]
    fn an_unsupported_format_lists_the_accepted_values() {
        let cfg = raw("http://127.0.0.1:8765/v1/messages", "openai-responses", "m");
        let err = endpoint(Some(&cfg), Some(43117), nothing_intercepted)
            .unwrap_err()
            .to_string();
        assert!(err.contains("sub.custom.format"), "{err}");
        assert!(err.contains("anthropic"), "{err}");
        assert!(err.contains("openai-chat"), "{err}");
    }

    #[test]
    fn an_endpoint_on_llmtrims_own_listener_is_rejected() {
        for authority in ["127.0.0.1:43117", "localhost:43117", "[::1]:43117"] {
            let cfg = raw(&format!("http://{authority}/v1/messages"), "anthropic", "m");
            let err = endpoint(Some(&cfg), Some(43117), nothing_intercepted)
                .unwrap_err()
                .to_string();
            assert!(err.contains("loop"), "{authority}: {err}");
        }
    }

    #[test]
    fn default_http_and_https_ports_still_participate_in_the_loop_guard() {
        for (url, port) in [
            ("http://127.0.0.1/v1/messages", 80),
            ("https://localhost/v1/messages", 443),
        ] {
            let cfg = raw(url, "anthropic", "m");
            let err = endpoint(Some(&cfg), Some(port), nothing_intercepted)
                .unwrap_err()
                .to_string();
            assert!(err.contains("loop"), "{url}: {err}");
        }
    }

    #[test]
    fn a_loopback_endpoint_on_another_port_is_allowed() {
        // The guard must ban the self-reference, not the ordinary local-endpoint case.
        let cfg = raw("http://127.0.0.1:8765/v1/messages", "anthropic", "m");
        assert!(endpoint(Some(&cfg), Some(43117), nothing_intercepted).is_ok());
    }

    #[test]
    fn an_endpoint_on_llmtrims_non_loopback_bind_is_rejected() {
        // A daemon bound to a LAN address is still reachable at that address: pointing the
        // endpoint back at it loops just as surely as 127.0.0.1 does.
        let cfg = raw("http://192.168.1.228:43117/v1/messages", "anthropic", "m");
        let listen: std::net::SocketAddr = "192.168.1.228:43117".parse().unwrap();
        let err = endpoint_at(Some(&cfg), Some(listen), nothing_intercepted)
            .unwrap_err()
            .to_string();
        assert!(err.contains("loop"), "{err}");
    }

    #[test]
    fn the_same_port_on_a_different_host_is_allowed() {
        // Only llmtrim's own address loops; another machine on the same port is a real endpoint.
        let cfg = raw("http://192.168.1.99:43117/v1/messages", "anthropic", "m");
        let listen: std::net::SocketAddr = "192.168.1.228:43117".parse().unwrap();
        assert!(endpoint_at(Some(&cfg), Some(listen), nothing_intercepted).is_ok());
    }

    #[test]
    fn an_intercepted_host_is_rejected() {
        let cfg = raw(
            "https://api.openai.com/v1/chat/completions",
            "openai-chat",
            "m",
        );
        let err = endpoint(Some(&cfg), Some(43117), |h| h == "api.openai.com")
            .unwrap_err()
            .to_string();
        assert!(err.contains("intercept"), "{err}");
    }

    #[test]
    fn a_query_string_is_rejected() {
        let cfg = raw("http://127.0.0.1:8765/v1/messages?key=x", "anthropic", "m");
        let err = endpoint(Some(&cfg), Some(43117), nothing_intercepted)
            .unwrap_err()
            .to_string();
        assert!(err.contains("query string"), "{err}");
    }

    #[test]
    fn malformed_authorities_fail_before_the_hot_path_can_retain_anthropic() {
        for bad in [
            "http://bad host/v1/messages",
            "http://host:abc/v1/messages",
            "http://[::1/v1/messages",
        ] {
            let cfg = raw(bad, "anthropic", "m");
            let err = endpoint(Some(&cfg), Some(43117), nothing_intercepted)
                .unwrap_err()
                .to_string();
            assert!(err.contains("sub.custom.base_url"), "{bad}: {err}");
        }
    }

    #[test]
    fn userinfo_is_rejected_instead_of_logged_or_used_to_evade_the_loop_guard() {
        let cfg = raw(
            "http://user:secret@127.0.0.1:43117/v1/messages",
            "anthropic",
            "m",
        );
        let err = endpoint(Some(&cfg), Some(43117), nothing_intercepted)
            .unwrap_err()
            .to_string();
        assert!(err.contains("userinfo"), "{err}");
        assert!(
            !err.contains("secret"),
            "credential must not appear in the error"
        );
    }

    #[test]
    fn wildcard_bind_rejects_any_same_port_endpoint() {
        let cfg = raw("http://192.168.1.99:43117/v1/messages", "anthropic", "m");
        let listen: std::net::SocketAddr = "0.0.0.0:43117".parse().unwrap();
        let err = endpoint_at(Some(&cfg), Some(listen), nothing_intercepted)
            .unwrap_err()
            .to_string();
        assert!(err.contains("loop"), "{err}");
    }

    fn sample_anthropic() -> serde_json::Value {
        serde_json::json!({
            "model": "claude-sonnet-5",
            "max_tokens": 64000,
            "system": [{"type": "text", "text": "be brief"}],
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{
                "name": "read_file",
                "description": "read a file",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
            }],
            "thinking": {"type": "enabled"},
        })
    }

    #[test]
    fn chat_body_carries_the_configured_model_not_kimis_wire_model() {
        let body =
            build_request_body(Format::OpenAiChat, &sample_anthropic(), "my-model", None).unwrap();
        assert_eq!(body["model"], "my-model");
        assert_ne!(body["model"], "kimi-for-coding");
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn chat_body_translates_system_user_and_tools() {
        let body =
            build_request_body(Format::OpenAiChat, &sample_anthropic(), "my-model", None).unwrap();
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "be brief");
        assert_eq!(messages[1]["role"], "user");
        let tools = body["tools"].as_array().expect("tools");
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "read_file");
    }

    #[test]
    fn chat_body_omits_the_moonshot_extensions() {
        // A generic endpoint may reject unknown fields, so the Kimi-only knobs must not ride along.
        let body =
            build_request_body(Format::OpenAiChat, &sample_anthropic(), "my-model", None).unwrap();
        let obj = body.as_object().expect("object");
        for moonshot_only in ["reasoning_effort", "thinking"] {
            assert!(
                !obj.contains_key(moonshot_only),
                "{moonshot_only} must not be sent to a generic endpoint"
            );
        }
    }

    #[test]
    fn chat_body_drops_kimi_reasoning_content_from_assistant_history() {
        let input = serde_json::json!({
            "messages": [{
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "private chain"},
                    {"type": "text", "text": "answer"}
                ]
            }]
        });
        let body = build_request_body(Format::OpenAiChat, &input, "m", None).unwrap();
        let assistant = &body["messages"][0];
        assert_eq!(assistant["content"], "answer");
        assert!(assistant.get("reasoning_content").is_none());
    }

    #[test]
    fn chat_body_rejects_unknown_blocks_instead_of_silently_dropping_them() {
        for (role, kind) in [
            ("user", "document"),
            ("user", "server_tool_result"),
            ("assistant", "future_assistant_block"),
        ] {
            let input = serde_json::json!({
                "messages": [{"role": role, "content": [{"type": kind}]}]
            });
            let err = build_request_body(Format::OpenAiChat, &input, "m", None)
                .unwrap_err()
                .to_string();
            assert!(err.contains(kind), "{role}/{kind}: {err}");
            assert!(err.contains("unsupported"), "{role}/{kind}: {err}");
        }
    }

    #[test]
    fn chat_body_accepts_redacted_thinking_as_an_intentional_omission() {
        let input = serde_json::json!({
            "messages": [{
                "role": "assistant",
                "content": [
                    {"type": "redacted_thinking", "data": "encrypted"},
                    {"type": "text", "text": "answer"}
                ]
            }]
        });
        let body = build_request_body(Format::OpenAiChat, &input, "m", None).unwrap();
        assert_eq!(body["messages"][0]["content"], "answer");
    }

    #[test]
    fn chat_body_keeps_the_clients_max_tokens_uncapped() {
        // Kimi clamps to its own 32k ceiling; a generic endpoint gets the client's real budget.
        let body =
            build_request_body(Format::OpenAiChat, &sample_anthropic(), "my-model", None).unwrap();
        assert_eq!(body["max_tokens"], 64000);
    }

    #[test]
    fn anthropic_body_is_the_minimax_passthrough_with_our_model() {
        let anthropic = sample_anthropic();
        let ours = build_request_body(Format::Anthropic, &anthropic, "my-model", None).unwrap();
        let theirs =
            crate::reroute::minimax::build_request_body(&anthropic, "my-model", None).unwrap();
        assert_eq!(ours, theirs);
        // Passthrough properties the format exists for.
        assert_eq!(ours["thinking"]["type"], "enabled");
        assert_eq!(ours["system"], anthropic["system"]);
    }

    #[test]
    fn headers_carry_a_bearer_only_when_a_credential_exists() {
        let with_key = request_headers(Format::Anthropic, "sk-test");
        assert!(
            with_key
                .iter()
                .any(|(k, v)| k == "authorization" && v == "Bearer sk-test")
        );
        let no_key = request_headers(Format::Anthropic, "");
        assert!(
            !no_key.iter().any(|(k, _)| k == "authorization"),
            "an empty credential must emit no authorization header at all"
        );
    }

    #[test]
    fn anthropic_headers_reassert_a_version_and_chat_headers_do_not() {
        let anthropic = request_headers(Format::Anthropic, "k");
        assert!(anthropic.iter().any(|(k, _)| k == "anthropic-version"));
        let chat = request_headers(Format::OpenAiChat, "k");
        assert!(!chat.iter().any(|(k, _)| k == "anthropic-version"));
    }

    /// End-to-end assembly through the real dispatch: a configured endpoint plus an intercepted
    /// Anthropic body must produce the exact upstream request the serve layer will send.
    ///
    /// Deliberately the only test that touches the process-wide `CONFIGURED` slot, so it cannot
    /// race the pure tests above under the default parallel test runner.
    #[test]
    fn a_configured_endpoint_assembles_a_complete_upstream_request() {
        use crate::reroute::{SubProvider, auth::TokenSet, build_upstream};

        let cfg = raw(
            "http://127.0.0.1:8765/v1/messages",
            "anthropic",
            "my-local-model",
        );
        let e = endpoint(Some(&cfg), Some(43117), nothing_intercepted).expect("valid");
        set_configured(Some(e));

        // The shape the config reader produces: every tier filled from `sub.custom.model`, with
        // the user's explicit haiku override left intact.
        let tiers: std::collections::BTreeMap<String, String> = [
            ("opus".to_string(), "my-local-model".to_string()),
            ("sonnet".to_string(), "my-local-model".to_string()),
            ("fable".to_string(), "my-local-model".to_string()),
            ("haiku".to_string(), "my-small-model".to_string()),
        ]
        .into_iter()
        .collect();
        let token = TokenSet {
            access: String::new(), // no credential configured
            account_id: None,
        };

        let up = build_upstream(
            SubProvider::Custom,
            &sample_anthropic(),
            &tiers,
            &token,
            None,
        )
        .expect("build");

        // Scheme, port, and path all survive into the URL the serve layer builds.
        assert_eq!(up.url(), "http://127.0.0.1:8765/v1/messages");
        assert_eq!(up.provider, SubProvider::Custom);
        // The body's `claude-sonnet-5` resolved through the mapping, never reaching upstream.
        assert_eq!(up.model, "my-local-model");
        let body: serde_json::Value = serde_json::from_slice(&up.body).expect("json body");
        assert_eq!(body["model"], "my-local-model");
        assert_ne!(body["model"], "claude-sonnet-5");
        assert_eq!(body["stream"], true);
        // Passthrough kept the cache-bearing fields.
        assert_eq!(body["thinking"]["type"], "enabled");
        // No credential configured: no Authorization header at all.
        assert!(!up.headers.iter().any(|(k, _)| k == "authorization"));
        assert!(up.headers.iter().any(|(k, _)| k == "anthropic-version"));

        // A Haiku turn takes the tier override rather than the sole model.
        let mut haiku_body = sample_anthropic();
        haiku_body["model"] = serde_json::Value::String("claude-haiku-4-5".into());
        let up =
            build_upstream(SubProvider::Custom, &haiku_body, &tiers, &token, None).expect("build");
        assert_eq!(up.model, "my-small-model");

        set_configured(None);
        // With no endpoint configured, the dispatch refuses rather than guessing a destination.
        assert!(
            build_upstream(
                SubProvider::Custom,
                &sample_anthropic(),
                &tiers,
                &token,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn format_round_trips_and_rejects_unknown() {
        assert_eq!(Format::parse("anthropic"), Some(Format::Anthropic));
        assert_eq!(Format::parse("  OpenAI-Chat "), Some(Format::OpenAiChat));
        assert_eq!(Format::parse("openai-responses"), None);
        assert_eq!(Format::Anthropic.as_str(), "anthropic");
        assert_eq!(Format::OpenAiChat.as_str(), "openai-chat");
    }
}
