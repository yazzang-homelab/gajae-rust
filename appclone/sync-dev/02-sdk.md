# SDK, Broker, Coordinator & Bridges Parity Spec (`v0.20.0` → `dev`)

- **Baseline**: `b4127889c4a849133f868cbf8f4d5a65126baec4` (upstream v0.20.0)
- **Target**: `253a42a8593c3b126661ab70f760f98f7d3a91c7` (upstream `Yeachan-Heo/gajae-code` `dev`)
- **Owner**: `sdk-lead` (branch `sync/track-sdk`, worktree `/home/leesy/worktrees/gjcn-sdk`)
- **Scope**: ~223+ upstream commits spanning `packages/coding-agent/src/sdk/**`, `crates/gjc-sdk/**`, `packages/coding-agent/src/coordinator-mcp/**`, `packages/coding-agent/src/commands/{sdk,notify}.ts`, `packages/coding-agent/src/notifications/**`, plus ACP/bridge/chat/mobile boundaries.

---

## 1. Wave Ownership & Cross-Crate Interfaces

### Wave 1 (Strictly Crate-Disjoint)
Owned crates in Wave 1:
- `gjc-sdk-state`
- `gjc-sdk`
- `gjc-broker`
- `gjc-coordinator`
- `gjc-bridge`, `gjc-discord`, `gjc-telegram`, `gjc-mobile`

Zero edits to `gjc-cli`, `gjc-session`, `gjc-core`, `gjc-ai`, root `Cargo.toml`, or `Cargo.lock` during Wave 1.
To avoid Wave 1 compile-time coupling to `@session-lead`'s new `gjc-session` APIs, `gjc-broker` defines an internal `OwnershipProbe` trait (`probe_session_owner` / `handover_check`) with a default `NoopOwnershipProbe` in Wave 1, then plugs directly into `gjc_session::ownership` and `gjc_session::handover` in Wave 2 after Wave 1 merges and rebases.

### Wave 2 (`gjc-cli` & Cross-Crate Wiring)
After Wave 1 merges into `sync/upstream-dev` and worktrees rebase:
- Owned `gjc-cli/src/` files: `host*.rs`, `sdk_*.rs`, `notify.rs`, `sidecar*.rs`, `subcmd/{notify,coordinator,mcp_serve_sdk}.rs`, `acp/{broker,link,rpc,progress_render,mod}.rs`.
- Consumes from `@session-lead` (`gjc-session`, per board `#16`):
  - `gjc_session::ownership::{SessionHeldError, SessionOwnerHolder, probe_session_owners, probe_session_owner, claim_session_owner, SessionOwnerClaim, SessionOwnerSurface, session_owner_holder_summary, session_held_warning, session_held_forked_notice}`
  - `gjc_session::handover::{SessionHandoverTarget, check_session_handover, hand_over_session, SESSION_HANDOVER_BUSY_MESSAGE}`
  - `gjc_session::claim_set::{SessionClaimSet, with_scoped_session_claim, claim_refusal}`
  - `gjc_session::session::SessionManager::{fork_at_entry, append_context_clear_entry, open_read_only_snapshot, branch_generation}`
  - `gjc_session::owned_temp_root`
- Consumes from `@ai-providers-lead` (`gjc-ai` / `gjc-core`):
  - Provider auth catalog / registration methods (`auth.providers.status`, `auth.status`, `auth.read`, `auth.start`, `auth.answer`, `auth.cancel`, `auth.apiKey.store` validation including header-incompatible key refusal as `invalid_key`, `auth.accounts.list`/`remove`, `auth.import.discover`/`apply`).
  - Provider preset & custom endpoint setup (`provider.presets.list`, `provider.preset.add`, `provider.custom.add`, `provider.endpoint.get`, `provider.endpoint.set`) with `#8236` URL normalization and `#8285` write-lock recheck of inferred `auth: none` & row revisions before commit.

---

## 2. Protocol v3 & Operation Registry Delta

Upstream `operation-inventory.generated.json` grew from 459 → 518 entries (48 new SDK operations). Permanent explicit IDs are now assigned across `C01`–`C92`, `G01`–`G11`, `Q01`–`Q56`, `R01`–`R06` (`Q28` intentionally vacant).

### 2.1 Complete Table of 48 New Operations

