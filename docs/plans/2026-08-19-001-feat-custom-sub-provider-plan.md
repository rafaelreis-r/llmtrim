---
artifact_contract: ce-unified-plan/v1
artifact_readiness: implementation-ready
execution: code
title: "feat: generic `SubProvider::Custom` for user-configured reroute endpoints"
date: 2026-08-19
type: feat
depth: deep
product_contract_source: ce-plan-bootstrap
branch_base: feat/minimax-sub
---

# feat: generic `SubProvider::Custom` for user-configured reroute endpoints

**Target repo:** `llmtrim` (fork `rafaelreis-r/llmtrim`, upstream `fkiene/llmtrim`). All paths below are relative to that checkout.

**Base branch:** `feat/minimax-sub`, two commits ahead of `main`, no open PR. The MiniMax reroute lands the closest prior art and touches the same files; branching from `main` would only create conflicts.

---

## Summary

`llmtrim sub` reroutes intercepted Anthropic traffic to one of four hardcoded subscription backends. Each backend pins its own host, path, wire format and auth as compile-time constants. There is no way to point the reroute at an endpoint the user runs.

This plan adds a fifth variant, `SubProvider::Custom`, whose endpoint, wire format and credential come from config. It serves any Anthropic-compatible or OpenAI-chat-compatible HTTP endpoint: a local model server, a company gateway, or a local wrapper the user runs in front of a subscription they already pay for.

The load-bearing change is smaller than it looks. Four call sites build the upstream URL as `format!("https://{host}{path}")`, so today the reroute can only reach a public host on port 443 over TLS. Teaching `UpstreamRewrite` to carry a scheme and an authority is what makes a `http://127.0.0.1:8765` endpoint reachable at all; everything else is wiring that mirrors the MiniMax commit.

---

## Problem Frame

`SubProvider` (`crates/llmtrim-cli/src/reroute/mod.rs:273`) is a closed set of four:

```rust
pub enum SubProvider { Codex, Kimi, Grok, Minimax }
```

`SubProvider::parse()` returns `None` for anything else, and the serve layer logs the unknown value once rather than rerouting. Each provider module owns two constants:

| Provider | `HOST` / `PATH` | Wire format | Auth |
|---|---|---|---|
| Codex | `chatgpt.com` `/backend-api/codex/responses` | OpenAI Responses | PKCE OAuth, `auth.openai.com` |
| Grok | `cli-chat-proxy.grok.com` `/v1/responses` | OpenAI Responses | OIDC, `auth.x.ai` |
| Kimi | `api.kimi.com` `/coding/v1/chat/completions` | OpenAI chat-completions | device flow, `auth.kimi.com` |
| MiniMax | `api.minimax.io` `/anthropic/v1/messages` | Anthropic-native passthrough | static key |

A grep of `crates/llmtrim-cli/src/reroute/*.rs` for `base_url`, `endpoint`, `_HOST`, `_URL` and `LLMTRIM_*` finds no endpoint override anywhere on the sub path. The only env knobs are `LLMTRIM_CODEX_USAGE_URL` (quota polling) and `LLMTRIM_MINIMAX_KEY` (a credential, not an endpoint).

So a user who runs a compatible endpoint locally has no way to reach it through `/sub`, even though the translation, SSE reduction, tier mapping, status line and ledger accounting are all already built and provider-agnostic in shape.

### Who this serves

An operator running a local or self-hosted inference endpoint, or a gateway that speaks one of the two formats. The immediate driver is reaching a Cursor subscription through a locally-run wrapper, but nothing in the design is Cursor-specific. See KTD1 and KTD2.

---

## Requirements

- **R1.** `sub = "custom"` routes intercepted Anthropic `/v1/messages` traffic to an endpoint declared in config, alongside the existing four providers.
- **R2.** The endpoint may be `http` or `https`, on any port, including loopback addresses. Today's implicit `https://<host>:443` is the only reachable shape.
- **R3.** The wire format is declared in config, not probed: `anthropic` (near-identity passthrough) and `openai-chat` (chat-completions translation).
- **R4.** Auth is a static credential from a stored file or env var, sent as a bearer token, plus a no-auth mode, since a loopback endpoint often needs none.
- **R5.** The upstream model id comes from the user's config. A Claude tier id must never reach a custom endpoint as a model name.
- **R6.** Enabling Custom does not widen the MITM interception set or the name-constrained CA. Traffic to the custom endpoint is llmtrim's own outbound request, not intercepted traffic.
- **R7.** Custom appears wherever the other four do: `sub on|off|setup|map|unmap|models|status|auth`, the window `/sub` command, the mapping-editor TUI, the breakdown sub-panel, the status line, routed agents, and the ledger dashboard label.
- **R8.** Incomplete or malformed Custom config fails with a message naming the missing key, at config-read time, never as an opaque upstream error mid-turn.
- **R9.** README and CHANGELOG document Custom the way commit `cea4f2d` / `1ddbb13` documented MiniMax.
- **R10.** A `base_url` pointing back at llmtrim itself, or at a host llmtrim intercepts, is rejected at config-read time rather than served into a loop.

