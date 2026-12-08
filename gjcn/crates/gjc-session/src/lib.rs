//! 경로·세션 JSONL·설정·models.yml·인증 해석·시스템 프롬프트.
//!
//! 모듈별 미구현 목록은 각 모듈 문서 주석 맨 위에 있다. 크레이트 전체에서 공통으로 빠진 것:
//! 모델 캐시(`models.db`), 원격 모델 디스커버리,
//! 플러그인·스킬 로딩, 프로젝트 `.env` 신뢰 스냅샷, 규칙(rulebook) 로딩.

pub mod auth_store;
pub mod branch_summary;
pub mod canonical;
pub mod capability;
pub mod catalog;
pub mod claim_set;
pub mod cli_resolve;
pub mod default_models;
pub mod compaction;
pub mod configured_discovery;
pub mod context_files;
pub mod custom_profiles;
pub mod discovery;
pub mod doctor_owners;
pub mod evict;
pub mod file_lock;
pub mod handover;
pub mod history_storage;
pub mod managed_storage;
pub mod model_cache;
pub mod model_json;
pub mod model_manager;
mod descriptor_routers;
mod descriptor_special;
pub(crate) mod descriptor_google;
mod descriptor_vendors;
pub mod model_policy;
pub mod model_presets;
pub mod models;
pub mod models_schema;
pub mod owned_temp_root;
pub mod owners_report;
pub mod ownership;
pub mod ownership_stats;
pub mod paths;
pub mod profile_names;
pub mod prompt;
pub mod pruning;
pub mod rules;
pub mod tmux;
mod persist;
pub mod session;
pub mod settings;
pub mod settings_migrate;
pub mod settings_write;
pub mod sqlite_ro;
pub mod startup_auth;
pub mod streaming_output;
pub mod template;
pub mod usage_rank;
pub mod usage_fetch;
pub mod ttsr;
pub mod workspace_tree;

pub use canonical::{CanonicalRow, canonical_labels, canonical_rows, locale_compare};
pub use catalog::ListedModel;
pub use cli_resolve::CliPick;
pub use models::{CredentialEnv, ModelRegistry, ScopedModel, OAuthRefreshHook, set_oauth_refresh_hook, ParsedModels, Secret, UnsupportedModel, parse_models_yml, resolve_config_value};
pub use paths::Paths;
pub use prompt::{ContextFile, PromptInput, build_system_prompt, discover_context_files};
pub use claim_set::{
    ClaimRefusalError, ResolvedSessionOwnership, ScopedClaimRefusalError, SessionClaimAttempt,
    SessionClaimOutcome, SessionClaimSet, SessionClaimStatus, SessionOwnershipDecision,
    SessionReclaim, SessionReclaimStatus, SessionWriteWithoutClaimError, TransitionGuard,
    WriteCheckError, attempt_session_claim, claim_refusal, claims_under, probe_held_sessions,
    resolve_session_ownership, with_scoped_session_claim,
};
pub use handover::{
    SessionHandoverCheck, SessionHandoverTarget, check_session_handover, endpoint_incarnation,
    hand_over_session,
};
pub use managed_storage::{
    MANAGED_APPEND_IDENTITY_MISMATCH_OPERATOR_MESSAGE, MANAGED_TRANSCRIPT_LOCK_BUDGET,
    ManagedAppendIdentityMismatchError, ManagedCommittedMutationError, ManagedFileIdentity,
    ManagedWriteError, RESUME_REJECTED_OPERATOR_MESSAGE,
};
pub use ownership::holder::{
    ForkCommandOptions, SessionHeldError, SessionHeldWarning, SessionOwnerBaseSurface,
    SessionOwnerHolder, SessionOwnerHolderSummary, SessionOwnerSurface,
    session_held_fork_command, session_held_forked_notice, session_held_warning,
    session_owner_holder_marker, session_owner_holder_phrase, session_owner_holder_summary,
};
pub use ownership::mode::{
    DEFAULT_SESSION_OWNERSHIP_MODE, ProjectDotenvSnapshot, SESSION_OWNERSHIP_ENV,
    SESSION_OWNERSHIP_MODES, SessionOwnershipMode,
    drop_project_supplied_session_ownership_override, live_session_ownership_mode,
    live_session_ownership_mode_for, session_ownership_mode, session_ownership_mode_for,
    set_session_ownership_setting_source,
};
pub use ownership::operator_error::{OperatorError, compose_operator_message, find_operator_message};
pub use ownership::{
    ClaimRepeat, ClaimRequest, FailOpenReason, OWNER_PROTOCOL, OwnersDirectoryPresence,
    ProcessObservation, PruneOptions, SessionOwnerClaim, SessionOwnerClaimResult,
    SessionOwnerProbe, SessionOwnerRecordState, SessionOwnerSidecar, SessionOwnerSidecarState,
    SessionOwnersInventory, SessionOwnershipCounter, SessionOwnershipError, claim_session_owner,
    count_session_ownership_event, inspect_session_owners, note_session_ownership_fail_open,
    observe_process, persist_session_ownership_counters, probe_session_owner, probe_session_owners,
    prune_session_owner_sidecars, record_session_transcript, release_session_admissions,
    session_owner_key, session_owners_directory, session_ownership_counters,
    session_ownership_fail_open_notice, set_session_owner_gjc_version, set_session_owner_surface,
};
pub use session::{
    BOUNDED_RESUME_TRANSCRIPT_MAX_BYTES, CompactionInput, DisplayItem,
    EAGER_RESUME_TRANSCRIPT_MAX_BYTES, RunBoundFollowUp, RunBoundFollowUpQueue, SessionContext,
    SessionContextClearEvent, SessionEntry, SessionError, SessionInfo, SessionManager,
    bash_execution_to_llm, entries_to_messages, entry_assistant_credential_id,
    set_session_starred_on_disk_claimed,
};
pub use settings::{
    DEFAULT_BASH_OUTPUT_HEAD_BYTES_KB, DEFAULT_BASH_OUTPUT_TAIL_BYTES_KB,
    DEFAULT_FALLBACK_CONCURRENCY_WAIT_MS, GEMINI_WEB_SEARCH_DESCRIPTION,
    SESSION_OWNERSHIP_PATCH_REFUSAL, SESSION_OWNERSHIP_SETTINGS_NAMESPACE, SettingPatchIssue,
    Settings, WEB_SEARCH_PROVIDERS, is_session_ownership_settings_path, set_runtime_override,
    validate_setting_patch,
};