| ID | Operation | Kind | Lane / Surface | Adapter Dispositions (`daemonCli` / `mcp` / `acp` / `chat` / `subagent`) | Notes & Error Codes |
|---|---|---|---|---|---|
| `Q35` | `model.roles.get` | query | session | `machine_only` / `prohibited` × 4 | Scoped role models (`default`/`smol`/`slow`/`plan`/`commit`) |
| `Q36` | `auth.providers.status` | query | secure-local | `prohibited` × 5 | Provider auth catalog + registration methods (`cdc853bd`) |
| `Q37` | `auth.status` | query | secure-local | `prohibited` × 5 | Single provider auth state + credential counts |
| `Q38` | `auth.read` | query | secure-local | `prohibited` × 5 | Active auth flow prompt/status snapshot |
| `Q39` | `operator.read` | query | session | `machine_only` / `prohibited` × 4 | Session-owned Bash/Python operator run snapshot (#7737) |
| `Q40` | `activity.snapshot` | query | session | `machine_only` / `prohibited` × 4 | Owner-scoped background activity list + `failureRevision` |
| `Q41` | `activity.detail` | query | session | `machine_only` / `prohibited` × 4 | Bounded detail of one activity |
| `Q42` | `mcp.snapshot` | query | session | `machine_only` / `prohibited` × 4 | Owner-scoped MCP server status snapshot (redacted credentials #7975) |
| `Q43` | `composer.catalog` | query | session | `machine_only` / `prohibited` × 4 | Slash commands, skills, prompts, agents for selected session |
| `Q44` | `composer.complete` | query | session | `machine_only` / `prohibited` × 4 | Prefix completion for composer inputs |
| `Q45` | `session.info` | query | session | `machine_only` / `prohibited` × 4 | Selected-session HUD metadata (model, tokens, git, owner, attached clients) |
| `Q46` | `btw.read` | query | session | `machine_only` / `prohibited` × 4 | Read frozen side-conversation (`btw`) state & transcript |
| `Q47` | `diff.scopes` | query | session | `machine_only` / `prohibited` × 4 | Frozen working-tree diff scopes (`working_tree`/`staged`/`unstaged`) (#7736) |
| `Q48` | `diff.summary` | query | session | `machine_only` / `prohibited` × 4 | Bounded per-file stats for a frozen diff snapshot |
| `Q49` | `diff.file` | query | session | `machine_only` / `prohibited` × 4 | Bounded file diff hunk lines (byte/line capped) |
| `Q50` | `auth.accounts.list` | query | secure-local | `prohibited` × 5 | Stored accounts list (redacted, metadata + revision) |
| `Q55` | `provider.presets.list` | query | secure-local | `prohibited` × 5 | Curated provider presets catalog |
| `Q56` | `provider.endpoint.get` | query | secure-local | `prohibited` × 5 | Configured custom/preset endpoint inspection |
| `G11` | `session.revise` | global (broker) | broker | `machine_only` / `prohibited` × 4 | Broker-owned prompt revision routing (`__gjcBrokerReviseCapability`) |
| `C61` | `model.role.set` | control | session | `machine_only` / `prohibited` × 4 | Scoped preference write for role model |
| `C62` | `model.select` | control | session | `machine_only` / `prohibited` × 4 | Scoped preference + active session model switch |
| `C63` | `model.profile.select` | control | session | `machine_only` / `prohibited` × 4 | Select model profile (`mpreset`) |
| `C64` | `config.write` | control | session | `machine_only` / `prohibited` × 4 | Scoped config write (rejects secret keys via `contains_secret_config_key`) |
| `C65` | `auth.start` | control | fast_lane, secure-local | `prohibited` × 5 | Begin local OAuth / login flow |
| `C66` | `auth.answer` | control | fast_lane, secure-local | `prohibited` × 5 | Answer active auth prompt |
| `C67` | `auth.cancel` | control | fast_lane, secure-local | `prohibited` × 5 | Cancel active auth flow |
| `C68` | `auth.apiKey.store` | control | fast_lane, secure-local | `prohibited` × 5 | Store API key; errors: `invalid_key`, `network`, `timeout`, `provider_unavailable` |
| `C69` | `operator.execute` | control | fast_lane | `machine_only` / `prohibited` × 4 | Session-owned Bash/Python execution (#7737) |
| `C70` | `operator.cancel` | control | fast_lane | `machine_only` / `prohibited` × 4 | Cancel running operator execution |
| `C72` | `activity.cancel` | control | session | `machine_only` / `prohibited` × 4 | Cancel background activity (does NOT declare `live_session`) |
| `C73` | `activity.pause` | control | session | `machine_only` / `prohibited` × 4 | Pause background activity |
| `C74` | `activity.resume` | control | session | `machine_only` / `prohibited` × 4 | Resume background activity |
| `C75` | `activity.delete` | control | session | `machine_only` / `prohibited` × 4 | Delete background activity |
| `C76` | `activity.acknowledge` | control | session | `machine_only` / `prohibited` × 4 | Acknowledge failed activity (`failureRevision` CAS #7979) |
| `C77` | `mcp.suspend` | control | session, `live_session` | `machine_only` / `prohibited` × 4 | Suspend MCP server on held session check (#5e7c358b) |
| `C78` | `mcp.resume` | control | session, `live_session` | `machine_only` / `prohibited` × 4 | Resume MCP server (`live_session` declared) |
| `C79` | `mcp.reconnect` | control | session, `live_session` | `machine_only` / `prohibited` × 4 | Reconnect MCP server (`live_session` declared) |
| `C80` | `btw.open` | control | fast_lane | `machine_only` / `prohibited` × 4 | Open frozen side conversation with settlement ownership |
| `C81` | `btw.submit` | control | fast_lane | `machine_only` / `prohibited` × 4 | Submit prompt to frozen side conversation |
| `C82` | `btw.cancel` | control | fast_lane | `machine_only` / `prohibited` × 4 | Cancel active side-conversation turn |
| `C83` | `btw.close` | control | fast_lane | `machine_only` / `prohibited` × 4 | Close side conversation |
| `C84` | `session.revise` | control | session (broker-only) | `prohibited` × 5 | Direct host endpoint rejects without `__gjcBrokerReviseCapability` |
| `C85` | `auth.accounts.remove` | control | fast_lane, secure-local | `broker_managed` / `prohibited` × 4 | Remove stored account |
| `C86` | `auth.import.discover` | control | fast_lane, secure-local | `prohibited` × 5 | Discover importable external credentials |
| `C87` | `auth.import.apply` | control | fast_lane, secure-local | `prohibited` × 5 | Apply discovered credential imports |
| `C90` | `provider.preset.add` | control | fast_lane, secure-local | `prohibited` × 5 | Add provider from curated preset |
| `C91` | `provider.custom.add` | control | fast_lane, secure-local | `prohibited` × 5 | Add custom provider endpoint |
| `C92` | `provider.endpoint.set` | control | fast_lane, secure-local | `prohibited` × 5 | Update endpoint URL/auth (recheck under write lock #8285) |

### 2.2 Modified Operations & Lane Rules
- `C38` (`auth.login`): disposition changed to `prohibited` across all 5 adapters (`daemonCli`, `mcp`, `acp`, `chat`, `subagent`); moved into `fast_lane` and `secureLocalOperations`.
- **`live_session` error declaration** (`41247ec9`, `c8f6d482`, `5e7c358b`, `95f84db3`, `c370810b`):
  Declared on the exact 17 controls (`16` held-session controls + `C48` `session.delete`) that refuse with `live_session` (carrying `details.holder: { surface, pid }`):
  - `C01` (`turn.prompt`), `C03` (`turn.follow_up`), `C05` (`turn.abort_and_prompt`), `C09` (`skill.invoke`), `C10` (`mode.plan.set`), `C15` (`thinking.set`), `C16` (`thinking.cycle`), `C21` (`compaction.run`), `C25` (`bash.execute`), `C37` (`runtime.reload`), `C41` (`service_tier.set`), `C42` (`tools.active.set`), `C47` (`context.clear`), `C48` (`session.delete`), `C77` (`mcp.suspend`), `C78` (`mcp.resume`), `C79` (`mcp.reconnect`).
  - Explicitly NOT declared on `C02` (`turn.steer`) or `C72`–`C76` (`activity.*`).
- **`fast_lane` controls**: expanded to include `C38`, `C65`–`C68`, `C69`–`C70`, `C80`–`C83`, `C85`–`C87`, `C90`–`C92`.
- **`ask.answer` (`C06`)**: bypasses the host's ordered command serialization chain (`#7757`) so answering a question during a running turn is never blocked behind queued turns.

### 2.3 New Wire Frames, Capabilities & Encoding Guarantees
1. **WebSocket `client_ping_pong` (`#8250`, `e6b172e4dc`)**:
   - Capability string: `CAP_CLIENT_PING_PONG = "client_ping_pong"`, advertised in host `hello_ok.capabilities`.
   - Client request frame: `{"type":"ping","nonce":<optional string>}` (or `{"type":"ping"}`).
   - Host response frame: `{"type":"pong","nonce":<same string>}` (omitting `nonce` if absent).
   - Valid `nonce` validation: optional non-empty string ≤ 128 chars; non-string `nonce` rejected with `invalid_frame`.
2. **Lone UTF-16 Surrogate Escape Sanitization (`#7867`, `7530b930c4`)**:
   - `replace_lone_surrogate_escapes(json: String) -> String`: rewrites unpaired `\uD800`–`\uDFFF` escapes inside JSON string literals to `\ufffd` in place, preserving valid surrogate pairs (`\uD800`–`\uDBFF` followed by `\uDC00`–`\uDFFF`), escaped backslashes (`\\uD800`), and exact byte length so raw frame byte ceilings never shift.
3. **Secure-Local Authority & Grant (`secure-local-authority.ts`, `secure-local-controls.ts`)**:
   - Authority file: `<agentDir>/sdk/secure-local-authority.key` (32 random bytes written as 64 lowercase hex chars, mode `0o600`, opened with `O_NOFOLLOW | O_NONBLOCK`, atomically linked without overwriting existing key).
   - Capabilities advertise `secureLocalOperations: string[]` separately from `operations` so non-local adapters never see them as ordinary callable controls.
   - Input field `__sdkLocalGrant`: `"<13-digit-expiresAtMs>.<uuid-nonce>.<hmac-sha256-hex>"`.
   - HMAC-SHA256 input: `"gjc-secure-local-operation-v2\0" + operation + "\0" + expiresAtMs + "\0" + nonce + "\0" + canonical_json(stripped_input)`.
   - Default TTL: `30_000` ms (`MAX_GRANT_TTL_MS = 60_000`).
   - Replay fence: bounded 256-entry `SecureLocalGrantReplayFence` pruning expired entries and evicting oldest on capacity.
4. **Prompt Revision Input Contract (`revision-contracts.ts`)**:
   - `SDK_REVISION_MAX_BODY_CHARS = 65_536`, `SDK_REVISION_MAX_ENTRY_ID_CHARS = 128`, `SDK_REVISION_MAX_IMAGES = 10`, `SDK_REVISION_MAX_IMAGE_BYTES = 10 * 1024 * 1024`.
   - `normalize_sdk_revision_input`: requires valid `targetEntryId` (non-empty string ≤ 128, no ASCII control chars), `body` (non-empty trimmed string ≤ 65_536 chars), optional `images` array with strict MIME allowlist (`image/png`, `image/jpeg`, `image/gif`, `image/webp`) and strict base64 validation.
   - `body` property is strictly rejected with `invalid_input` on all non-`session.revise` broker operations and all `launchInput` / `readSessionLifecycleLaunchRequest` payloads.
5. **Terminal Abort & Prompt Failure Sanitization (`terminal-abort-contract.ts`, `client-control-contracts.ts`)**:
   - `MAX_DURABLE_TERMINAL_RESERVATIONS = 256`, `MAX_RETAINED_TERMINAL_KEY_TOMBSTONES = 4096`.
   - `OPERATOR_TERMINAL_ABORT_NOTICE = "Turn aborted by operator."`.
   - `is_preserved_provider_failure(code)` & `sanitize_prompt_failure`: maps `session_held` (with optional `holder`) → `live_session` while preserving `holder` details and safe provider failure diagnostics.
6. **Multi-Session Owner Close & Discovery (`#8161`, `b8b228fa`, `9a4046f5`, `54f40500`, `59a00397`, `802e609e`)**:
   - Discovery file publishes `ownerSessionClose: 1` (unless `GJC_SDK_TEST_BROKER_WITHOUT_OWNER_CLOSE=1`).
   - Owner-routed sessions publish a per-process 32-byte base64url `closeCapability` in `host_registered` index rows and OMIT `processIncarnation` on those rows (only when `lifecycleRequestId == None && endpointGeneration > 0` and `GJC_LIFECYCLE_REQUEST_ID` is unset).
   - Broker strips `closeCapability` from public `session.list` rows (`public_row`).
   - When closing an owner-routed session (`lifecycleRequestId.is_none() && close_capability.is_some()`), broker passes `__gjcBrokerCloseCapability` to the host and waits up to `OWNER_CLOSE_TIMEOUT_MS = 7_000` (nested inside client timeout) for unregistration + endpoint removal WITHOUT requiring owner process exit and NEVER signaling the owner PID.
   - `set_broker_launch_environment` lets embeddings name broker env; runtime env scrubbing removes `BUN_OPTIONS`, `PI_COMPILED`, `GJC_COMPILED` case-insensitively (`9bd4b1de`).
   - Host reports `attachedClients` count (`sdkEndpointAttachedClients`, `802e609e`) and marks remote steer's own run as SDK-origin (`f80abe04`).

---

## 3. Wave 1 Crate-by-Crate Rust Module Mapping

### 3.1 `gjc-sdk-state`
- **`src/process.rs`**:
  - Add `ProcessIncarnationObservation { Present(String), Absent, Unknown }` and `observe_process_incarnation(pid: u32) -> ProcessIncarnationObservation`.
  - Add `ProcessObservation { Alive, Exited, Uncertain }` and `observe_process(pid: u32, expected_incarnation: Option<&str>) -> ProcessObservation`:
    - On Linux, inspect `/proc/<pid>/stat` state byte; if zombie (`'Z'`) (and matching expected start time when given), return `ProcessObservation::Exited` rather than `Alive`.
    - `ESRCH` → `Exited`; `EPERM`/unreadable proc → `Uncertain`.
- **`src/index.rs`**:
  - Add `pub close_capability: Option<Value>` (`#[serde(rename = "closeCapability", default, skip_serializing_if = "Option::is_none")]`) on `Event` (`host_registered`) and `IndexedSession`.
  - When applying/emitting `host_registered` rows with `close_capability.is_some()` and `lifecycle_request_id.is_none()` and `endpoint_generation > Some(0)`, omit `processIncarnation` (`process_incarnation = None`).
  - Add `refresh_started_by(deadline_at: Instant)` (`#7964`/`#7977`) so late spawn registration recheck can confirm index freshness started at or after a probe instant.
  - Add scoped `list_session_identities_for(session_ids: &[&str])` avoiding full-index materialization when checking a targeted session.
  - Export `DIRECT_SESSION_REGISTRATION_ATTEMPTS: usize = 3` and `is_transient_session_index_lock_error(err: &io::Error) -> bool`.

### 3.2 `gjc-sdk`
- **`src/surrogates.rs`** (new):
  - `replace_lone_surrogate_escapes(json: String) -> String` (1:1 port of upstream `crates/gjc-sdk/src/server.rs`).
- **`src/protocol.rs`** (new):
  - Complete operation catalog (`OperationId`, `OperationKind`, `AdapterDisposition`, `OperationSpec`, `OPERATIONS`, `lookup_operation`, `is_live_session_control`, `is_fast_lane_control`, `is_secure_local_operation`, `is_session_lifecycle_mutation`, `contains_secret_config_key`).
- **`src/revision.rs`** (new):
  - `SDK_REVISION_MAX_BODY_CHARS`, `SDK_REVISION_MAX_ENTRY_ID_CHARS`, `SDK_REVISION_MAX_IMAGES`, `SDK_REVISION_MAX_IMAGE_BYTES`.
  - `RevisionImage`, `NormalizedRevisionInput`, `RevisionValidationError`, `valid_revision_entry_id`, `normalize_sdk_revision_input`.
- **`src/secure_local.rs`** (new):
  - `SECURE_LOCAL_AUTHORITY_FILENAME = "secure-local-authority.key"`, `SECURE_LOCAL_GRANT_FIELD = "__sdkLocalGrant"`, `SECURE_LOCAL_GRANT_DOMAIN = "gjc-secure-local-operation-v2\0"`, `DEFAULT_GRANT_TTL_MS = 30_000`, `MAX_GRANT_TTL_MS = 60_000`, `REPLAY_FENCE_CAPACITY = 256`.
  - `ensure_authority_key(agent_dir)`, `read_authority_key(agent_dir)`, `sign_secure_local_grant`, `verify_secure_local_grant`, `SecureLocalGrantReplayFence`.
- **`src/client_controls.rs`** (new):
  - `MAX_DURABLE_TERMINAL_RESERVATIONS = 256`, `MAX_RETAINED_TERMINAL_KEY_TOMBSTONES = 4096`, `OPERATOR_TERMINAL_ABORT_NOTICE`.
  - `lifecycle_request_identity` / `lifecycle_fingerprint` (stripping `coordinatorSidecarSigningKey`, `coordinatorSidecarKeyId`, `__gjcBrokerReviseCapability`, `__gjcBrokerCloseCapability`, `__sdkLocalGrant`).
  - `is_preserved_provider_failure`, `sanitize_prompt_failure` (`session_held` → `live_session` preserving `holder`), `SessionHolder`.
- **`src/lib.rs`**:
  - Export new modules (`surrogates`, `protocol`, `revision`, `secure_local`, `client_controls`).
  - Add `pub const CAP_CLIENT_PING_PONG: &str = "client_ping_pong";`.
  - Add `Client::ping(&mut self, nonce: Option<&str>, timeout: Duration) -> Result<Option<String>, SdkError>` handling `{"type":"ping","nonce":...}` → `{"type":"pong","nonce":...}` while buffering/skipping interleaved unrelated frames cleanly.
  - Add `Client::supports_capability(&self, cap: &str) -> bool`.
  - Apply `replace_lone_surrogate_escapes` when parsing inbound JSON frames so lone UTF-16 surrogates from TS/external hosts never break Rust JSON decoding.
  - Preserve structured `details` (including `holder`) helper on `SdkError` or companion error parsing helpers without breaking existing `SdkError::Rejected { code, message }` callers.
- **`src/broker.rs`**:
  - Add `pub owner_session_close: Option<u8>` (`#[serde(rename = "ownerSessionClose", default)]`) on `BrokerDiscovery` and `pub fn broker_supports_owner_session_close(d: &BrokerDiscovery) -> bool`.
  - Add `scrub_broker_runtime_env(env: &mut Vec<(String, String)>)` (case-insensitive removal of `BUN_OPTIONS`, `PI_COMPILED`, `GJC_COMPILED`) and `set_broker_launch_environment` / `broker_launch_environment` hook.
  - Add `BrokerClient::session_revise(&mut self, input: Value, idempotency_key: Option<&str>, timeout: Duration)` and `session_close_if_idle` helper.

### 3.3 `gjc-broker`
- **`src/lock_refusal.rs`** (new):
  - `BrokerLockRefusalCode` (`HostUnqualified` = `"host_unqualified"`, `ForeignHost` = `"foreign_host"`, `LiveOwner` = `"live_owner"`).
  - `BrokerLockRefusedError`, `broker_lock_refusal_api_message(code) -> &'static str` (path-free messages matching upstream `c2748818ea` / `96d5ccc0dd` / `e036c5c2f4`), `broker_lock_refusal_cli_detail`.
  - `SPAWN_ATTEMPT_NONCE_ENV = "GJC_SDK_BROKER_SPAWN_ATTEMPT_NONCE"`, `STARTUP_LOCK_REFUSED_REASON = "startup-lock-refused"`.
- **`src/runtime_close_capability.rs`** (new):
  - Per-process 32-byte base64url close capability registry: `register_owner_routed_session`, `unregister_owner_routed_session`, `is_owner_routed_session`, `publishable_runtime_close_capability`, `published_runtime_close_capability` (disabled when `GJC_LIFECYCLE_REQUEST_ID` is set).
- **`src/transport.rs`**:
  - Add `"session.revise"` to `OPERATIONS`.
- **`src/discovery.rs`**, **`src/owner.rs`**, **`src/run.rs`**:
  - Publish `ownerSessionClose: 1` in discovery JSON unless `GJC_SDK_TEST_BROKER_WITHOUT_OWNER_CLOSE=1`.
  - Add `require_published_discovery` check at startup (`#8120`) so a broker rejects retaining/serving when a successor already owns discovery.
  - `read_restart_intent`: return `Ok(None)` when file disappears (`ENOENT`) between check and open (`d2e90422`).
  - Record `refusalCode` and `spawnAttemptNonce` in `BrokerStartupExitRecord` (`reason: "startup-lock-refused"`) and `BrokerStartupFailureMarker` (`lockRefusalCode`, `spawnAttemptNonce`).
- **`src/dispatch.rs` & `src/ops_control.rs`**:
  - Add `session.revise` dispatch:
    - Validate input with `gjc_sdk::revision::normalize_sdk_revision_input`.
    - Require target session row to have `lifecycle_request_id.is_some()`; otherwise reject with `operation_prohibited` (`"Prompt revisions require a Broker-owned lifecycle session."`).
    - Forward `__gjcBrokerReviseCapability` to host control `session.revise`.
    - Strip/redact `__gjcBrokerReviseCapability` in `credential_free`.
  - Reject `body` field with `invalid_input` on all broker operations other than `session.revise`.
- **`src/ops_list.rs`**:
  - Strip `closeCapability` in `public_row`.
  - `spawn_owner_for_row`: validate registration-time canonical `endpointStateRootIdentity` against `resolve_equivalent_path(row.state_root)` (`#7958`/`#7967`).
- **`src/ledger.rs`**:
  - `has_unsettled_cleanup` (`#8144`): completed `lifecycleFiles` without `uncertainRetirement` are evictable during ledger eviction.
  - Pre-effect refusal allowlist (`#7756`): `PRE_EFFECT_REFUSAL_CODES = ["model_profile_registry_error", "unknown_model_profile"]`, `EFFECT_WITNESS_STATES = ["effect_started", "awaiting_ready", "terminal_uncertain"]`; preserve witness rows across compaction; allow `has_legacy_identity` to ignore proven pre-effect refusals.
  - `retry_refusal(identity)`: reset retryable `session.close` (`busy`) or pre-effect `session.delete` (`accepted` + `live_session`/`unavailable`) back to `accepted` without terminalizing the idempotency key.
  - Atomic `conflicts_with_key_holder` predicate inside `begin` under the ledger mutex.
  - Bounded regular-file descriptor reader (`O_NOFOLLOW | O_NONBLOCK`, size ≤ `MAX_BYTES`, +1 byte growth check) for `spawn-anchor-attestation.json` (`#7955`).
- **`src/startup_failure.rs`**:
  - Accept `code: "session_held"` (`SDK_STARTUP_SESSION_HELD_CODE`) with `details: {}` or `details: { holder: { surface, pid } }`.
  - Map `session_held` in `failure_response` to `code: "live_session"`, `details: { holder, endpoint: "unavailable" }`.
- **`src/lifecycle.rs` & `src/ops_lifecycle.rs`**:
  - `session.fork`: validate optional `sourceEntryId` (string ≤ 128 no ASCII control chars or `null`), include in `lifecycleTarget` and `launch_request`.
  - Reject `body` in `launchInput` and `read_session_lifecycle_launch_request`.
  - `session.close`:
    - Support `ifIdle: bool` (`#7540`/`#7687`); reject `ifIdle && (forceRetireStale || forceReleaseStaleWorktree)` with `invalid_input`.
    - Forward `ifIdle: true` to host; on host `busy`, call `ledger.retry_refusal` and return `busy`; never SIGTERM fallback when `ifIdle: true`.
    - Track `closeDispatched: bool` in `close_refused` details (`#8213`).
    - For spawn children with `ifIdle: true`, attempt host-first close and pass `idle_host_exited` proof to `ops_spawn::maybe_close_child`.
    - Multi-session owner in-place close (`#8161`): when `lifecycle_request_id.is_none()` and row carries `close_capability`, send `__gjcBrokerCloseCapability`, wait up to `OWNER_CLOSE_TIMEOUT_MS = 7_000` for unregistration + endpoint removal without requiring owner process exit, and never signal the owner PID.
  - Startup commit file `<stateRoot>/sdk/<id>.lifecycle.committed` (canonical JSON `{"effectMarkerSha256":...,"incarnation":...,"pid":...}`, no `.json` suffix): `write_startup_commit`, `has_startup_commit`, `remove_startup_commit`, `has_failure_evidence`, `has_readiness`.
  - Single-owner `session.resume` held-session wait & `session.delete` held-session refusal via pluggable `OwnershipProbe` trait (`OwnerProbeResult { Free, Held(SessionHolder), Uncertain }` + `handover_fence` budget wait; Wave 1 default `NoopOwnershipProbe`, Wave 2 wired to `gjc_session::ownership`).
  - POSIX scrubbed `.removing` artifact namespace completion in `session.delete` (`#7750`).
- **`src/spawn_authority.rs` & `src/ops_spawn.rs`**:
  - Add `endpointStateRootIdentity: Option<String>` on `SpawnAuthorityV1` (resolved with `std::fs::canonicalize`, no lexical fallback).
  - `spawn_owners_by_child` returns `SpawnOwnerRecord { owner_session_id, state_roots }` matched against canonical `row.state_root`.
  - Late spawn registration recheck (`#7964`/`#7977`/`#8199`): `SPAWN_LATE_REGISTRATION_RECHECK_MS = 20_000`, `SPAWN_LATE_RECHECK_PROBE_MS = 250`, `SpawnRegistrationMiss { Absent, Mismatch, Inconclusive, Unconfirmed }`, `await_late_spawn_host_verdict` checking `.lifecycle.committed`, readiness, owner alive, and absence of failure evidence; retain validated `observed_startup_failure` through promotion.
  - `maybe_close_child` accepts `idle_host_exited: Option<&IndexedSession>` for host-first `ifIdle` child close.

### 3.4 `gjc-coordinator`
- **`src/errors.rs`**:
  - Add `("legacy_lifecycle_ambiguous", "SDK broker refused lifecycle admission because legacy lifecycle history cannot prove this target is unrelated.")` to `PUBLIC_ERROR_MESSAGES` (70 → 71 entries).
  - Export `is_transient_delegate_authority_failure(&Value) -> bool` (`unavailable` | `legacy_lifecycle_ambiguous`) and `is_retirement_retryable(&Value) -> bool` (including `legacy_lifecycle_ambiguous`).

### 3.5 `gjc-bridge`, `gjc-discord`, `gjc-telegram`, `gjc-mobile`
- **`gjc-bridge/src/host.rs`**:
  - Update `snapshot_lost` to recognize upstream's owned temp root snapshot naming (`sdk_snapshots` alongside `/sdk/snapshots/` and `gjc-sdk-snapshots-`).
  - Preserve `HostError::Rejected { code: "live_session", .. }` cleanly and add helper `HostError::is_live_session()`.
  - Ensure inbound frames use `gjc-sdk`'s lone-surrogate-safe reader and optional `ping` keepalive helper.
- **`gjc-discord`, `gjc-telegram`, `gjc-mobile`**:
  - Verify compilation and error handling against updated `gjc-sdk` / `gjc-bridge` APIs; ensure `live_session` and `broker_unavailable` messages surface cleanly without panics; add targeted tests where applicable.

---

## 4. Wave 2 `gjc-cli` Module Specifications

Implemented after Wave 1 merge + worktree rebase:
1. **SDK Host (`gjc-cli/src/host*.rs`)**:
   - WebSocket `client_ping_pong` (`#8250`), `attachedClients` counter (`802e609e`), serialized frame fanout (`74ddac1e`).
   - `live_session` refusal with `details.holder` on all 16 declared held-session controls; `turn.prompt` held-session mapping to `live_session`.
   - `session.close` `ifIdle` + `busy` refusal + multi-session owner in-place close via `__gjcBrokerCloseCapability`.
   - `session.revise` via `__gjcBrokerReviseCapability` + exact session view restore without regeneration (`#7793`).
   - `PreflightAdmissionLedger`: `turn.result` reports `admitted` during preflight and definite `failed` (`receiptState: "missing"`) on rejection or requester-disconnect cancellation (`#7867`/`#7855` cancelled as `stopped`).
   - `ask.answer` (`C06`) bypassing ordered serialization chain (`#7757`); remote steer run SDK-origin indicator (`f80abe04`).
   - New query/control families:
     - `model.roles.get`, `model.role.set`, `model.select`, `model.profile.select`, `config.write` (with secret-key guard)
     - `operator.execute`, `operator.cancel`, `operator.read` (`#7737`)
     - `activity.{snapshot,detail,cancel,pause,resume,delete,acknowledge}` (`failureRevision` CAS `#7979`)
     - `mcp.{snapshot,suspend,resume,reconnect}` (credential redaction `#7975`, `live_session` on held session)
     - `btw.{open,submit,cancel,close,read}` (frozen side conversations with settlement ownership)
     - `composer.{catalog,complete}`, `session.info` (selected-session HUD)
     - `diff.{scopes,summary,file}` (`#7736` bounded frozen working-tree diffs)
     - Secure-local `auth.*` & `provider.*` (`#7733`, `#8188`–`#8191`, `#8236`, `#8267`, `#8285`) gated by `__sdkLocalGrant` + `SecureLocalGrantReplayFence`.
   - Host lifecycle: `.lifecycle.committed` write/withdraw, replacement-broker watchdog with work-lease exemption (`#7998`), user-level `APPEND_SYSTEM.md` regular-file discovery within startup cutoff (`#8122`), `SessionClaimSet` single-owner enforcement & handover (`gjc_session`).
2. **SDK CLI (`gjc-cli/src/sdk_*.rs`)**:
   - `--if-idle` on `session close` (`#7540`), `session revise` CLI validation (`#7746`).
   - `brokerLockRefusalFailure` diagnostic formatting, `closeDispatched` pre-send proof (`#8213`), `lifecycle_session_held` diagnostic, raw global `session.close` recovery guidance (`#7968`), `spawn-anchor-attestation` bounds/unsafe-agent-dir/restart notice (`#7955`/`#7966`).
3. **SDK MCP Server (`gjc-cli/src/subcmd/mcp_serve_sdk.rs`)**:
   - Lock-refusal error mapping using `broker_lock_refusal_api_message` (path-free, appending `" Spawned broker cleanup was not verified."` when cleanup is unverified, `96d5ccc0d`/`e036c5c2f`).
   - `is_session_lifecycle_mutation` excludes `session.revise`.
4. **Notifications Bus (`gjc-cli/src/notify.rs`, `gjc-cli/src/subcmd/notify.rs`)**:
   - `DAEMON_GENERATION = 237`, `CHAT_DAEMON_GENERATIONS = { discord: 93, slack: 100 }`.
   - `unhandled_rejection` stop cause (`#7890`), `live_session` operator formatting (`⏳ <msg>`), bounded completed cleanup receipts, topic registry dir creation, replay across retention gaps (`#7727`), identity-less grace topic resume (`#7870`), joined terminal release (`bc20419a`).
5. **ACP Broker Link (`gjc-cli/src/acp/{broker,link,rpc,progress_render,mod}.rs`)**:
   - Surface `BrokerLockRefusedError` / `refusalCode` and `cleanupUnverified` cleanly from `acp/broker.rs` to `acp/agent.rs`.
   - Support endpoint re-attachment when a session moves to another host process (single-owner step 6, `01bd003a76`).
   - Use lone-surrogate-safe JSON framing (`#7867`).

---

## 5. ACP Adapter Parity Notes (For `@ai-providers-lead`, per board `#13`)

`@ai-providers-lead` owns `gjc-cli/src/acp/{agent,mapper,prompt,session,state}.rs` in Wave 2. Key upstream ACP commits that interact with our SDK/broker/host layer:

1. **`#7728` (`eba5c02afb`) — Saved transcripts older than index retention in `session/list`**:
   - Explicitly reverted broker-wide augmentation; broker `session.list` stays index-only and no `session.load` broker op exists.
   - `acp/agent.rs` merges broker `session.list` rows with a read-only managed transcript scan (`SessionManager`) when `cwd` is scoped, deduplicating by session ID (preferring live/index rows), sorting by mtime descending, and paginating consistently across the merged snapshot. Resuming an old transcript uses ordinary `session.resume`.
2. **`#7867` / `#7872` (`7530b930c4`) — Survive session-host connection loss without dropping prompts**:
   - Host now reports `admitted` in `turn.result` during preflight (e.g. long pre-prompt compaction) and definite `failed` (`receiptState: "missing"`) on preflight rejection/cancellation; directed delivery drops only the rejected non-terminal progress frame and rewrites lone UTF-16 surrogate escapes to `\ufffd`.
   - `acp/agent.rs` / `acp/prompt.rs`: keep a prompt reported as `admitted`, `accepted`, or `in_flight`, re-read `turn.result` on inactivity while `admitted`, settle preflight rejections as definite failures, re-attach to the live host on attachment loss (returning typed `session_closed` instead of `not_found` if re-attach fails), and include the exact `clientRef` `turn.result` query in uncertain errors when no `commandId`/`turnId` exists yet.
3. **`#8122` (`2eb8121fcf`) — User-level `APPEND_SYSTEM.md` in ACP sessions**:
   - Handled on our SDK lifecycle host side (`discoverAppendSystemPromptFile` + `readAppendSystemPromptFile` regular-file-only inside startup `beforeCutoff` deadline; repo copies ignored). ACP `acp/agent.rs` needs no special work beyond passing through normal lifecycle session creation.
4. **Lock-refusal & Operator Message Preservation (`c2748818ea`, `96d5ccc0dd`, `e036c5c2f4`, `d8fd6f1b4b`)**:
   - `acp/broker.rs` (owned by `sdk-lead`) will preserve `refusalCode: Option<BrokerLockRefusalCode>` and `cleanupUnverified: bool` on broker startup failures with path-free `broker_lock_refusal_api_message(code)`.
   - `acp/agent.rs` (`acpRequestFailure`) must keep `message` / `data.code` / `data.details` unchanged and attach `data.operatorMessage` whenever an error carries operator text (e.g., `SessionHeldError` / managed persistence refusals, `d8fd6f1b4b`), and propagate lock-refusal wording + `" Spawned broker cleanup was not verified."` without exposing filesystem lock paths.
5. **Single-Owner Step 6 In-Place Re-Attach (`535c0d2035`..`a85ef6fcc9`)**:
   - When a session's endpoint moves to another process (handover), re-attach in place rather than failing; let explicit `close` win over in-place re-attach, skip recovery report once close begins (even before epoch advances), do not report a closed session as transport-loss re-attach failure, keep sessions whose re-attach fails (leaving temporary/retrying sessions untouched), and end in-place re-attach only when the saved session is truly gone.
6. **Additional ACP Fixes (`#7751`, `#8243`, `#8246`, `#8249`, `#8256`)**:
   - `#7751` (`30c9e511b7`): publish output of turns submitted via `_gjc/sdk/control`.
   - `#8243` (`58997343ba`): prevent tool-result fallback corruption, non-streamed text truncation, and dropped final reasoning summaries.
   - `#8246` (`496ea17a4c`): reuse matching-mode model catalog within thinking config updates.
   - `#8249` (`be026c0b9f`): preserve bounded permission comment and valid kind on reverse outcomes.
   - `#8256` (`071312eb3d`): stop refusing prompts the session host would run — reserve admission across host credential recheck, keep bare-role lookup errors unknown (omit availability rather than `false`), recheck session record & ownership after await.

---

## 6. Verification Plan

- **Wave 1 Gate**:
  - `CARGO_TARGET_DIR=/home/leesy/projects/gajae-rust/gjcn/target cargo test -p gjc-sdk -p gjc-sdk-state -p gjc-broker -p gjc-coordinator -p gjc-bridge -p gjc-discord -p gjc-telegram -p gjc-mobile`
  - `CARGO_TARGET_DIR=/home/leesy/projects/gajae-rust/gjcn/target cargo clippy -p gjc-sdk -p gjc-sdk-state -p gjc-broker -p gjc-coordinator -p gjc-bridge -p gjc-discord -p gjc-telegram -p gjc-mobile --all-targets`
  - Zero `unwrap()` / `expect()` / panicking slice indexing outside `#[cfg(test)]`.
  - Unit & integration tests for every new Wave 1 contract:
    - `gjc-sdk`: `replace_lone_surrogate_escapes` (BMP, astral pairs, lone high/low, escaped backslashes, byte-length preservation), full 48 new operation registry checks + `live_session`/`fast_lane`/`secure_local` sets, `normalize_sdk_revision_input` bounds & strict base64, `secure_local` key creation/sign/verify/replay-fence/expiry/tamper, `Client::ping` + `CAP_CLIENT_PING_PONG`, `BrokerDiscovery.owner_session_close`, case-insensitive runtime env scrubbing.
    - `gjc-sdk-state`: `observe_process_incarnation` & `observe_process` (alive/exited/zombie), `close_capability` stripping `processIncarnation` on owner-routed rows, `refresh_started_by`, `list_session_identities_for`.
    - `gjc-broker`: lock-refusal codes/nonce/path-free API messages, `ownerSessionClose: 1` & owner in-place close without killing owner PID, `session.revise` dispatch + capability redaction + non-lifecycle rejection + `body` rejection on other ops, `session.fork` `sourceEntryId`, `session.close` `ifIdle` + `busy` retryable reset + `closeDispatched` + spawn child host-first close, ledger completed-cleanup eviction (`#8144`) + pre-effect refusal allowlist (`#7756`) + bounded attestation descriptor (`#7955`), `.lifecycle.committed` + late spawn recheck (`#7964`/`#7977`/`#8199`) + `endpointStateRootIdentity` (`#7958`/`#7967`), `startup_failure` `session_held` → `live_session` with `holder`, `OwnershipProbe` held-session resume wait & retryable delete refusal, POSIX `.removing` scrubbed cleanup (`#7750`).
    - `gjc-coordinator`: `legacy_lifecycle_ambiguous` public message + `is_transient_delegate_authority_failure` + `is_retirement_retryable`.
    - `gjc-bridge`: `snapshot_lost` on `sdk_snapshots` + `live_session` error preservation.
- **Wave 2 Gate**:
  - Full workspace tests covering `gjc-cli` SDK/host/broker/notify/mcp/acp integration + `@verifier` review.
