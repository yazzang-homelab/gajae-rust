# Track 03: AI Providers, Models, Auth, ACP & Compaction (`v0.20.0` → `upstream/dev`)

Target upstream commit: `253a42a8593c3b126661ab70f760f98f7d3a91c7` (1,472 commits ahead of `b4127889c4a849133f868cbf8f4d5a65126baec4`).
Domain lead: `ai-providers-lead` (branch `sync/track-ai`, worktree `/home/leesy/worktrees/gjcn-ai`).

---

## 1. Wave Ownership Split

### Wave 1 (strictly disjoint: `gjc-core` + `gjc-ai`)
- `gjc-core`: `model.rs`, `message.rs`, `lib.rs`
- `gjc-ai`: all streaming providers, OAuth, retry/session_retry, overflow, watchdog, pricing, model_family, transform, remote_compaction, stream_filters, tool_choice, prompts, plus new modules:
  - `antigravity_acp.rs`
  - `provider_auth_catalog.rs`
  - `credential_id.rs`
  - `loopback_transport.rs`
  - `thinking_loop.rs`
  - `provider_presets.rs` (shared static preset/catalog data exported for Wave 2 `gjc-session` / `gjc-cli` / `gjc-sdk`)
- One-line Wave 1 integration glue needed by `@integrator` on merge: `gjc-session/src/catalog.rs:192` add `| Api::AntigravityAcp` to exhaustive `Api` match.

### Wave 2 (after Wave 1 merge & rebase)
- `gjc-session/src/`: `auth_store.rs`, `startup_auth.rs`, `catalog.rs`, `default_models.rs`, `models.rs`, `model_json.rs`, `model_cache.rs`, `model_manager.rs`, `model_policy.rs`, `model_presets.rs`, `models_schema.rs`, `descriptor_{google,routers,special,vendors}.rs`, `discovery.rs`, `configured_discovery.rs`, `compaction.rs`, `usage_fetch/*`, `usage_rank.rs`, `canonical.rs`, `custom_profiles.rs`, `profile_names.rs`
- `gjc-cli/src/`: `account_inventory.rs`, `credential_rotation.rs`, `credential_selector.rs`, `oauth_login.rs`, `oauth_refresh.rs`, `provider_cmd.rs`, `model_fallback.rs`, `autorouting.rs`, `routing_settings.rs`, `subcmd/{accounts,setup,model_presets,local_provider}.rs`, `acp/{agent,mapper,prompt,session,state}.rs`

---

## 2. Public Rust API Contracts (Wave 1 Exports)

