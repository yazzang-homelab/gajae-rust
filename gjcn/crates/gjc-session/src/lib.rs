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
pub mod cli_resolve;
pub mod default_models;
pub mod compaction;
pub mod configured_discovery;
pub mod context_files;
pub mod custom_profiles;
pub mod discovery;
pub mod evict;
pub mod history_storage;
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
pub use session::{CompactionInput, DisplayItem, SessionContext, bash_execution_to_llm, SessionEntry, SessionError, SessionInfo, SessionManager, entries_to_messages};
pub use settings::{Settings, set_runtime_override};
