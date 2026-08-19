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

/// Host portion of an authority, dropping any port. IPv6 literals keep their brackets stripped so
/// the result compares against a plain host list.
fn host_of(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    authority.split(':').next().unwrap_or(authority)
}

/// Port portion of an authority, when one was given.
fn port_of(authority: &str) -> Option<u16> {
    let after_host = if authority.starts_with('[') {
        authority.split(']').nth(1)?
    } else {
        authority
    };
    after_host.rsplit_once(':')?.1.parse().ok()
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
/// at that exact address loops the same way `127.0.0.1` does. Known gap: with a wildcard bind
/// (`0.0.0.0`) every local interface on that port is really llmtrim, and enumerating interfaces to
/// catch them is more machinery than the case warrants — such an endpoint fails fast on the first
/// turn instead of being caught here.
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

    let Some((scheme, rest)) = base_url.split_once("://") else {
        bail!(
            "llmtrim: sub.custom.base_url `{base_url}` has no scheme — expected http:// or https://"
        );
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        bail!(
            "llmtrim: sub.custom.base_url scheme `{scheme}` is not supported — expected http or https"
        );
    }

    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        bail!("llmtrim: sub.custom.base_url `{base_url}` has no host");
    }
    // A query string or fragment on an endpoint URL is almost always a paste error, and carrying
    // one would silently alter every rerouted request.
    if path.contains('?') || path.contains('#') {
        bail!(
            "llmtrim: sub.custom.base_url `{base_url}` must not carry a query string or fragment"
        );
    }

    let host = host_of(authority);
    let same_port = listen_port.is_some() && port_of(authority) == listen_port;
    let is_own_bind_host = listen.is_some_and(|a| {
        let ip = a.ip();
        !ip.is_unspecified() && host == ip.to_string()
    });
    if same_port && (crate::transport::is_loopback_host(host) || is_own_bind_host) {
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
            crate::reroute::kimi::build_chat_request_body(anthropic, model, session_id)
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
                },
                "sub.custom.base_url",
            ),
            (
                SubCustom {
                    base_url: Some("http://127.0.0.1:8765/v1/messages".into()),
                    format: None,
                    model: Some("m".into()),
                },
                "sub.custom.format",
            ),
            (
                SubCustom {
                    base_url: Some("http://127.0.0.1:8765/v1/messages".into()),
                    format: Some("anthropic".into()),
                    model: None,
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
    fn authority_parsing_handles_ports_and_ipv6() {
        assert_eq!(host_of("127.0.0.1:8765"), "127.0.0.1");
        assert_eq!(host_of("gw.internal"), "gw.internal");
        assert_eq!(host_of("[::1]:8765"), "::1");
        assert_eq!(port_of("127.0.0.1:8765"), Some(8765));
        assert_eq!(port_of("gw.internal"), None);
        assert_eq!(port_of("[::1]:8765"), Some(8765));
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