### 2.1 `gjc_core::model`
- `Api::AntigravityAcp` (`#[serde(rename = "antigravity-acp")]`, `as_str() == "antigravity-acp"`, `Api::parse("antigravity-acp")`).
- `AntigravityAcpMode` (`Bridge` default | `Agent`), `AntigravityAcpPermissionMode` (`Allow` default | `Deny`), `AntigravityAcpConfig` (`cli_path`, `cli_args`, `cwd`, `mode`, `permission_mode`, `tool_coalesce_ms`).
- `StreamOptions` additions (all default via `#[derive(Default)]`):
  - `pub credential_id: Option<i64>` — opaque SQLite row id of stored credential (#8100).
  - `pub provider_session_id: Option<String>` — provider session affinity override.
  - `pub maintenance_call: bool` — marks compaction/handoff/title calls.
  - `pub initiator_override: Option<String>` — `"agent"` etc.
  - `pub disable_reasoning: bool` — explicitly disables reasoning on `antigravity-acp`.
  - `pub antigravity_acp: Option<AntigravityAcpConfig>` — config for `antigravity-acp`.

### 2.2 `gjc_core::message`
- `AssistantMessage`:
  - `#[serde(rename = "credentialId", default, skip_serializing_if = "Option::is_none")] pub credential_id: Option<i64>` (#8100: opaque SQLite row id matching `auth_store.rs`'s `i64`; persisted to session JSONL, never identity/secrets, stripped before remote wire).
  - `#[serde(skip)] pub thinking_prefix_invalidated: bool` (#8258: unpersisted clone-preserving mark for turns kept after compaction so Anthropic drops prefix-invalidated native thinking on first post-compaction request).
  - Helper methods: `mark_thinking_prefix_invalidated(&mut self)`, `is_thinking_prefix_invalidated(&self) -> bool`.
- `ToolCall`:
  - `#[serde(skip)] pub provider_resolved: bool` (upstream `kProviderResolvedToolCall` for #7798 and `antigravity-acp` agent mode; prevents local re-execution in `gjc-agent`).

### 2.3 `gjc_ai::provider_auth_catalog` (#8188, #8267)
- `ProviderCategory`: `Subscription | ApiKey | Cloud | Local | Gateway | SearchTool` (serde kebab-case: `"subscription"`, `"api-key"`, `"cloud"`, `"local"`, `"gateway"`, `"search-tool"`).
- `ProviderEndpointFieldKind`: `Url | Text`.
- `ProviderEndpointField`: `{ id, label, required, placeholder, env_var, kind }` (camelCase JSON).
- `ProviderSignInKind`: `Browser | Device | KeyPage | EmailCode` (kebab-case).
- `ProviderSignInMethod`: `{ kind, manual_code_fallback }`.
- `ProviderApiKeyMethod`: `{ required, validates, env_vars, replaces_sign_in }`.
- `ProviderEndpointSpec`: `{ fields, hint }`.
- `ProviderExternalAuth`: `{ hint }`.
- `ProviderAuthMethods`: `{ sign_in, api_key, endpoint, external, keyless }`.
- `ProviderAuthDescriptor`: `{ id, display_name, category, methods, docs_url, desktop_hidden }`.
- `OAuthPromptKind`: `Secret | Email | Code | Url | Text`.
- `ProviderApiKeyCheckFailure`: `Rejected | Unreachable | Timeout | BadResponse` (kebab-case) with fixed user messages (`API_KEY_CHECK_TEXT`) and `sdk_error_code()` mapping (`"invalid_key"`, `"network"`, `"timeout"`, `"provider_unavailable"`).
- `ProviderApiKeyCheckError`: `{ reason: ProviderApiKeyCheckFailure, status: Option<u16> }`.
- `MODELS_ENDPOINT_KEY_VALIDATIONS`: 9 providers (`bizrouter`, `deepinfra`, `deepseek`, `fireworks`, `fugu`, `nanogpt`, `opengateway`, `synthetic`, `zenmux`) with exact upstream URLs.
- Functions:
  - `list_env_api_key_names(provider: &str) -> &'static [&'static str]`
  - `get_provider_auth_descriptor(id: &str) -> ProviderAuthDescriptor`
  - `list_provider_auth_descriptors() -> Vec<ProviderAuthDescriptor>`
  - `is_header_compatible_api_key(key: &str) -> bool` (#8267: rejects `\x00-\x1f`, `\x7f-\x9f`, and `> \u{00ff}`, matching Fetch ByteString header compatibility so callers map malformed keys to `invalid_key` before sending)
  - `validate_provider_api_key(provider: &str, api_key: &str, timeout_ms: Option<u64>) -> Result<(), ProviderApiKeyCheckError>`
  - `validate_api_key_against_models_endpoint(provider_label: &str, api_key: &str, models_url: &str, timeout_ms: Option<u64>) -> Result<(), ProviderApiKeyCheckError>`
  - `extract_structured_api_key_token(raw: &str) -> Option<String>` (used by SDK `credential-secrets`)
  - `is_known_provider_preset_id` / `PROVIDER_PRESETS` (exported in `gjc_ai::provider_presets` — full 18-entry mirror of `provider-presets.json` including Standard Compute, UberLLM, Requesty, LLMTR, WorldRouter, TeamoRouter).

### 2.4 `gjc_ai::credential_id` (#8100)
- `strip_credential_ids(messages: &[Message]) -> Vec<Message>` (drops `credential_id` on assistant messages before sending to remote gateways/proxies without mutating original slice).
- `carries_provider_response(msg: &AssistantMessage) -> bool` (true unless error/aborted without `error_status`, `transportFailure.status`, or `providerDiagnostic`).
- `stamp_credential_id_on_event(event: &mut AssistantMessageEvent, credential_id: i64)` & attribution gate in `gjc_ai::stream`.

### 2.5 `gjc_ai::loopback_transport` (#7882, #8208)
- `is_loopback_host(hostname: &str) -> bool` (handles `localhost`, `localhost.`, `127.*`, `::1`, `::ffff:127.*`, bracketed IPv6).
- `is_direct_loopback_host(hostname: &str) -> bool` (`is_loopback_host` + `*.localhost` / `*.localhost.`).
- `is_loopback_endpoint_url(url: &str) -> bool`, `is_direct_loopback_endpoint_url(url: &str) -> bool`.
- `uses_loopback_direct_transport(provider: &str) -> bool` (scoped strictly to `"rapid-mlx"` for inference, #7882).
- `loopback_direct_client() -> reqwest::Client` (`.no_proxy()`, `redirect::Policy::none()`, TLS verification enabled) and `client_for_provider(provider: &str, url: &str) -> reqwest::Client` / `discovery_client_for_url(url: &str) -> reqwest::Client` (#8208: every loopback discovery request bypasses ambient HTTP/HTTPS/ALL proxies).

### 2.6 `gjc_ai::thinking_loop` (#7926)
- `GEMINI_HEADER_RUNAWAY_ERROR_CODE = "gemini_header_runaway"`
- `GEMINI_HEADER_RUNAWAY_THRESHOLD = 64`
- `is_gemini_model(model_id: &str) -> bool`
- `is_reasoning_summary_header(line: &str) -> bool` (`^#{1,6}[ \t]+\S` or `^\*{2,3}.+\*{2,3}$`)
- `GeminiHeaderRunDetector { push(&mut self, delta: &str) -> bool, count(&self) -> usize, reset(&mut self) }`

### 2.7 `gjc_ai::antigravity_acp` (#8171)
- Constants: `AGY_ACP_CLI_ENV`, `AGY_ACP_MODE_ENV`, `AGY_ACP_PERMISSION_MODE_ENV`, `AGY_ACP_DEFAULT_CLI`, `AGY_ACP_BASE_URL`, `AGY_ACP_NEON_CONTEXT_WINDOW` (524_288), `AGY_ACP_DEFAULT_CONTEXT_WINDOW` (1_048_576), `AGY_ACP_FALLBACK_CONTEXT_WINDOW` (200_000), `AGY_ACP_MAX_TOKENS` (64_000).
- Pure helpers: `resolve_cli_path`, `resolve_mode`, `resolve_permission_mode`, `display_tool_name`, `tool_arguments`, `map_stop_reason`, `select_permission_option`, `map_thinking_to_option`, `default_context_window`, `extract_discovered_models`, `message_blocks`, `prompt_blocks`, `bridge_identity`, `classify_error`.
- Runtime:
  - Ephemeral `0700` temp workspace `.agents/agents/gjc-bridge/agent.md` with `tools: []` + `mcpServers`.
  - In-process loopback HTTP/1.1 JSON-RPC 2.0 MCP server on `127.0.0.1:0` with 256-bit path token + constant-time `Authorization: Bearer` validation, handling `server/discover`, `initialize`, `tools/list`, `tools/call` (suspending tool calls and coalescing within `tool_coalesce_ms` default 15ms, yielding genuine GJC `ToolCall` with `stopReason: "toolUse"` and resuming on matching `ToolResult` messages with KV-cache continuity).
  - Persistent per-session bridge registry keyed by `bridge_identity`, supporting 3 paths (Path 1 resume suspended tools, Path 2 multi-turn continuation, Path 3 fresh/divergent session replay with `<conversation_history>`).
  - `agent` mode (`GJC_AGY_MODE=agent`) marking remote tool calls `provider_resolved = true`, enforcing `permission_mode`, and refusing maintenance/utility calls.
  - `stream_antigravity_acp(model, context, options, cancel) -> EventStream`
  - `fetch_antigravity_acp_models(cli_path, cli_args, cwd) -> Option<Vec<Model>>`
  - `model_supports_maintenance_calls(model: &Model) -> bool`

---

## 3. Complete Upstream Parity Checklist (`b4127889..253a42a859`)

### 3.1 `packages/ai` Core, Models & Restrictions (Wave 1)
- [x] **Remove `google-antigravity` and `google-gemini-cli`** (#8197, commit `d7038ac2a6`):
  - Remove `google-gemini-cli` / `google-antigravity` from OAuth refresh/login lists (`oauth.rs`, `oauth/login.rs`), remove their Google Cloud Code Assist constants where obsolete, update `RETIRED_MODEL_KEYS` (`["amazon-bedrock/eu.anthropic.claude-fable-5-1"]`), remove `google-antigravity` usage collapse logic in Wave 2 `usage_fetch`.
  - Note: `#7901` (Gemini CLI suspension warning) was superseded by `#8197` removal; keep generic `on_confirm_warning` hook parity where relevant.
- [x] **Claude Fable 5.2 & Fable API Restrictions** (#7778, `1627b6fce`, `46b439b55`):
  - `model_pricing.rs`: `ANTHROPIC_FABLE_ID = ^claude-fable-5(?:-\d)?(?:-\d{8})?$` bills 1-hour cache writes at `round9(2.0 * model.cost.input)` on direct `anthropic`/`anthropic-messages`.
  - `model_family.rs`:
    - `is_anthropic_thinking_always_on(id)`: Fable `>= 5.2` (selectors omit Off; request omits `type: "disabled"`).
    - `is_anthropic_fable_model(id)` and `has_sampling_restrictions(id)`: include Fable 5+ alongside Opus 4.7+ and Haiku 5+.
    - `get_anthropic_model_family(id) -> Option<(&'static str, (u32, u32, u32))>` (3-tuple semver with patch; used by sibling fallback).
    - `is_claude_forced_tool_choice_incapable(id)` in `tool_choice.rs`: `claude-mythos` AND `claude-fable-5[-.][1-9](?!\d)` (Fable 5.1+, NOT Fable 5.0).
    - `bedrock.rs`: omit `temperature`/`topP` in `inferenceConfig` whenever `has_sampling_restrictions(&model.id)` is true (Fable, Opus 4.7+, Haiku 5+).
    - `anthropic.rs`: Fable 5.2 effort levels include both `xhigh` and `max` on Messages; Bedrock Fable 5+ supports `max` (not `xhigh`); sampling params omitted for Fable.
    - `has_bedrock_eu_inference_profile(id)`: false for `anthropic.claude-fable-5-1` and `anthropic.claude-fable-5-2`; `is_bedrock_profile_only_model(id)`: true for `anthropic.claude-fable-5-2` (`us.` + `global.` only, no bare id).
- [x] **GPT-6.2 Astra & Sol** (#7862, `b017b524f`):
  - `model_pricing.rs`: add `gpt-6.2-astra` (`[8.0, 40.0, 0.4, 10.0]` / long `[16.0, 60.0, 0.8, 20.0]`) and `gpt-6.2-sol` (`[2.0, 10.0, 0.1, 2.5]` / long `[4.0, 15.0, 0.2, 5.0]`).
  - `supportsUltrafastTier`: GPT-6 Astra, GPT-6.1 Sol, GPT-6.2 Astra, GPT-6.2 Sol.
  - Wave 2 `models.json` / `default_models.rs` / `model_presets.rs` / `autorouting.rs`: full catalog sync (`claude-fable-5-2`, `gpt-6.2-astra`, `gpt-6.2-sol`, `gemini-4-carbon`, remove `eu.anthropic.claude-fable-5-1`, remove `google-antigravity` & `google-gemini-cli`).
- [x] **Gemini 4 Carbon** (#7755, `3584dc534`):
  - `model_family.rs` / Wave 2 `catalog.rs`: recognize `carbon` alongside `pro | flash | argon` in Gemini model regex.
- [x] **Anthropic URL query preservation, `x-should-retry: false`, `credits_required`, Foreign-Credential & Post-Compaction Thinking Drop** (#7917/#8142/#8186, #8100, #8258, `32657026e`):
  - `anthropic.rs`:
    - `normalize_base_url` + `build_anthropic_messages_url`: preserve signed `?query` on base URL when appending `/v1/messages` (trim slashes and `/v1` from path only, re-attach raw query ahead of `extraQuery`).
    - `x-should-retry: false` on HTTP responses AND HTTP-200 SSE error events stops both HTTP retries and stream/envelope retries (`lib.rs` + `retry.rs`).
    - `credits_required` / `usage credits are required` treated as Anthropic usage exhaustion (429) for account rotation (`retry.rs` + `session_retry.rs`).
    - Credential attribution metadata (`#8100`, `e51b6f8d40`): `StreamOptions.credential_id` & `AssistantMessage.credential_id` carry attribution metadata only (never passed into provider wire requests; upstream explicitly rejected client-side foreign-credential Anthropic thinking dropping because Anthropic silently drops account-bound thinking server-side).
    - Post-compaction kept-turn thinking drop (#8258): `convert_messages` passes `drop_prefix_invalidated_thinking: !is_unsigned_endpoint(model)` into `transform_messages_with_options`, dropping native thinking/redacted_thinking from messages with `thinking_prefix_invalidated == true`.
- [x] **Codex Responses Updates** (#7909/#7910, #7932, #7942, #8127, `a8818e1c2`, `2c830ffd5`):
  - `codex.rs`:
    - `move_codex_instructions_to_input`: move top-level `instructions` into leading `role: "developer"` input item tagged `internal_chat_message_metadata_passthrough: { content_item_kinds: ["model.base_instructions"] }` with deterministic UUIDv5 id `msg_<uuidv5(uuidv5(prompt_cache_key, OID), text)>` when `prompt_cache_key` is set (and drop top-level `instructions`). Also applied in `remote_compaction.rs` for `provider == "openai-codex"`.
    - `codex_routing_hint(model, service_tier)`: `model=<model>;tier=<tier>` or `model=<model>` sent in `x-codex-routing-hint` header.
    - `resolve_codex_request_service_tier(model, service_tier)`: gate `ultrafast` strictly on `model.supports_ultrafast_tier()`.
    - `with_codex_routing_fields_first`: serialize `["type", "model", "stream", "service_tier", "previous_response_id"]` ahead of `input`.
    - Unconditionally strip legacy `conversation_id` header (keep `session_id` + `x-client-request-id`).
    - Avoid redundant full-message clones in Codex/Responses SSE hot loop (#8127 perf).
- [x] **Gemini Runaway Detection & `MALFORMED_RESPONSE`** (#7926, #7929):
  - `thinking_loop.rs`: `GeminiHeaderRunDetector` (threshold 64, reset on text/toolCall).
  - `google.rs`: wire `GeminiHeaderRunDetector` into SSE consumer (for `is_gemini_model`), set `error_code = Some("gemini_header_runaway")` & stop_reason = `Error`; map `MALFORMED_RESPONSE` finishReason to `StopReason::Error` (transient retryable).
  - `openai_completions.rs`: wire `GeminiHeaderRunDetector` on reasoning deltas for Gemini models, reset on content/tool_calls, abort & emit `error_code = Some("gemini_header_runaway")`.
  - `session_retry.rs`: classify `gemini_header_runaway` as terminal (non-retryable by transport retry).
- [x] **DeepSeek DSML Recovery & Venice Malformed Filter** (#7807, #8154):
  - `stream_filters.rs`: add `DsmlToolCallHealer` (`<｜DSML｜...>` & `<|DSML|...>`, wrapper/invoke/parameter state machine, incomplete detection, escaped unicode evidence, deterministic per-stream id prefix) + `VeniceMalformedDsmlFilter` (`_i` + `command` heuristic for `venice` + `/deepseek/i`).
  - `openai_completions.rs`: integrate `DsmlToolCallHealer` + `VeniceMalformedDsmlFilter`, deferred block event publishing for index stability, end-of-stream reconciliation against structured tool calls (gating by logical & wire `tool_choice` and offered/submitted tool names), `venice_deepseek_malformed_tool_call` error when malformed call occurs with no structured tool call, promote `stop` -> `toolUse` when healed tool call emitted.
  - `openai_completions.rs` timeout normalization: `!stream_connected && is_timeout` → `FirstEventTimeoutError` for all providers (not only `alibaba-token-plan`).
- [x] **Retry, Quota Hints, Concurrency Saturation, Overflow & Watchdog** (#7917/#8142/#8186, #7924, #8239, #8242, #7838-concurrency):
  - `retry.rs` & `session_retry.rs` & `bedrock.rs`:
    - `is_usage_limit_error`: add `quota.?reached`, `credits_required`, `usage credits are required`.
    - `extract_retry_hint`: extract Google RPC `"quotaResetDelay": "<GoDuration>"` first, then `\bresets?\s+(?:after|in)\s+<GoDuration>` (e.g. `Resets in 2h5m54s`, `30m`, `500ms`), then `Please retry in`, `"retryDelay"`, `try again in`.
    - `is_concurrency_limit_code`: `"session_limit_reached" | "concurrency_limit_exceeded" | "concurrent_request_limit_exceeded" | "too_many_concurrent_requests"` → `FallbackTrigger.concurrency_limited: bool`.
    - `x-should-retry: false` honored in `decide_http_retry` AND SSE error envelope retry in `lib.rs`.
  - `overflow.rs`: treat HTTP `402` alongside `429` as non-overflow (`status == Some(429) || status == Some(402) => return false`).
  - `stream_watchdog.rs`: update `DEFAULT_STREAM_IDLE_TIMEOUT_MS` and `DEFAULT_STREAM_FIRST_EVENT_TIMEOUT_MS` to `900_000` (15m, matching upstream `idle-iterator.ts`), use single lazy deadline sleep timer (no per-chunk timer churn, #8239).
- [x] **OAuth Multi-Workspace Codex & Prompt Kinds** (#8007, #8011, #8188):
  - `oauth.rs` & `oauth/login.rs`:
    - OpenAI Codex: `codex_token_identity(access)` sets `organizationId = accountId`; login fetches workspace name from ChatGPT backend (`fetch_codex_workspace_name`, falling back to `"Personal"` when `structure == "personal"`); refresh preserves `organizationId = accountId`.
    - Remove `google-gemini-cli` and `google-antigravity` from OAuth refresh/login tables (#8197).
- [x] **Compaction Helpers & Composer Prompt** (#8081, #8205, #8253, #8258, #8103):
  - `gjc_ai::compaction_wire` (or in `remote_compaction.rs`):
    - `RESPONSES_PROTOCOL_APIS` (`openai-responses`, `openai-codex-responses`, `azure-openai-responses`).
    - `provider_reasoning_summary(block: &ThinkingContent, api: &str) -> Option<&str>`: returns `summary_text` only for Responses APIs with `provenance` in `"summary" | "mixed"`.
    - `strip_legacy_thinking_parts(summary: &str) -> String`: drops `[Assistant thinking]:` line and everything after it to end of summary (#8253).
    - Updated `COMPACTION_SUMMARY_CONTEXT_PROMPT` wording (#8205/#8253).
    - `move_codex_instructions_to_input` applied in `remote_compaction.rs` for `openai-codex`.
  - `gjc-ai/prompts/composer-edit-discipline.md`: drop `carries no hashline anchors and ` (#8103).

### 3.2 Wave 2 Modules (`gjc-session` + `gjc-cli`) — COMPLETED
- [x] **Models & Catalog** (`gjc-session`):
  - Updated embedded `models.json` / `model-profiles.json` / `default_models.rs` / `catalog.rs` / `model_policy.rs` / `descriptor_*.rs`: added `agy`, `rapid-mlx`, `claude-fable-5-2`, `gpt-6.2-astra`, `gpt-6.2-sol`, `gemini-4-carbon`; removed `google-antigravity`, `google-gemini-cli`, `eu.anthropic.claude-fable-5-1`; added Claude sibling family reference fallback (`find_anthropic_family_reference`); Rapid-MLX native catalog guard vs vLLM/SGLang (`#7882`); loopback direct discovery (`#8208`); Bedrock `has_bedrock_eu_inference_profile` & profile-only Fable 5.2; `model_cache.rs` CAS provenance rewrite (`#7754`) + `python3` sqlite3 fallback; `models.rs` pin relative `models.yml` path at creation (`#8235`), lazy `customReferenceMap` (`#8245`), credentialless provider registration on first load (`#7795`), discovery timeout read-only error fix (`#8194`), discovery input modalities (`e9765ff54`), `credential: store` validation, serialized custom model-profile writes (`4472e21464`), authHeader request-model detachment (`#8135`), canonical equivalence memo & reload reuse (`#7709/#7972`).
- [x] **Resilient Model Presets & Autorouting** (`gjc-session/src/{model_presets,profile_names}.rs`, `gjc-cli/src/{autorouting,routing_settings,subcmd/{model_presets,local_provider}}.rs`):
  - Separated `models_config_error()` from `preset_registry_error()` (`#8262/#8263`).
  - Recovered from unreadable registry state via verified backup + quarantine (`#8278`).
  - Verified signed rows independently of APIs supported by current build (`#8279`).
  - Reported CLI failures cleanly without `[Uncaught Exception]` (`#8276`).
  - Parsed identical registry state copies once per pass (`51bcb553ec`).
  - Updated autorouting curated tier map (`openai-codex/gpt-6.2-sol`), fingerprint (`5e138d39...`), and deferred tier-map validation (`#8237`).
- [x] **Provider Presets & Onboarding** (`gjc-cli/data/provider-presets.json`, `gjc-cli/src/provider_cmd.rs`):
  - Added Standard Compute, UberLLM (`#7725`), Requesty (`#7794`), LLMTR (`#8117`), WorldRouter (`#8255`), TeamoRouter (`#8038`) (18 presets total).
  - Resolved relative `--models-path` once with `absolute_config_path` + `.yml`/`.yaml` validation (`provider-custom` ENOENT fix).
  - Added `credential: store` schema support, loopback direct discovery (`#8208`), header-incompatible key rejection (`#8267`), `/provider status` blocked env key fix (`e4fcb26802`).
- [x] **Auth Storage & Multi-Workspace Accounts** (`gjc-session/src/{auth_store,startup_auth,usage_fetch,usage_rank}.rs`, `gjc-cli/src/{account_inventory,credential_*,oauth_*,subcmd/accounts}.rs`):
  - Per-workspace OpenAI Codex credentials (`email (workspace name)`), `org:<workspace>` in `--credential`/`/credential`/`gjc accounts pin|prefer`, ignore disabled rows for org preference uniqueness (`f8db01fc6f`), preserve workspace name on dedupe & lease refresh (`#8007/#8011`), `orgId` usage dedupe (`792513b08d`).
  - Surfaced credential disable failures + 5-min in-process block (`#8095`, `7b1cb74080`), removed `google-antigravity`/`google-gemini-cli` usage/login (`#8197`), `save_oauth_removing_disabled` (`#7851`).
  - Stale global `auth.credentialPins` marks provider fail-closed instead of aborting startup (`#8012/#8013`).
  - `python3` stdlib `sqlite3` fallback in `AuthDb::sqlite` when `sqlite3` CLI is absent.
- [x] **Compaction & Fallback** (`gjc-ai/src/session_retry.rs`, `gjc-session/src/compaction.rs`, `gjc-session/prompts/compaction-summary-context.md`, `gjc-cli/src/credential_rotation.rs`):
  - Kept Responses reasoning summaries `[Assistant reasoning summary]:`, dropped all other thinking & redactedThinking, scrubbed `[Assistant thinking]:` legacy parts (`#8205/#8253`), added `mark_kept_turn_thinking` (`#8258`).
  - Preserved scrubbed provider failure reasons in compaction candidate errors (`#8222`).
  - Added `ConcurrencyWaitTracker` (`fallback.concurrencyWaitMs`, bounded 1–15s jitter, `Retry-After` deadlines) & `mark_failed_credential_with_concurrency_deadline` (`f6fc03be91`..`9839141c3a`).
- [x] **ACP Mode** (`gjc-cli/src/acp/{agent,broker,link,mapper,mod,prompt,rpc,session,state}.rs`):
  - Saved-history merge & snapshot pagination (`#7728`), `_gjc/sdk/control` output publication (`#7751`), connection-loss survival & lone-surrogate sanitization (`#7867/#7872`), lock-refusal & `data.operatorMessage`/`live_session` preservation, Single-Owner Step 6 in-place re-attach, `#8243` event/replay integrity, `#8246` thinking catalog reuse, `#8249` bounded permission comments & kind, `#8256` prompt admission & unknown preset availability.