---

## Key Technical Decisions

**KTD1. Generic configurable provider, not a vendor-specific `SubProvider::Cursor`.** *(session-settled: user-approved — chosen over a Cursor-specific provider speaking Cursor's private client gateway: that endpoint is undocumented and reaching it means reverse-engineering a private protocol, which Cursor states violates their Use Restrictions.)* Governs R1, R3.

**KTD2. llmtrim never bundles, spawns, or supervises any wrapper process.** *(session-settled: user-approved — chosen over llmtrim shelling out to a vendor CLI: a plain endpoint knob serves every compatible backend at the same cost and keeps llmtrim out of any vendor's client-side terms.)* The Custom provider only issues HTTP requests to an endpoint the user configures and runs. Governs R1, R6.

**KTD3. `UpstreamRewrite` carries a scheme and an authority, not a bare host.** The struct today exposes `host: String` and `path: String`, and four call sites in `crates/llmtrim-cli/src/serve.rs` (lines ~2733, ~2744, ~2756, ~3763) rebuild `https://{host}{path}`. Add a `scheme` field defaulting to `https` and let `host` carry `host:port`. This is the minimum change that makes R2 true, and it is invisible to the four existing providers.

Alternative rejected: keeping a single `base_url: String` on the struct. It reads cleaner but rewrites more of the existing call sites for no behavioral gain, and `RerouteReplay` / `CompactAttempt` would still need the split for header handling.

**KTD4. Two wire formats now; OpenAI Responses deferred.** `anthropic` and `openai-chat` cover the compatible endpoints that exist in practice. Responses is a vendor-shaped API that self-hosted servers do not expose, and both existing Responses implementations (`codex.rs`, `grok.rs`) are heavy with vendor specifics. Deferring it costs nothing and removes the largest translation surface from this change. Governs R3.

**KTD5. Reuse by promotion, not duplication.** For `anthropic`, `custom.rs` delegates to `minimax::build_request_body` and `minimax::Reducer`. The MiniMax passthrough is already vendor-neutral once host, path and headers are parameterized. For `openai-chat`, promote `kimi.rs`'s private helpers (`build_system`, `build_assistant`, `build_user`, `build_tools`) to `pub(crate)` and call them from `custom.rs`, which supplies the real model id instead of Kimi's hardcoded `WIRE_MODEL` and omits the Moonshot extensions. `kimi::Reducer` parses ordinary `chat.completion.chunk` frames and is expected to be reusable as-is.

**KTD6. Static credential, mirroring MiniMax, plus a no-auth mode.** Stored at `~/.llmtrim/custom/auth.json`, seeded by `llmtrim sub auth custom login` or `LLMTRIM_CUSTOM_KEY`, sent as `Authorization: Bearer <key>`. When no credential is configured, send no `Authorization` header at all rather than an empty bearer, because a loopback endpoint typically rejects a malformed one. Governs R4.

**KTD7. The upstream model is required config; there is no built-in preset.** Kimi and MiniMax collapse every tier onto one known wire model. Custom has no catalog llmtrim can ship, so `[sub.custom] model = "..."` is mandatory and `[sub.custom.tiers]` optionally overrides per tier. `resolve_model` for Custom returns the tier override, else the configured sole model. It never falls through to the incoming Claude id. Governs R5, R8.

**KTD8. Loopback bypasses the configured upstream proxy.** `upstream_proxy` (`LLMTRIM_UPSTREAM_PROXY`) exists for corporate egress. Sending a request for `127.0.0.1` through a corporate proxy fails, and on the hot path it risks pointing llmtrim back at itself. Requests whose host is a loopback address skip the proxy. Governs R2.

**KTD9. The sole model reaches resolution through `sub_tiers`.** `resolve_model(provider, incoming, overrides)` and `models_for(provider)` are pure functions with no access to `RuntimeConfig`, so the configured sole model cannot simply be read where it is needed. The config reader fills every unset tier in `sub_tiers` with it at read time. That leaves `resolve_model` untouched in signature and behavior; only `models_for` gains the map as a second parameter, since the mapping editor must list models without going through resolution. Three production callers change (`reroute/tui.rs:56`, `breakdown/sub_panel.rs:221`, `main.rs:1393`) plus the catalog tests.

Alternative rejected: threading a config parameter through `resolve_model` too. It is called on every rerouted turn from several sites and gains nothing the pre-filled map does not already give. Governs R5, R7.

**KTD10. A self-referential or intercepted `base_url` is a config error.** llmtrim is a proxy; a `base_url` pointing at its own listener loops forever, and one pointing at a host in the interception set means llmtrim MITMs its own outbound request. Both are rejected when the config is read, with the offending value named. Governs R10.

**KTD11. No TLS-verification escape hatch in this change.** An `https` custom endpoint must present a certificate the system already trusts. Accepting self-signed certs is a real need for some self-hosted setups but it is a separate security decision with its own blast radius; it goes to Open Questions, not into this change.

---

## High-Level Technical Design

### Where a rerouted request goes today, and what changes

```mermaid
flowchart LR
    CC[Claude Code] -->|"HTTPS_PROXY<br/>api.anthropic.com"| MITM[llmtrim serve<br/>MITM]
    MITM --> BU["build_upstream(provider, body, token)"]
    BU --> UR["UpstreamRewrite<br/>host · path · headers · body · model"]
    UR --> URL{"format!<br/>https://host+path"}
    URL --> P1[chatgpt.com]
    URL --> P2[api.kimi.com]
    URL --> P3[cli-chat-proxy.grok.com]
    URL --> P4[api.minimax.io]
    URL -.->|blocked today:<br/>scheme and port<br/>are not expressible| P5["http://127.0.0.1:8765<br/>user endpoint"]

    style P5 stroke-dasharray: 5 5
    style URL fill:#fde,stroke:#a44
```

The dashed edge is the whole problem. `UpstreamRewrite` can name a host but not a scheme or a port, so the four `format!("https://{host}{path}")` call sites can only ever produce a TLS request to port 443.

### Format selection

```mermaid
flowchart TD
    A["[sub.custom] format"] --> B{format}
    B -->|anthropic| C["custom::anthropic path<br/>delegates to minimax::build_request_body<br/>+ minimax::Reducer"]
    B -->|openai-chat| D["custom::chat path<br/>kimi helpers promoted to pub(crate)<br/>+ kimi::Reducer"]
    C --> E[UpstreamRewrite]
    D --> E
    E --> F["scheme://authority + path"]
```

`anthropic` preserves `thinking` and `cache_control`, so prompt caching survives, the same property that makes the MiniMax passthrough worth having. `openai-chat` does not; that is inherent to the format, not to this implementation.

### Config shape

```toml
sub = "custom"

[sub.custom]
base_url = "http://127.0.0.1:8765/v1/messages"   # scheme + authority + path
format   = "anthropic"                            # or "openai-chat"
model    = "some-model-id"                        # required (KTD7)

[sub.custom.tiers]                                # optional per-tier override
opus   = "big-model"
haiku  = "small-model"
```

`base_url` is one field the user can paste from their endpoint's docs; the code splits it into scheme, authority and path. A malformed value fails at read time with the key named (R8).

---

## Implementation Units

### U1. Carry scheme and authority through `UpstreamRewrite`

**Goal:** make a non-443, non-TLS upstream expressible, with no behavior change for the four existing providers.

**Requirements:** R2

**Dependencies:** none. This is the enabling unit.

**Files:**
- `crates/llmtrim-cli/src/reroute/mod.rs` (the `UpstreamRewrite` struct and `build_upstream_with_model`)
- `crates/llmtrim-cli/src/serve.rs` (the four URL construction sites, ~2733, ~2744, ~2756, ~3763)
- `crates/llmtrim-cli/src/transport.rs` (loopback proxy bypass, per KTD8)

**Approach:**
1. Add `scheme: String` to `UpstreamRewrite`, and let `host` carry an authority (`host` or `host:port`). Every existing provider arm sets `scheme` to `https`.
2. Replace each `format!("https://{}{}", rewrite.host, rewrite.path)` with the scheme-carrying form. All four sites, including `RerouteReplay.url` and `CompactAttempt.url`. A replay or compact retry that silently reverts to `https` would be a heisenbug on the fallback path only.
3. In `forward_post`, skip the configured proxy when the target authority is a loopback address (KTD8).

**Patterns to follow:** the existing `parts.uri = uri` retarget in `serve.rs`. Keep the same "parse, and only assign on success" shape so a malformed authority degrades rather than panics.

**Test scenarios:**
- An `UpstreamRewrite` with scheme `https` and a bare host produces exactly the URL the current code produces, for each of the four existing providers.
- Scheme `http` with authority `127.0.0.1:8765` and path `/v1/messages` produces `http://127.0.0.1:8765/v1/messages`.
- A rewrite carrying a port survives into `RerouteReplay.url` and `CompactAttempt.url`, not only the hot-path URI.
- `forward_post` against a loopback authority ignores a configured `upstream_proxy`; against a public host it still uses it.
- A malformed authority leaves the request URI untouched rather than panicking.

**Verification:** existing reroute tests pass unchanged; the new URL-construction tests cover both schemes.

---

### U2. `SubProvider::Custom` and its config surface

**Goal:** the variant exists, parses, and reads its endpoint/format/model from config.

**Requirements:** R1, R3, R5, R8, R10

**Dependencies:** U1

**Files:**
- `crates/llmtrim-cli/src/reroute/mod.rs` (`SubProvider`, `parse`, `as_str`)
- `crates/llmtrim-core/src/config.rs` (`RuntimeConfig` fields, the `[sub.custom]` reader, the known-keys list at ~529)

**Approach:**
1. Add the `Custom` variant; `parse` accepts `custom`. Deliberately no short alias, because `mm`-style aliases invite collision with a future real provider name.
2. Add `RuntimeConfig` fields for the parsed endpoint (scheme, authority, path), format, and sole model. Follow the existing `sub_tiers` doc-comment style, which states the config key and whether an env form exists.
3. Parse and validate `base_url` at read time: require a scheme of `http` or `https`, a non-empty authority, and a path. Reject with a message naming `sub.custom.base_url`.
4. Validate `format` against the two accepted values, naming `sub.custom.format` on failure.
5. `model` missing is an error naming `sub.custom.model` (KTD7).
6. Reject a self-referential or intercepted `base_url` (KTD10): the authority must not be llmtrim's own listener, and its host must not be one llmtrim intercepts. Reuse the host-matching helpers `serve.rs` already owns rather than writing a second matcher.
7. Fill every unset tier in `sub_tiers` with the configured sole model at read time (KTD9), so resolution downstream stays pure.

**Patterns to follow:** `write_sub_mapping` / `enable_sub` in `crates/llmtrim-core/src/config.rs` already treat `[sub.<provider>]` as a per-provider table with sibling keys beyond `tiers` (Codex has `effort`). Custom adds siblings the same way; the comment-preserving `edit_sub_table_at` path must keep working.

**Test scenarios:**
- `SubProvider::parse("custom")` is `Some(Custom)`; `as_str` round-trips to `"custom"`.
- `parse` still returns `None` for an unknown value. An unknown provider must never silently become Custom.
- A well-formed `[sub.custom]` table parses into the expected scheme, authority, path, format and model.
- `base_url` without a scheme, with an unsupported scheme (`ftp://`), or with an empty authority each fail with the key named.
- `format = "openai-responses"` fails with the key named and the accepted values listed.
- Missing `model` fails with `sub.custom.model` named.
- A `base_url` whose authority is llmtrim's own listener is rejected, naming the value.
- A `base_url` whose host is in the interception set is rejected, naming the value.
- A loopback `base_url` on a port llmtrim does not listen on is accepted, so the guard does not ban the ordinary local-endpoint case.
- After a read with only `model` set, every tier in `sub_tiers` resolves to that model.
- A tier explicitly set in `[sub.custom.tiers]` survives the fill and is not overwritten by the sole model.
- Editing `[sub.custom]` through the existing config editors preserves user comments and sibling keys.

**Verification:** config round-trip tests pass; a malformed table produces a message that names the offending key.

---

### U3. Static credential with a no-auth mode

**Goal:** a stored key, an env override, and a working credential-free path.

**Requirements:** R4

**Dependencies:** U2

**Files:**
- `crates/llmtrim-cli/src/reroute/auth.rs`

**Approach:** mirror the MiniMax block end to end: `CustomStored`, `CUSTOM_LOCK`, `custom_dir`/`custom_auth_path`, `read_custom`/`write_custom`, `custom_login`/`custom_status`/`custom_logout`, and the `get_token` and `auth_status_json` arms. Two departures: `LLMTRIM_CUSTOM_KEY` is the env seed, and a missing credential is **not** an error for Custom. `get_token` returns an empty access token, and U4 omits the `Authorization` header entirely when it is empty (KTD6).

**Patterns to follow:** `minimax_login` at `crates/llmtrim-cli/src/reroute/auth.rs:949`, including the no-echo terminal read and the "stored at `<path>`" confirmation.

**Test scenarios:**
- A key written by `custom_login` round-trips through `read_custom`.
- `LLMTRIM_CUSTOM_KEY` seeds the store without terminal interaction.
- With no stored credential and no env var, `get_token(Custom)` succeeds with an empty access token instead of erroring, unlike every other provider.
- `custom_logout` removes the file; a second logout is not an error.
- `auth_status_json` reports Custom as configured/unconfigured without leaking the key.

**Verification:** auth tests pass; no test or log output contains a credential value.

---

### U4. `reroute/custom.rs`: Anthropic passthrough format

**Goal:** `format = "anthropic"` reaches the endpoint with prompt caching intact.

**Requirements:** R1, R3, R4

**Dependencies:** U1, U2, U3

**Files:**
- `crates/llmtrim-cli/src/reroute/custom.rs` (new)
- `crates/llmtrim-cli/src/reroute/mod.rs` (module declaration, `build_upstream_with_model` arm, `StreamReducer` variant)

**Approach:**
1. `build_request_body` delegates to `minimax::build_request_body`: retarget model, force `stream: true`, preserve `thinking` and `cache_control`.
2. `request_headers` sets `content-type`, `accept`, `anthropic-version` and `user-agent`, and adds `authorization` **only** when the token is non-empty.
3. The `mod.rs` dispatch arm sources scheme, authority and path from config rather than module constants. That is the one structural difference from every other arm.
4. `StreamReducer::Custom` wraps `minimax::Reducer`, and `take_codex_output_items` returns empty for it, like the other non-Codex arms.

**Patterns to follow:** `crates/llmtrim-cli/src/reroute/minimax.rs` in full. This unit is that file's interface with a configurable destination.

**Test scenarios:**
- A body built for Custom/anthropic is byte-identical to the MiniMax passthrough body for the same input, except the model id.
- `cache_control` breakpoints and a `thinking` block survive into the built body.
- Headers include `authorization: Bearer <key>` when a credential exists.
- Headers contain **no** `authorization` key at all when the credential is empty.
- A MiniMax-shaped Anthropic SSE fixture reduces through `StreamReducer::Custom` to the same events as through `StreamReducer::Minimax`.
- A stream that ends without `message_stop` still emits a terminal `Finish` (truncation).

**Verification:** fixture-based reducer tests pass, matching the MiniMax test style in `crates/llmtrim-cli/src/reroute/minimax.rs` (tests begin at line 304).

---

### U5. `reroute/custom.rs`: OpenAI chat-completions format

**Goal:** `format = "openai-chat"` translates to and from chat-completions with the user's model id.

**Requirements:** R1, R3, R5

**Dependencies:** U4

**Files:**
- `crates/llmtrim-cli/src/reroute/kimi.rs` (promote the private builders to `pub(crate)`)
- `crates/llmtrim-cli/src/reroute/custom.rs`

**Approach:**
1. Promote `build_system`, `build_assistant`, `build_user` and `build_tools` in `kimi.rs` to `pub(crate)`, with no behavior change. If any turns out to be entangled with a Moonshot specific, copy that one into `custom.rs` deliberately and say so in a comment rather than parameterizing Kimi's path. This is the one place the plan accepts duplication over a shared abstraction.
2. `custom.rs` assembles the chat body from those helpers using the **resolved** model (Kimi's builder ignores its `model` argument and hardcodes `WIRE_MODEL`; Custom must not).
3. Omit the Moonshot extensions (`reasoning_content`, `thinking`, `reasoning_effort`), because a generic endpoint may reject unknown fields.
4. Reduce responses with `kimi::Reducer`. If it proves to carry a Moonshot-specific assumption, that is an execution-time finding: record it and extract the generic core rather than forking the reducer wholesale.

**Execution note:** this is the unit most likely to surface a wrong assumption about how generic `kimi.rs` really is. Write the body-shape test against a plain chat-completions expectation first, then make the promotion satisfy it.

**Test scenarios:**
- The built body carries the configured model id, not Kimi's `WIRE_MODEL`.
- System, user, assistant and tool-call messages translate to the standard chat-completions shapes.
- Anthropic `tools` become chat-completions `tools`.
- No Moonshot extension field appears in the built body.
- A `chat.completion.chunk` SSE fixture reduces to the expected `ReduceEvent` sequence, including tool calls.
- A stream carrying `usage` in its final chunk surfaces token counts on `Finish`.
- Kimi's own tests still pass unchanged after the visibility promotion.

**Verification:** the full `kimi` test module passes untouched; new chat-format tests pass.

---

### U6. Model resolution, catalog, and route markers

**Goal:** a Claude tier id never reaches a custom endpoint, and routed agents can name Custom.

**Requirements:** R5, R7, R8

**Dependencies:** U2

**Files:**
- `crates/llmtrim-cli/src/reroute/mod.rs` (`resolve_model`, `model_ok_for`)
- `crates/llmtrim-cli/src/reroute/route.rs` (`resolve_explicit_model`, the marker provider error text)
- `crates/llmtrim-cli/src/reroute/catalog.rs` (`models_for`)
- `crates/llmtrim-cli/src/reroute/tui.rs`, `crates/llmtrim-cli/src/breakdown/sub_panel.rs`, `crates/llmtrim-cli/src/main.rs` (the three `models_for` call sites, signature-only)

**Approach:**
1. `resolve_model` for Custom: exact-id override, then tier override. Both come from the `sub_tiers` map, which U2 already filled with the sole model for every unset tier (KTD9), so this arm needs no config access and no signature change. Never the incoming Claude id.
2. `model_ok_for(Custom, _)` accepts any non-empty string. llmtrim cannot know a private endpoint's id space, and a false rejection would strand a valid config.
3. `resolve_explicit_model` for Custom passes the value through unchanged; the curated-alias tables of the other providers have no analogue here.
4. `models_for` takes the tier map as a second parameter (KTD9) and, for Custom, returns the distinct model ids it holds, priced only when `pricing.json` happens to know one. `entry_for` already returns all-`None` on a miss, so an unknown id shows blank rather than failing. Update the three production callers and the catalog tests; the other four providers ignore the new parameter.
5. Update the route-marker error string, which currently enumerates `codex, kimi, grok, or minimax`.

**Test scenarios:**
- With only a sole model configured, every tier resolves to it.
- A tier override wins over the sole model for that tier; other tiers keep the sole model.
- An exact-id override wins over both.
- An incoming `claude-opus-4-8` never appears as a resolved Custom model under any config.
- `models_for(Custom, &tiers)` returns the configured id with blank pricing when `pricing.json` does not know it.
- `models_for` for the four existing providers returns exactly what it returned before the signature change, for any tier map.
- A `<!-- llmtrim-route-v1:custom -->` marker parses; a malformed marker still errors with the four-provider guidance updated to five.

**Verification:** resolution tests cover the three-level precedence; no test produces a Claude id as an upstream model.

---

### U7. CLI surface

**Goal:** every `sub` subcommand accepts `custom`, and failure messages guide rather than confuse.

**Requirements:** R7, R8

**Dependencies:** U2, U3, U6

**Files:**
- `crates/llmtrim-cli/src/main.rs`

**Approach:** extend the `sub` command family (`on`, `off`, `setup`, `map`, `unmap`, `models`, `status`, `auth`) and update every `codex|kimi|grok|minimax` literal in help text, doc comments and error strings (the grep finds them at lines 54, 476, 478, 487, 531, 543, 553, 567, 816, 825, 948, 963, 996, 1211). `sub auth custom device` errors the way MiniMax does, pointing at `login`. `sub status` prints the endpoint and format alongside the model mapping; the Custom arm at the `Kimi | Minimax` collapse site (~1268) and the tier-print site (~1524) both need Custom arms.

**Test scenarios:**
- `sub on custom` with valid config activates the reroute and persists it.
- `sub on custom` with missing `base_url` fails naming the key, and does **not** persist a half-active state.
- `sub auth custom device` errors pointing at `login`.
- `sub status` shows endpoint, format and resolved model for Custom, and does not print the credential.
- `sub map custom opus <id>` writes `[sub.custom.tiers]`; `unmap` removes the entry.
- No user-facing string still enumerates only four providers.

**Verification:** `llmtrim sub --help` and each subcommand's help name Custom; a config-error path exits non-zero with the key named.

---

### U8. Display surfaces

**Goal:** Custom is visible everywhere the other four are.

**Requirements:** R7

**Dependencies:** U6

**Files:**
- `crates/llmtrim-cli/src/reroute/tui.rs` (~64, ~115)
- `crates/llmtrim-cli/src/breakdown/sub_panel.rs` (`RoutingPreset`, its label/slug/provider maps, the auth row at ~515, the tier map at ~712)
- `crates/llmtrim-cli/src/breakdown/app.rs` (~380 auth hint)
- `crates/llmtrim-cli/src/statusline.rs` (~582 provider parse, ~594 model label)
- `crates/llmtrim-cli/src/window_sub.rs` (~69 validity check, ~319 error text, ~405 argument hint, and its test at ~1077)
- `crates/llmtrim-cli/src/route_agents.rs` (the agent entry, mirroring `llmtrim-minimax`)
- `crates/llmtrim-ledger/src/dashboard.rs` (~373 display label)

**Approach:** add a `RoutingPreset::AlwaysCustom` and follow the `AlwaysMinimax` arms through every match. The TUI's single-model collapse (`matches!(provider, Kimi | Minimax)`) applies to Custom only when no tier overrides exist. With overrides it behaves like a multi-model provider, which is the one place Custom is not simply a fifth MiniMax.

**Test scenarios:**
- `RoutingPreset` round-trips Custom through label, slug and provider mapping.
- The status line renders a Custom-routed turn with the configured model.
- `window_sub` accepts `custom` and its argument hint lists five providers, with the existing hint test updated.
- A routed `llmtrim-custom` agent is generated as a single-provider agent (no per-model variants) when only a sole model is configured.
- The dashboard shows a readable label for Custom rather than a raw slug.

**Verification:** every match over `SubProvider` and `RoutingPreset` compiles without a catch-all that would hide a future variant.

---

### U9. Documentation

**Goal:** README and CHANGELOG carry Custom at MiniMax parity.

**Requirements:** R9

**Dependencies:** U7, U8

**Files:** `README.md`, `CHANGELOG.md`

**Approach:** follow commits `cea4f2d` and `1ddbb13`. In the README that means the `/sub` intro blurb, the command table, the reroute walkthrough, the auth/enable examples, the window `/sub` hint, and the credential-injection note, plus a short config block showing `[sub.custom]`. Add an `### Added` entry under `[Unreleased]` naming the two formats, the config keys, and the no-auth mode.

State plainly in the README that Custom talks only to an endpoint the user runs or is entitled to use, and that llmtrim ships no wrapper (KTD2). The existing module-level terms-of-service note in `crates/llmtrim-cli/src/reroute/mod.rs` sets the tone.

**Test expectation:** none. Documentation only. Verified by reading the rendered README section against the MiniMax one.

**Verification:** no `codex|kimi|grok|minimax` enumeration survives in the README's `/sub` sections.

---

## Scope Boundaries

**In scope:** the nine units above.

### Deferred to Follow-Up Work

- **OpenAI Responses format for Custom** (KTD4). Additive: a third `format` value.
- **Self-signed / custom-CA TLS for an `https` custom endpoint** (KTD11). Needs its own security decision.
- **Custom in the `sub mode fallback` chain.** The chain validation in `crates/llmtrim-cli/src/serve.rs` (~5423) enumerates providers; Custom joining the ordered fallback is a separate behavioral question about what "fallback to a private endpoint" should mean.
- **More than one custom endpoint at a time.** The config shape (`[sub.custom]`, singular) is deliberately one endpoint. Multiple named endpoints would want `[sub.custom.<name>]` and a selection knob.
- **Upstreaming to `fkiene/llmtrim`.** See Open Questions.

### Non-goals

- Any vendor-specific client protocol, gateway reverse-engineering, or bundled wrapper process (KTD1, KTD2).
- Changing how the four existing providers build requests, beyond the mechanical `scheme` addition in U1.
- Widening the MITM interception set or the name-constrained CA (R6).

---

## Assumptions

Recorded because this plan was produced in a hands-off pipeline run, without a confirmation round.

1. **Branch base is `feat/minimax-sub`.** Stated in the invocation and consistent with the repo state (two commits ahead of `main`, no open PR).
2. **`kimi::Reducer` is generic enough to reuse for `openai-chat`.** Read from its module docs and body shape, not proven by running it against a non-Kimi endpoint. U5 carries the execution note; if false, the fix is extracting the generic core, not forking.
3. **`hudsucker` forwards a rewritten `http://` URI in plaintext on the hot path.** The fallback path is safe, since `forward_post` uses `ureq`, which handles both schemes. The hot path is the assumption U1's tests must actually exercise.
4. **A user pointing Custom at a subscription-backed endpoint owns compliance with that vendor's terms.** llmtrim documents the boundary (U9) and ships nothing vendor-specific.
5. **Prompt caching is not expected to survive `openai-chat`.** That is a property of chat-completions, not a defect to fix here.

---

## Open Questions

- **Upstream contribution.** A generic endpoint knob is plausibly welcome in `fkiene/llmtrim`, and shipping it upstream avoids carrying a fifth-provider fork through every rebase. Deciding this needs a maintainer signal, not a planning decision. Fork-only is the default until then.
- **Should `sub models custom` reach the endpoint's `/v1/models`?** It would make the mapping editor useful for endpoints that expose a catalog. It also means a network call from a previously offline, pure code path. Out of scope here; worth asking once the static path works.

---

## Risks & Dependencies

| Risk | Signal it happened | Response |
|---|---|---|
| The hot path cannot forward a plaintext `http://` URI (Assumption 3) | U1's loopback test fails against a live local endpoint | Route Custom's loopback traffic through the `forward_post` path used by the fallback chain, which already handles both schemes |
| `kimi.rs` helpers are entangled with Moonshot specifics (Assumption 2) | Promotion in U5 needs Kimi-side conditionals to satisfy the generic test | Copy the entangled helper into `custom.rs` with a comment; do not add format branches to Kimi's builder |
| A missed `match` arm ships a runtime error instead of a compile error | A catch-all `_ =>` appears in a `SubProvider` match during review | U8's verification: exhaustive matches only. `#[non_exhaustive]` protects external consumers, not this crate |
| Credential leaks into logs, status output, or the ledger | A key value appears in `sub status`, the dashboard, or a test fixture | U3 and U7 both carry an explicit no-leak scenario |
| A `base_url` aimed at llmtrim itself loops the proxy through its own listener | The daemon spins on a turn that never reaches an upstream | KTD10 rejects it at config-read time, before the reroute activates |
| An empty `Authorization: Bearer ` header breaks a no-auth endpoint | The endpoint 401s with a credential-free config | KTD6: omit the header entirely rather than sending it empty |

---

## Verification Contract

1. `cargo fmt --check` and `cargo clippy` clean, per the repo's `rust-toolchain.toml` components.
2. `cargo test` green across the workspace, including the existing `kimi`, `minimax`, `route` and `catalog` modules untouched by regression.
3. Every unit's test scenarios implemented as inline `#[cfg(test)] mod tests` in the file they cover, the convention across `reroute/`.
4. No `SubProvider` or `RoutingPreset` match acquires a catch-all arm.
5. No user-facing string enumerates only the four original providers.
6. A manual end-to-end check against a local endpoint speaking `anthropic`: `sub on custom` completes a real Claude Code turn, and `llmtrim status` accounts for it.

---

## Definition of Done

- `sub = "custom"` routes a real turn to a user-configured endpoint in both formats.
- An `http://127.0.0.1:<port>` endpoint is reachable. That capability does not exist today.
- Every surface in R7 shows Custom.
- Misconfiguration fails at read time naming the offending key.
- No credential appears in any output.
- README and CHANGELOG updated at MiniMax parity.
- The four existing providers behave identically to `feat/minimax-sub` before the change.

---

## Sources & Research

Read first-hand in the `feat/minimax-sub` checkout during planning:

- `crates/llmtrim-cli/src/reroute/mod.rs`: `SubProvider`, `UpstreamRewrite`, `build_upstream_with_model`, `StreamReducer`, `resolve_model`, `model_ok_for`
- `crates/llmtrim-cli/src/reroute/route.rs`: route markers, `resolve_explicit_model`
- `crates/llmtrim-cli/src/reroute/minimax.rs`: the Anthropic passthrough this plan generalizes
- `crates/llmtrim-cli/src/reroute/kimi.rs`: the chat-completions translator U5 reuses
- `crates/llmtrim-cli/src/reroute/auth.rs`: the MiniMax static-credential pattern
- `crates/llmtrim-cli/src/reroute/catalog.rs`: pricing lookup and miss behavior
- `crates/llmtrim-cli/src/serve.rs`: the four URL construction sites and the sub-provider error strings
- `crates/llmtrim-cli/src/transport.rs`: `forward_post` and proxy handling
- `crates/llmtrim-core/src/config.rs`: `RuntimeConfig`, the `[sub.<provider>]` table editors
- Commits `cea4f2d` and `1ddbb13`: the MiniMax feature and docs commits used as the wiring blueprint
