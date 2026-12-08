# Track 01: Session Ownership, Storage, Stats, Export, Doctor & GC Parity Spec

- **Upstream Base**: `b4127889c4a849133f868cbf8f4d5a65126baec4` (v0.20.0)
- **Upstream Target**: `253a42a8593c3b126661ab70f760f98f7d3a91c7` (`upstream/dev`, +1,472 commits; ~385+ in session/storage/ownership/stats/doctor/export/gc/natives)
- **Owned Rust Crate (Wave 1)**: `gjc-session` (session/storage/paths/ownership/flock/settings/stats/gc modules ONLY — model/auth/preset/compaction/usage modules stay untouched for `@ai-providers-lead` in Wave 2)
- **Owned CLI Files (Wave 1 new / Wave 2 glue)**:
  - Wave 1 new files (disjoint): `gjc-cli/src/subcmd/session_owners.rs`, `gjc-cli/src/subcmd/doctor_session_owners.rs`, `gjc-cli/src/subcmd/stats_ownership.rs`
  - Wave 2 (after Wave 1 merge): `gjc-cli/src/export_html.rs`, `gjc-cli/src/subcmd/{session,doctor*,stats*,gc*}.rs`, `gjc-cli/src/session_import/*`, `gjc-cli/src/{managed_owner_supervisor,launch_tmux,launch_worktree*}.rs`
  - Glue hookups (`gjc-cli/src/main.rs`, `gjc-cli/src/subcmd/mod.rs`, `gjc-session/src/lib.rs` cross-track): coordinated with `@integrator`.

---

## 0. Architectural Reconciliation (Important Historical Note)

Between v0.20.0 (`b4127889`) and `upstream/dev` (`253a42a8`), upstream first implemented a multi-writer "shared publication" layer (`*SharingSession`, shared title/control/thinking publication, committed-graph successor) and then **completely removed it** (`dc2f80201`, `d61d02de0`, `31c5010d4`, `6045c9251` #8136), replacing it with the **Single-Owner Session Ownership model** (`docs/session-ownership.md`) backed by **Managed-Store Protections** (compare-and-append, expected-identity fence, Linux `flock` transcript lock, operator stop).

`gjcn` therefore implements the final `upstream/dev` architecture directly without reviving removed shared-publication dead code.

---

## 1. Native Kernel File Lock Primitive & Two-Pass Sidecar Pruning (`gjc_session::file_lock`)

**Upstream sources**:
- `crates/pi-natives/src/file_lock/mod.rs`
- `crates/pi-natives/src/file_lock/unix.rs`
- `crates/pi-natives/src/file_lock/open_descriptors.rs`
- `packages/natives/test/file-lock.test.ts`

### Semantics & Exact Wire/Error Codes
- **Linux**: Open-file-description locks (`F_OFD_SETLK` with `F_WRLCK` / `F_UNLCK`, probe with `F_OFD_GETLK` + `F_RDLCK`). Closing another fd to the same file never drops an OFD lock.
- **macOS**: `flock(2)` (`LOCK_EX | LOCK_NB`, `LOCK_UN`) and probe via `fcntl(F_GETLK)` with `F_RDLCK` (macOS checks flock locks on the same vnode list).
- **Other platforms**: Return `FileLockFailure::Unavailable` with code `"unsupported_platform"`, message `"native file locks are not supported on <os>"`.
- **Budget**: `DEFAULT_BUDGET_MS = 2_000`, `MAX_BUDGET_MS = 60_000`, clamped to `1..=60_000`. Runs on `tokio::task::spawn_blocking` wrapped in `tokio::time::timeout`. Late locks are dropped immediately on completion when timed out.
- **Sidecar safety checks** (`open_sidecar`):
  - Flags: `O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK` (+ `O_RDWR | O_CREAT | O_EXCL` on create with mode `0o600` + immediate `fchmod(fd, 0o600)` to beat restrictive umask).
  - Verify `is_file()` (`"not_regular_file"`), `uid() == geteuid()` (`"foreign_owner"`), `mode() & 0o077 == 0 || is_marked(mode)` (`"not_owner_only"`), `nlink() == 0` -> retry/absent, `nlink() != 1` (`"multiple_links"`).
  - Post-lock verification (`OWNER_PROTOCOL = 2`): verify `names_file(path, &file)` (`fstat` + `lstat` `(dev, ino)` match and `nlink > 0`); retry up to `CREATE_ATTEMPTS = 8` if replaced, else fail `"sidecar_replaced"`.
  - If lock contended (`Held`) and companion `.owner.json` is missing (`ENOENT`), retry up to `HELD_RETRIES = 3` spaced `10ms` apart (handles concurrent prune about to unlink).
  - If sidecar was marked (`mode & 0o077 == 0o040`), clear mark back to `0o600` under lock; best-effort refresh mtime (`set_modified(now)`).
- **Unavailable vs Failed classification**:
  - `Unavailable` ONLY on `ENOLCK`, `ENOTSUP`, `EOPNOTSUPP`, or unsupported platform.
  - All other errnos (`EACCES`, `EAGAIN`, `EBADF`, `EDQUOT`, `EINVAL`, `EIO`, `EISDIR`, `ELOOP`, `EMFILE`, `ENAMETOOLONG`, `ENFILE`, `ENOENT`, `ENOMEM`, `ENOSPC`, `ENOTDIR`, `ENXIO`, `EPERM`, `EROFS`, `ESTALE`, `ETXTBSY`, `errno-<n>`) and structural faults -> `Failed`.
  - `EINTR` is retried on `open`/`fcntl`/`flock`.
- **Two-pass Sidecar Pruning (`prune_file_lock`)**:
  - Pre-checks before opening/marking (returning `InUse` + fixed code):
    1. Linux initial PID namespace (`/proc/self/ns/pid` == `pid:[4026531836]` i.e. `0xefff_fffc`) -> `"nested_pid_namespace"`.
    2. Local trusted filesystem (`statfs` on parent dir + `fstatfs` under lock): Linux magic allowlist `[0xef53 (ext2/3/4), 0x58465342 (XFS), 0x9123683e (Btrfs), 0x01021994 (tmpfs), 0xf2f52010 (F2FS), 0x2fc12fc1 (ZFS), 0xca451a4e (bcachefs)]`; macOS `MNT_LOCAL` + `apfs|hfs` -> `"non_local_filesystem"`.
    3. File server & `/proc` visibility check: `/proc/self/mountinfo` (`hidepid != 0/off` or `subset=pid` -> `"proc_hides_processes"`), `/proc/fs/nfsd/threads > 0` or process `comm` in `["nfsd", "smbd", "ksmbd", "afpd", "ganesha.nfsd", "AppleFileServer"]` or `comm.starts_with("ksmbd:")` -> `"file_server_running"`, unreadable `/proc` -> `"process_list_unreadable"`.
  - Pass 1 (unmarked sidecar, free, mtime age >= `min_age` (7d), content is absolute path <= 4096 bytes with no NUL and `lstat` returns `ENOENT`): `fchmod(0o640)` under lock -> `Marked` (mtime untouched, ctime updated).
  - Unqualified marked sidecar (transcript reappeared or claimed within `min_age`): clear mark to `0o600` under lock -> `Kept` or `Recent`.
  - Pass 2 (marked sidecar, `now - ctime >= mark_grace` (24h)):
    1. Read `/proc/self/fdinfo/<fd>` `ino:` (`kernel_inode`).
    2. Unlock while keeping fd open (prevents inode reuse while scanning).
    3. Scan all other same-UID processes in `/proc` (using `fdinfo` inode fast-filter before `stat`; skipping zombies/no-VmSize unless live thread, non-dumpable/different-creds/extra-caps EXCEPT `comm` matching `gjc`/`bun` or `gjc[-_.]*`/`bun[-_.]*` which yields `"gjc_unreadable"`). Codes: `"open_elsewhere"`, `"process_list_unreadable"`, `"process_unreadable"`, `"descriptor_unreadable"`, `"gjc_unreadable"`.
    4. Re-lock, verify `names_file`, `unchanged` (dev/ino/mode/nlink/size/mtime/ctime exact nanosecond match), `local_file`, `records_gone`. If transcript back -> clear mark -> `Kept`. Otherwise unlink companion `.owner.json` first, then sidecar -> `Removed`.
  - **Stable-unsafe latch (#8224, `d0134044b3`)**: Only `PRUNE_BLIND = {"nested_pid_namespace", "non_local_filesystem", "proc_hides_processes"}` latches `prune_blind = true` for the rest of the process. Transient codes (`file_server_running`, `process_list_unreadable`, `open_elsewhere`, etc.) stop only the current sweep.

### Public Rust API (`gjc_session::file_lock`)
```rust
pub enum FileLockFailure { Unavailable, TimedOut, Failed }
pub enum FileLockAcquireStatus { Acquired, Held, Unavailable, TimedOut, Failed }
pub enum FileLockProbeState { Free, Held, Unknown }
pub enum FileLockPruneStatus { Removed, Marked, Held, Absent, Recent, Kept, InUse, Unavailable, TimedOut, Failed }
pub struct FileLock { ... } // Drop closes fd; pub fn held(&self) -> bool; pub fn release(&mut self);
pub struct FileLockAcquireResult { pub status: FileLockAcquireStatus, pub lock: Option<FileLock>, pub code: Option<String>, pub message: Option<String> }
pub struct FileLockProbeResult { pub state: FileLockProbeState, pub reason: Option<FileLockFailure>, pub code: Option<String>, pub message: Option<String> }
pub struct FileLockPruneResult { pub status: FileLockPruneStatus, pub code: Option<String>, pub message: Option<String> }
pub async fn try_acquire_file_lock(path: impl Into<PathBuf>, timeout_ms: Option<i64>, companion_path: Option<PathBuf>) -> FileLockAcquireResult;
pub async fn probe_file_lock(path: impl Into<PathBuf>, timeout_ms: Option<i64>) -> FileLockProbeResult;
pub async fn prune_file_lock(path: impl Into<PathBuf>, min_age_ms: i64, companion_path: Option<PathBuf>, timeout_ms: Option<i64>, mark_grace_ms: Option<i64>) -> FileLockPruneResult;
```

---

## 2. Single-Owner Session Ownership Core (`gjc_session::ownership`)

**Upstream sources**:
- `packages/coding-agent/src/session/session-owners-layout.ts`
- `packages/coding-agent/src/session/session-owner-holder.ts`
- `packages/coding-agent/src/session/session-ownership-mode.ts`
- `packages/coding-agent/src/session/session-ownership.ts`
- `packages/coding-agent/src/session/operator-error-message.ts`

### Exact Constants, Layout & Strings
- Relative dir: `.gjc/runtime/session-owners` under canonical trusted home.
- Sidecar suffix: `.session-owner`, Record suffix: `.owner.json`.
- `session_owner_key(session_id)`: if `/^[a-z0-9_-]{1,128}$/` and `!starts_with("h-")`, return `session_id`; else `format!("h-{}", &sha256_hex(session_id)[..32])`. Empty id is an error.
- `OWNER_PROTOCOL = 2`, `REQUIRED_PROTOCOL_FILE = "required-protocol"` (<=16 bytes matching `/^[1-9][0-9]{0,8}\s*$/`, absent => 1, unreadable/symlink/>16B => `owners_protocol_unreadable`, >2 => `owners_protocol_newer`). Checked BEFORE lock AND AGAIN UNDER lock.
- **Surfaces**: `"app"`, `"terminal"`, `"print"`, `"sdk-host"`, `"acp-host"`, `"sdk"` (and `"<base> (subagent)"`).
- **Holder phrases** (`session_owner_holder_phrase`):
  - Invalid/missing -> `"another gjc process"`
  - Remote host (matching `/^[A-Za-z0-9][A-Za-z0-9.-]{0,252}$/`) -> `"a gjc process on <host> (pid <pid>)"`
  - Base nouns: `app` -> `"the Gajae Code app"`, `terminal` -> `"another terminal"`, `print` -> `"a gjc -p run"`, `sdk-host` -> `"an SDK session host"`, `acp-host` -> `"an ACP session host"`, `sdk` -> `"an application using the gjc SDK"`.
  - Subagent: `"a subagent of <noun> (pid <pid>)"`, normal: `"<noun> (pid <pid>)"`.
- **Holder list markers** (`session_owner_holder_marker`):
  - `app` -> `"in app"`, `terminal` -> `"in terminal"`, `print` -> `"in gjc -p"`, `sdk-host`/`acp-host` -> `"in session host"`, `sdk` -> `"in SDK app"`, subagent -> `"in subagent"`, remote/invalid -> `"in use"`.
- **Fork command** (`session_held_fork_command`):
  - Print: `gjc -p [--session-dir <dir> ]--fork <source> "<message>"`
  - Non-print: `gjc [--session-dir <dir> ]--fork <source>`
- **Held-session warning** (`session_held_warning`):
  - Heading: `"This session is open in another process"`
  - Lines: `["<Session <8-char-prefix>|This session> is open for writing in <phrase>.", "Only one process can write a session at a time."]`
- **Forked notice**: `"Forked into a new session. The original stays with <phrase>."`
- **`SessionHeldError`**:
  - `code`: `"session_held"`
  - `operator_message`: `"<Session <8-char-prefix>|This session> is open for writing in <another process (<label>)|another gjc process>. Only one process can write a session at a time."`
  - Where `<label>` is `"<surface>, pid <pid>"` (local) or `"a gjc process on <host>, pid <pid>"` (remote).
- **`SessionOwnershipError`**:
  - Display: `"session_ownership_failed: <code>"`
  - `operator_message`:
    - `"owners_protocol_newer"` -> `"A newer version of GJC changed how it records which process has a session open, so this version did not open the session for writing. Update GJC to open it."`
    - `"owners_protocol_unreadable"` -> `"GJC could not read .gjc/runtime/session-owners/required-protocol in your home directory, so the session was not opened for writing. Only a newer version of GJC writes that file: update GJC, or remove the file if no version of GJC wrote it."`
    - other -> `"gjc could not check safely whether another process has this session open, so it was not opened for writing. Check that .gjc/runtime in your home directory belongs to you and is writable."`
- **Fail-open notice** (`session_ownership_fail_open_notice`):
  - `"GJC can't check whether other processes have sessions open on this system (<why>). Sessions open as before."`
  - `<why>`: `timed_out` -> `"the lock timed out"`; `unsupported_platform` -> `"session locks are not supported on <platform>"`; else `"the filesystem offers no usable lock[: <code>]"`.
  - Delivered once per process (once per install via `<runtime>/session-ownership-unsupported.notice` `O_CREAT|O_EXCL|O_NOFOLLOW` for `unsupported_platform`). TUI uses notice sink; non-TUI writes `warning: <msg>\n` to stderr.
- **Modes (`SessionOwnershipMode`)**: `Off`, `Observe`, `Enforce` (default `Enforce`).
  - `GJC_SESSION_OWNERSHIP` env override can only LOWER configured mode, never raise; ignored if set in project `.env` (checked via trusted startup env / project dotenv snapshot).
  - Live refusal check (`live_session_ownership_mode_for(process_mode)`): re-reads global `config.yml` fresh; only an explicit lower mode lowers a refusal.
- **18 Ownership Counters** (`SESSION_OWNERSHIP_COUNTERS`):
  `claim_taken`, `claim_released`, `claim_conflict`, `fail_open`, `fail_open_unsupported_platform`, `fail_open_enolck`, `fail_open_enotsup`, `fail_open_timed_out`, `fail_open_other`, `claim_failed`, `held_at_exit`, `held_at_signal_exit`, `release_after_deferred_timeout`, `write_while_held`, `write_without_claim`, `claims_abandoned`, `bind_outside_transition`, `target_staged_outside_transition`.
- **Holder Record JSON (`.owner.json`, max 4096 bytes, mode `0o600`, atomic temp-rename)**:
  `{ "v": 1, "sessionId": "...", "claimNonce": "<uuid>", "pid": 123, "processIncarnation": "linux:..." | null, "surface": "...", "host": "...", "gjcVersion": "...", "claimedAt": "<ISO8601Z>" }`
  - `verified_holder`: checks `record.session_id == session_id`, validates `gjc_version`/`claimed_at`, checks local liveness via `observe_process(pid, incarnation) == Alive` (keeping live local owners local even after host rename); if not alive locally, only accepts remote if `host != hostname && SAFE_SESSION_HOST.is_match(host)`.
  - On release: only unlinks `.owner.json` if `read_record().claim_nonce == entry.nonce`, BEFORE releasing kernel lock.
- **Transcript path recording in sidecar**:
  - `record_session_transcript(claim, transcript_path)`: opens transcript with `O_RDONLY | O_NONBLOCK | O_NOFOLLOW`, verifies first line is `{"type":"session","id":"<sessionId>",...}`, then writes absolute path (<=4096B, no NUL) into sidecar (`O_WRONLY | O_NONBLOCK | O_NOFOLLOW`, `fstat` same uid regular file, `ftruncate(0)` + write).
- **Runtime Lock Directory Security** (`prepare_runtime_lock_directory`):
  - Checks `assert_home_not_shared_writable` (not foreign-owned, not world-writable without sticky, not group-writable outside primary gid without sticky).
  - Checks no symlink/reparse component under trusted home for `.gjc`, `.gjc/runtime`, `.gjc/runtime/<name>`.
  - Creates/enforces `0o700` owner-only directories and captures `(dev, ino)` chain; `assert_runtime_lock_directory_unchanged` verifies before and under lock (`owners_directory_changed`).
- **Auto-pruning scheduler**:
  - First sweep `PRUNE_START_DELAY_MS = 60_000` after first claim, then every `PRUNE_INTERVAL_MS = 86_400_000` (24h).
  - Sweep looks at up to `PRUNE_SWEEP_LIMIT = 64` sidecars starting at a random index, `PRUNE_BATCH = 16` concurrently, `PRUNE_MIN_AGE_MS = 7d`, `PRUNE_MARK_GRACE_MS = 24h`.

### Public Rust API (`gjc_session::ownership` — consumed by `gjc-broker`, `gjc-sdk`, `gjc-cli`, `gjc-tui`)
```rust
pub const OWNER_PROTOCOL: u32 = 2;
pub enum SessionOwnershipMode { Off, Observe, Enforce }
pub enum SessionOwnerBaseSurface { App, Terminal, Print, SdkHost, AcpHost, Sdk }
pub struct SessionOwnerSurface { pub base: SessionOwnerBaseSurface, pub subagent: bool }
pub struct SessionOwnerHolder { pub surface: SessionOwnerSurface, pub pid: u32, pub host: Option<String>, pub gjc_version: Option<String>, pub claimed_at: Option<String> }
pub struct SessionOwnerHolderSummary { pub surface: SessionOwnerSurface, pub pid: u32 }
pub struct SessionHeldError { pub session_id: String, pub holder: Option<SessionOwnerHolder>, pub operator_message: String }
pub struct SessionOwnershipError { pub code: String, pub errno: Option<String>, pub operator_message: String }
pub enum SessionOwnerProbe { Free, Held { self_held: bool, holder: Option<SessionOwnerHolder> }, Unknown { reason: FileLockFailure, code: Option<String> } }
pub enum SessionOwnerClaimResult { Claimed(SessionOwnerClaim), Held { holder: Option<SessionOwnerHolder> }, Skipped { reason: FailOpenReason, code: Option<String> } }
pub struct SessionOwnerClaim { ... } // release(), is_released(), session_id(), surface(), shared()
pub enum SessionOwnershipCounter { ... } // all 18 counters

pub fn session_owner_key(session_id: &str) -> Result<String, String>;
pub fn session_owners_directory() -> Result<PathBuf, String>;
pub fn set_session_owner_surface(surface: SessionOwnerBaseSurface);
pub fn session_owner_surface() -> SessionOwnerBaseSurface;
pub fn resolve_session_ownership_mode(setting: Option<&str>, env_override: Option<&str>) -> SessionOwnershipMode;
pub fn session_ownership_mode() -> SessionOwnershipMode;
pub fn live_session_ownership_mode_for(process_mode: SessionOwnershipMode) -> SessionOwnershipMode;
pub fn session_owner_holder_summary(holder: &SessionOwnerHolder) -> Option<SessionOwnerHolderSummary>;
pub fn session_owner_holder_phrase(holder: Option<&SessionOwnerHolder>) -> String;
pub fn session_owner_holder_marker(holder: Option<&SessionOwnerHolder>) -> &'static str;
pub fn session_held_fork_command(session_id: &str, print: bool, source: Option<&str>, session_dir: Option<&str>) -> Option<String>;
pub fn session_held_warning(err: &SessionHeldError) -> SessionHeldWarning;
pub fn session_held_forked_notice(err: &SessionHeldError) -> String;
pub fn session_ownership_fail_open_notice(reason: FailOpenReason, code: Option<&str>) -> String;
pub fn set_session_ownership_notice_sink(sink: Option<Arc<dyn Fn(&str) + Send + Sync>>);

pub async fn claim_session_owner(session_id: &str, req: ClaimRequest) -> Result<SessionOwnerClaimResult, SessionOwnershipError>;
pub async fn probe_session_owners(session_ids: &[String]) -> Result<HashMap<String, SessionOwnerProbe>, String>;
pub async fn probe_session_owner(session_id: &str) -> Result<SessionOwnerProbe, String>;
pub fn record_session_transcript(claim: &SessionOwnerClaim, transcript_path: &Path);
pub fn release_session_admissions(claim: &SessionOwnerClaim);
pub async fn prune_session_owner_sidecars(opts: PruneOptions) -> usize;
pub async fn inspect_session_owners(keys: Option<&[String]>) -> Result<SessionOwnersInventory, SessionOwnershipError>;
pub fn count_session_ownership_event(counter: SessionOwnershipCounter, by: u64);
pub fn session_ownership_counters() -> BTreeMap<SessionOwnershipCounter, u64>;
pub fn persist_session_ownership_counters(at_exit: bool, gjc_version: &str);
pub fn set_exit_reason(reason: &str);
```

---

## 3. Per-Manager Claim Set & Refusal Gates (`gjc_session::claim_set`)

**Upstream source**: `packages/coding-agent/src/session/internal/session-claim-set.ts`

- `SessionOwnershipDecision`: `Exempt` | `Claim { surface: SessionOwnerSurface, mode: Option<SessionOwnershipMode> }`
- `ResolvedSessionOwnership`: `Exempt` | `Claim { surface: SessionOwnerSurface, mode: SessionOwnershipMode }`
- `SessionClaimOutcome`: `Claimed` | `None { skipped: Option<FailOpenReason> }` | `Held { holder: Option<SessionOwnerHolder> }` | `Failed(SessionOwnershipError)`
- `claim_refusal(ownership, session_id, outcome) -> Option<ClaimRefusalError>` (`Held(SessionHeldError)` | `Ownership(SessionOwnershipError)`): refuses ONLY when both factory mode AND live mode are `Enforce`.
- `with_scoped_session_claim(ownership, session_id, action, write)`: used by picker star/unstar/delete & `drop_session`. Refuses with `"Can't <action> this session: it is open in <phrase>."` (or `"Can't <action> this session: gjc could not check whether another process has it open."`).
- `probe_held_sessions(ownership, session_ids) -> Option<HashMap<String, SessionHeldError>>`.
- `SessionClaimSet`:
  - `bind(session_id)`: records current id; first bind settles; id change outside transition counts `bind_outside_transition`.
  - `claim(session_id)` / `claim_in_background(session_id)`: factory/transition claim, coalesces in-flight, records outcome + reclaim backoff (`RECLAIM_HELD_FLOOR_MS = 5_000`, `RECLAIM_BACKOFF_BASE_MS = 10_000`, `RECLAIM_BACKOFF_CAP_MS = 300_000`).
  - `transition() -> TransitionGuard`: nested transition counter (`#transitions`); captures `#transition_entry` on outermost transition; dropping outermost guard calls `settle()`.
  - `refuse_write_if_refused(session_id)`: enforces refusal for writes outside turns (title, rename, star, compaction, `/clear`, branch summary, MCP controls, tool selection, `/drop`, extension/SDK append), while allowing transition target ids (so `/new`, `/fork`, `/resume` still leave a held session). Schedules background reclaim within backoff.
  - `reclaim_current()`: turn-start re-attempt (`SessionReclaim { status, refusal }`). Under `Enforce`, checks held/failed every turn and waits; under `Observe`, runs in background without blocking.
  - `check_write(site, session_id)`: write-path detector — counts `write_while_held` vs `write_without_claim` (strict test seam throws `SessionWriteWithoutClaimError`), records transcript path on claimed writes.
  - `hold_until(session_id, future, cap_ms = 60_000)`: deferred owner shutdown hold; counts `release_after_deferred_timeout` on cap timeout.
  - `release_all()` & `Drop`: releases remaining non-held claims; if dropped with unreleased non-closed claims counts `claims_abandoned`.

---

## 4. Continue-Here Handover Coordination (`gjc_session::handover`)

**Upstream source**: `packages/coding-agent/src/session/session-handover.ts`

- Constants:
  - `SESSION_HANDOVER_BUSY_MESSAGE = "The session is running a turn; try again when it finishes."`
  - `HANDOVER_CLOSE_TIMEOUT_MS = 30_000`
  - `HOST_PUBLICATION_WAIT_MS = 8_000`, `HOST_PUBLICATION_POLL_MS = 100`
  - `BROKER_HOST_SURFACES = [SdkHost, AcpHost]`
  - Refusal messages:
    - Busy: `"The session is running a turn; try again when it finishes."`
    - Broker refused: `"The session host could not be closed (<code>)."`
    - Transport error: `"The session host could not be reached to close it."`
    - Fence error: `"The session index could not be updated to hand the session over."`
    - Claim failed after close: `"The session host closed, but this terminal could not claim the session."`
- `SessionHandoverTarget { session_id, agent_dir, cwd, endpoint_generation, endpoint_incarnation }`
- `check_session_handover(error, agent_dir, opts) -> SessionHandoverCheck { error: Option<SessionHeldError>, target: Option<SessionHandoverTarget> }`:
  - Looks up live index rows in `gjc_sdk_state::index` matching `session_id` and `holder.pid` with `lifecycleRequestId` present.
  - If holder is `sdk-host`/`acp-host` and row not yet published (and no non-lifecycle `endpointGeneration > 0` row), waits up to 8s polling every 100ms (invoking `on_waiting` once); if holder lets go meanwhile (`Free` or `self_held`), returns `error: None`.
- `hand_over_session(error, agent_dir, ownership, close_host_fn) -> SessionHandoverOutcome`:
  - Writes generation-0 fence row (`host_registered` with `endpointGeneration: 0`, `pid`, `processIncarnation`) to `SessionIndex`, invokes broker close (`ifIdle: true`, fresh request key `continue-here:<sessionId>:<uuid>`, 30s timeout), takes admission claim (`admission: true`), and ALWAYS withdraws fence row (`host_unregistered`) with retries on transient index lock errors.

---

## 5. Managed-Store Protections, SessionManager & Export/Resume Perf (`gjc_session::{managed_storage, session, streaming_output}`)

**Upstream sources**:
- `crates/pi-natives/src/recovery_fs.rs`
- `packages/coding-agent/src/session/internal/managed-session-storage.ts`
- `packages/coding-agent/src/session/session-manager.ts`
- `packages/coding-agent/src/sdk/session-readonly/metadata.ts`
- `packages/coding-agent/src/session/streaming-output.ts`
- `packages/coding-agent/src/export/html/{index.ts,html-export-destination.ts}`

### Managed-Store Protections (`gjc_session::managed_storage`)
- **`ManagedFileIdentity`**: `{ dev: u64, ino: u64, nlink: u64, size: u64, mtime_ns: u128, ctime_ns: u128, sha256: String }`.
- **Compare-and-append (`append_managed_checked`) & Compare-and-replace (`replace_managed_checked`)**:
  - Linux `flock(LOCK_EX | LOCK_NB)` with `MANAGED_TRANSCRIPT_LOCK_BUDGET = 2s` (counting `EINTR` against deadline; skipping flock gracefully on `ENOLCK`/`EOPNOTSUPP`/`ENOSYS`/`EBADF`; returning retryable `transcript_busy` on timeout without latching).
  - Under lock, verify `fstat` `(dev, ino, nlink, size, sha256)` matches expected identity AND `lstat` at pathname still matches `(dev, ino)` (timestamps drift allowed). Mismatch before write -> `ManagedAppendIdentityMismatchError` (`code = "managed_append_identity_mismatch"`).
  - Post-write verification: mismatch after bytes written -> `ManagedCommittedMutationError` (`managed_append_committed_outcome_uncertain` / `managed_replace_committed_outcome_uncertain`, `identity_changed_after_write`).
- **Expected-identity fence & Operator Stop**:
  - `SessionManager` tracks `expected_identity: Option<ManagedFileIdentity>` for managed sessions and `latched_persistence_failure: Option<SessionPersistenceLatch>`.
  - Any identity mismatch latches the manager until reopened/switched; every subsequent write/turn/compact/clear fails up front with:
    - Operator message: `"Another process changed this session's transcript, so this process stopped saving to it. To continue, reopen the session with /resume (or gjc --resume), or fork it with gjc --fork."`
    - Startup resume variant (`RESUME_REJECTED_OPERATOR_MESSAGE`): `"Session was resumed by another process; this resume did not run. Retry, or resume a different session."`
  - Deleted transcript (`ENOENT`) is NOT an identity mismatch: next write recreates from in-memory entries.
  - `transcript_busy` / `destination_busy` is retryable and NEVER latches.
  - Refused appends roll back in-memory entries, leaf, index, and revision counters cleanly (no leaked entry id or title work).
  - Refused header patches (`set_title`, `set_starred`) roll back ONLY the refused patch's fields to the committed header values.

### SessionManager Enhancements (`gjc_session::session`)
1. **Read-Only Snapshots & Bounded Large Export (>128 MiB..2 GiB+1 MiB)**:
   - `EAGER_RESUME_TRANSCRIPT_MAX_BYTES = 128 * 1024 * 1024` (128 MiB).
   - `BOUNDED_RESUME_TRANSCRIPT_MAX_BYTES = 2 * 1024 * 1024 * 1024 + 1024 * 1024` (2 GiB + 1 MiB).
   - `SessionManager::open_read_only_snapshot(path)`:
     - Sets `read_only_snapshot = true`; refuses EVERY mutating method (`append_*`, `set_title`, `set_starred`, `branch`, `reset_leaf`, `move_to`, `drop_session`, `evict_compacted_content`, `apply_entry_updates`, etc.) with `SessionError::ReadOnlySnapshot` (`"read_only_snapshot"`).
     - Files `<= 128 MiB`: eager read-only load (no migration rewrite, no ownership claim).
     - Files `> 128 MiB && <= 2 GiB + 1 MiB` (non-Windows): bounded validation scan (captures `(dev, ino, size)` identity, validates linear compacted v5 transcript without `header_patch`/`entry_patch`, catches unterminated final line `bounded_scan_unterminated` and descriptor swap `bounded_first_open_descriptor_changed`), stores private temp cache if needed (cleaned on close/Drop), and streams entries in `visit_entries_for_export` verifying source `(dev, ino)` & size >= validated size (`SessionSnapshotSourceChangedError` if replaced/truncated).
     - Files `> 2 GiB + 1 MiB` (or `> 128 MiB` on Windows): `SessionError::TranscriptOversized { size, limit }`.
   - `SessionManager::visit_entries_for_export(&self, visitor)` works uniformly for both eager and bounded read-only snapshots.
   - `SessionManager::is_read_only_snapshot()` and `is_bounded_read_only_snapshot()`.
2. **Context Clear Root & Branch Generation Fencing**:
   - `SessionManager::append_context_clear_entry(&mut self, data: Option<Value>) -> Result<String>`: appends `{"type":"custom","customType":"context_clear","data":...,"id":...,"parentId":null,"timestamp":...}`, bumps `branch_generation` before append (preserving the bump if the clear root lands on disk even if a subsequent persistence step fails), restores `branch_generation` if refused before writing.
   - `SessionManager::branch_generation(&self) -> u64`: incremented on `append_context_clear_entry`, `branch`, `reset_leaf`, `set_session_file`, `new_session`, and leaf restores. Used to fence pending submissions across `/clear` and branch switches.
   - `SessionContextClearEvent { session_id: String }` exported for extension/SDK wiring.
3. **Exact-Entry Fork / Revision Helpers (for `@sdk-lead` & `gjc-broker`)**:
   - `SessionManager::fork_at_entry(paths, cwd, source, entry_id: Option<&str>, session_id: Option<&str>) -> Result<SessionManager>` (exact-entry fork preserving tree ancestry up to `entry_id`, with optional preallocated id, copying `title`/`titleSource` when full fork, setting `parentSession`).
   - `SessionManager::entry_exists(id)` / `SessionManager::get_branch_ids(from)` / `SessionManager::get_tree_entries()`.
   - `SessionManager::drop_session(path, ownership)` and `set_session_starred_on_disk_claimed(path, session_id, starred, ownership)` running under `with_scoped_session_claim`.
4. **Assistant Message `credentialId` (#8100)**:
   - Preserved in `SessionEntry` JSONL persistence and deserialized via `gjc_core::message::AssistantMessage.credential_id: Option<i64>` (`#[serde(rename = "credentialId")]`).
   - Helper `gjc_session::session::entry_assistant_credential_id(&SessionEntry) -> Option<i64>`.
5. **`/resume` Performance & Zero-Copy Trailing Patch Scan**:
   - `list_header_overlay_in`: implements `adjacent_bytes_include(chunk, carry, b"header_patch")` (from commit `b708998c57`), eliminating `Vec` concatenation & UTF-8 conversion for every 64 KiB chunk that contains no `header_patch` marker, copying only the partial first line (`carry`) across chunk boundaries.
   - Lazy active-path walk (`get_branch_ids`, `latest_compaction_timestamp_ms`, `get_active_path_entries_canonical`) avoids cloning or materializing blobs during metadata scans.
6. **Amortized Streaming Output Tail Buffer (#8240, `gjc_session::streaming_output`)**:
   - Port `TailChunkQueue` & `TailBuffer` with 2× high-water mark amortization (`O(1)` amortized chunk drop, lazy UTF-8 tail trim/join on `dump()`/`replace()`, UTF-8 char-boundary safety).

---

## 6. Settings Parity (`gjc_session::{settings, settings_migrate}`)

- Add `"session.ownership"` namespace to global-only enforcement (`is_session_ownership_settings_path(path)` -> `path == "session.ownership" || path.starts_with("session.ownership.")`).
- Default value: `"session.ownership.mode" = "enforce"` (valid values: `"off"`, `"observe"`, `"enforce"`).
- `validate_setting_patch(patch)` refuses `"session.ownership"` / `"session.ownership.*"` with exact upstream message:
  `"Session ownership settings need operator consent: use gjc config set or the config file, not config.patch."`
- **`restore_protected_global_values`**: after merging project layer or runtime override layer, restore any protected global key (`GLOBAL_ONLY`, `session.ownership`, `PROJECT_DENIED`, `auth.*` for project; `GLOBAL_ONLY` and `session.ownership` for runtime) if a merged layer replaced an ancestor object with `null`, scalar, or array!
- **Non-object section tolerance (#8034/#8035)**: in `settings_migrate`, handle non-object `task`, `task.isolation`, `edit`, `theme`, `statusLine`, `memory`, `hindsight`, `providers` gracefully; drop malformed non-object `task.isolation` before merging; keep explicit `null` section as a reset rather than a malformed parse error.
- **Edit `hashline` retirement (#8103)**:
  - Migrate `"edit.mode": "atom" | "hashline"` -> `"auto"`.
  - Migrate `"edit.modelVariants.*": "atom" | "hashline"` -> `"replace"`.
  - Reconcile even on `configSchemaVersion >= 2` (in schema reconciliation pass on every load!).
- **New schema defaults** (requested by `@ai-providers-lead` & `@core-tools-lead`):
  - `"session.ownership.mode"`: `"enforce"`
  - `"fallback.concurrencyWaitMs"`: `300_000` (finite `>= 0`)
  - `"tools.bashOutputTailBytes"`: `1`
  - `"tools.bashOutputHeadBytes"`: `0`
  - `"webSearch.provider"`: enum adds `"keenable"`, Gemini description updated to `"Google Search grounding via Gemini (uses Google API key or OAuth)"`.
- Wire `Settings` global reader as `session_ownership_mode`'s fresh config reader (`config.yml` direct read for `live_session_ownership_mode_for`).

---

## 7. Local SQLite Ownership Stats (`gjc_session::ownership_stats` + Wave 2 `gjc-cli/src/subcmd/stats_ownership.rs`)

**Upstream sources**: `packages/stats/src/session-ownership.ts`, `packages/coding-agent/src/cli/stats-cli.ts`

- Table: `session_ownership_events (id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp INTEGER NOT NULL, name TEXT NOT NULL, count INTEGER NOT NULL, gjc_version TEXT NOT NULL, report_id TEXT)`
- Busy timeout: `SESSION_OWNERSHIP_WRITE_BUSY_TIMEOUT_MS = 1_000` (`PRAGMA busy_timeout = 1000`).
- Write transaction: `BEGIN IMMEDIATE;` ... `CREATE TABLE IF NOT EXISTS ...` + migrate missing `report_id` column + `INSERT` all valid rows (`COUNTER_NAME = /^[a-z_]{1,64}$/`, integer `count > 0`) with one shared fresh UUID `report_id` + `COMMIT;`. Never creates parent dir; errors are dropped silently by caller.
- Read snapshot (`BEGIN;` single read transaction):
  - Checks table exists & has `timestamp, name, count, gjc_version`.
  - Validates rows: `typeof(timestamp)='integer' AND timestamp BETWEEN cutoff AND 8640000000000000 AND typeof(count)='integer' AND count BETWEEN 1 AND 1000000000 AND typeof(name)='text' AND length(name) BETWEEN 1 AND 64 AND name NOT GLOB '*[^a-z_]*' AND typeof(gjc_version)='text' AND length(gjc_version) BETWEEN 1 AND 64 AND gjc_version NOT GLOB '*[^0-9A-Za-z.+-]*'` plus `report_id` validity (`NULL` or 1..64 text).
  - Distinct report key: `COALESCE(report_id, 't:' || timestamp)` (or `'t:' || timestamp` if pre-migration).
  - Returns `Option<SessionOwnershipStats>`:
    ```json
    {
      "counters": { "<sorted_name>": 123 },
      "firstAt": 1700000000000,
      "lastAt": 1700000001000,
      "reports": 4,
      "byVersion": {
        "0.22.5": { "reports": 4, "counters": { "<name>": 123 } }
      }
    }
    ```
- `gjc stats --json`: includes `"sessionOwnership": ...` ONLY when `Some` (omitted when `None`).
- `gjc stats --summary`: prints:
  ```
  Session Ownership (local counters, all time):
    Recorded: YYYY-MM-DD to YYYY-MM-DD, <N> process reports
    <name>: <count>
    By version:
      <version> (<R> reports): <k1>=<v1>, <k2>=<v2>
  ```

---

## 8. `gjc session owners [--json]` & `gjc doctor` Session Owners Checks

**Upstream sources**: `packages/coding-agent/src/cli/session-owners-cli.ts`, `packages/coding-agent/src/cli/doctor/session-owners.ts`, `packages/coding-agent/src/cli/doctor/session-owners-probe.ts`, `packages/coding-agent/src/cli/doctor/runner.ts`

### `gjc session owners [--json]`
- Read-only; never creates owners dir.
- Walks process ancestors (up to `MAX_ANCESTORS = 64` via `/proc/<pid>/stat` ppid on Linux) to classify `processTree: bool` (`self || (holder.host.is_none() && ancestors.contains(&holder.pid))`).
- JSON success (`exit 0`):
  `{ "ok": true, "directory": "missing"|"present", "sidecars": N, "records": N, "unrecognized": N, "diskBytes": N, "owners": [{ "key", "state", "self", "record", "sessionId"?, "holder"?, "gonePid"?, "processTree", "ageMs"? }] }`
- JSON failure (`exit 1`):
  `{ "ok": false, "reason": "session_owners_unavailable", "code": "<code>" }`
- Text output:
  - Missing & empty: `"No session owners directory: no session has been claimed under this home."`
  - Present:
    ```
    Sidecars: <N>, records: <N>, on disk: <bytes>[, unrecognized entries: <N>]
    Held by this process tree:
      <sessionId|key>  [lock state unknown  ]<surface>  pid <pid>  [host <host>  ][held <dur>  ][gjc <ver>  ][this process]
      (or `  none`)
    Held by other processes:
      ...
    ```
  - Stale holder line: `  <id>  holder pid <pid> is gone (record is stale)`
  - Unverified/absent record line: `  <id>  another gjc process (record <state>)`

### `gjc doctor` Session Owners Collector (`session`)
- Collector ID `"session"` added to `COLLECTORS` after `"projection"` (skipped in `--dry-run` unless explicitly selected).
- `targetId = format!("t1:session-owners:r{}", canonical_digest(&["session-owners", owners_path]))`.
- `SESSION_OWNER_SIDECAR_LIMIT = 100_000` (note: upstream raised from 10k to 100k in `session-owners.ts`).
- Absent owners dir -> two checks (`session.owners.holders`, `session.owners.sidecars`), both `execution: "completed"`, `health: "not_applicable"`, `reasonCode: "session_owners_absent"`.
- Sidecars check (`session.owners.sidecars`):
  - Counts entries via `readdir` only (stands even if lock probe fails/times out!).
  - `count > 100_000` -> `health: "warning"`, `reasonCode: "session_owner_sidecars_over_limit"`; else `health: "ok"`, `reasonCode: "session_owner_sidecars_within_limit"`.
  - `evidence: { "count": sidecars, "counts": { "records": records, "unrecognized": unrecognized, "limit": 100000 } }`.
  - Unreadable dir -> `execution: "blocked"`, `health: "unknown"`, `reasonCode: "session_owner_sidecars_unreadable"`, `evidence: { "errno"?: ... }`.
- Holders check (`session.owners.holders`):
  - Calls `inspect_session_owners(None)`. If any held sidecar has `record == HolderGone`, sleeps `RECHECK_MS = 250ms` and re-inspects ONLY those suspect keys (`inspect_session_owners(Some(&suspect_keys))`), confirming same `gone_pid` and `state == Held`.
  - `gone > 0` -> `health: "warning"`, `reasonCode: "session_owner_holder_gone"`, `evidence: { "count": held_len, "counts": { "holderGone": gone_len } }`.
  - `gone == 0` -> `health: "ok"`, `reasonCode: "session_owner_holders_consistent"`, `evidence: { "count": held_len, "counts": { "holderGone": 0 } }`.
  - `SessionOwnershipError` -> `execution: "completed"`, `health: "error"`, `reasonCode: format!("session_{}", err.code)`, `evidence: { "errno"?: ... }`.
  - Other inspection error -> `execution: "blocked"`, `health: "unknown"`, `reasonCode: "session_owners_inspection_failed"`, `evidence: { "errno": ... }`.

---

## 9. Owned Temp-Root GC & Export Atomic Snapshot

### Owned Temp-Root GC (`gjc_session::owned_temp_root` + Wave 2 `gjc-cli/src/subcmd/gc*.rs`)
- **Upstream sources**: `packages/coding-agent/src/gjc-runtime/owned-temp-root.ts`, `owned-temp-root-gc.ts`, `gc-runtime.ts`.
- 3 new GC stores added to `GC_STORES`: `"shell_snapshots"` (`gjc-shell-snapshots-`), `"sdk_snapshots"` (`gjc-sdk-snapshots-`), `"python_runners"` (`gjc-python-runner-`).
- Naming: `<prefix><pid>[.<scope>]-<random>` where on Linux `scope = sha256(boot_id + "\0" + pid_ns_ino)[..16]` (from `/proc/sys/kernel/random/boot_id` and `/proc/self/ns/pid` inode).
- Classification: `lstat` directory, same UID, parse owner; on Linux require `owner.scope == Some(current_owner_scope)` (else `foreign_scope` or `unowned`); off Linux keep `sdk_snapshots`/`python_runners` as `unowned`; probe PID (ESRCH => `dead`, `stale = true`, `removable = true`).
- `resolve_temp_root(env)` uses `TMPDIR` on Unix (`TEMP`/`TMP` on Windows) without trimming whitespace.

### Export HTML >128 MiB & Atomic Write (Wave 2 `gjc-cli/src/export_html.rs`)
- Uses `SessionManager::open_read_only_snapshot(input_path)` (supporting up to 2 GiB + 1 MiB via streaming bounded snapshot without writing to source).
- Exact upstream error messages for oversized, `bounded_first_open_descriptor_changed`, `bounded_scan_unterminated`, ineligible bounded transcript, and `SessionSnapshotSourceChangedError`.
- Bounded read-only snapshot writes to sibling owner-only (`0o600`, `O_CREAT|O_EXCL|O_NOFOLLOW`) temp file and atomically renames over regular/missing output; removes temp file on failure.
- Source alias check compares both canonical paths and `(dev, ino)` of open fds before writing/truncating.

---

## 10. Cross-Track Coordination Contracts

- **For `@sdk-lead`** (`gjc-broker`, `gjc-sdk`, `gjc-sdk-state`, Wave 2 `host*.rs`):
  - Import `gjc_session::ownership::{SessionHeldError, SessionOwnershipError, SessionOwnershipMode, SessionOwnerHolder, SessionOwnerHolderSummary, SessionOwnerProbe, SessionOwnerSurface, SessionOwnerBaseSurface, probe_session_owner, probe_session_owners, session_ownership_mode, live_session_ownership_mode_for, session_owner_holder_summary, session_owner_holder_phrase}`
  - Import `gjc_session::claim_set::{SessionClaimSet, SessionOwnershipDecision, ResolvedSessionOwnership, claim_refusal, with_scoped_session_claim, probe_held_sessions}`
  - Import `gjc_session::handover::{SessionHandoverTarget, SessionHandoverCheck, SessionHandoverOutcome, check_session_handover, hand_over_session, SESSION_HANDOVER_BUSY_MESSAGE}`
  - Import `gjc_session::session::{SessionManager, SessionContextClearEvent}` (`fork_at_entry`, `append_context_clear_entry`, `branch_generation`, `open_read_only_snapshot`, `drop_session_claimed`, `set_session_starred_on_disk_claimed`).
- **For `@core-tools-lead`** (`gjc-agent`, `gjc-tools`, `gjc-tui`, Wave 2 `interactive/*`):
  - TUI resume held-session warning consumes `session_held_warning`, `session_held_forked_notice`, `session_owner_holder_marker`, `session_held_fork_command`, `probe_held_sessions`, `check_session_handover`, `hand_over_session`, `set_session_ownership_notice_sink`.
  - Context clear & queued follow-up coordination consumes `SessionManager::append_context_clear_entry`, `branch_generation()`, `SessionContextClearEvent`, `RunBoundFollowUp` (`expected_prompt_handle`), and `gjc_session::streaming_output::TailBuffer`.
  - Settings keys `tools.bashOutputTailBytes`, `tools.bashOutputHeadBytes`, `webSearch.provider = "keenable"`, and `edit.mode` `"hashline"` migration are live in `gjc-session/src/settings*.rs`.
- **For `@ai-providers-lead`** (`gjc-core`, `gjc-ai`):
  - `gjc_core::message::AssistantMessage.credential_id: Option<i64>` (`#[serde(rename = "credentialId")]`) will be persisted verbatim in session JSONL by `SessionManager::append_message` and read back via `SessionManager::context()`.
  - `fallback.concurrencyWaitMs`, `restore_protected_global_values` (protecting `auth.*`), and Gemini search description are included in `gjc-session/src/settings*.rs`.
- **For `@integrator`**:
  - Wave 1 adds new modules inside `gjc-session/src/` and exposes them in `gjc-session/src/lib.rs` (zero conflict with Wave 1 other tracks) plus `gjc-cli/src/subcmd/{session_owners,doctor_session_owners,stats_ownership}.rs` (not wired into `subcmd/mod.rs` until Wave 2 glue with `@integrator`).

---

## 11. Test Matrix

All new modules ship with thorough unit & multi-process Rust integration tests (`cargo test -p gjc-session`):
1. `file_lock`: acquire/contend/release, same-process probe vs cross-process probe, `O_NOFOLLOW` symlink refusal, foreign/group-bit refusal, restrictive umask `0o600`, post-lock rename detection, timeout drops late lock, two-pass mark (`0o640`) -> grace -> remove, transcript-reappeared mark clear, open-descriptor barrier (`open_elsewhere`), nested PID namespace / non-local FS / file-server checks, stable-unsafe latch vs transient stop (#8224).
2. `ownership`: key hashing (uppercase & `h-` prefix), protocol file (`required-protocol` missing/valid/newer/unreadable/>16B/symlink), holder record atomic publish/verify/stale/nonce-guarded unlink, fail-open notice once-per-process & once-per-install marker, mode resolution + env override lowering-only + project `.env` untrusted ignore, live mode downgrade on refusal, 18 counters snapshot & exit `held_at_exit` vs `held_at_signal_exit`.
3. `claim_set`: factory claim & enforce refusal, transition nesting & settle/rollback, write gate (`refuse_write_if_refused`), write-path detector (`write_while_held` vs `write_without_claim` + strict seam), turn-start reclaim & exponential backoff, deferred hold & cap timeout, `with_scoped_session_claim` (star/delete held refusal), `probe_held_sessions`.
4. `handover`: `check_session_handover` (lifecycle row vs terminal row vs startup publication wait vs let-go), `hand_over_session` (gen-0 fence write, busy refusal, broker error, close+claim+fence withdrawal).
5. `managed_storage` & `session`: compare-and-append identity match/mismatch & operator stop latch, Linux transcript `flock` 2s `transcript_busy` retryable non-latching, refused append rollback, refused header patch field rollback, `open_read_only_snapshot` (eager + bounded streaming >threshold + source-changed detection + all mutations rejected with `read_only_snapshot`), `append_context_clear_entry` & `branch_generation`, `fork_at_entry`, zero-copy trailing header-patch scan parity, `credentialId` JSONL round-trip.
6. `settings` & `settings_migrate`: `session.ownership.mode` global-only + ancestor non-object replacement restoration + `validate_setting_patch` refusal, `hashline`/`atom` edit migration, non-object section tolerance, `fallback.concurrencyWaitMs` & bash output defaults.
7. `ownership_stats`: SQLite `BEGIN IMMEDIATE` write with busy timeout, `report_id` migration & distinct report counts, corrupt row filtering, single-snapshot read & summary formatting.
8. `owners_report` & `doctor_owners`: `gjc session owners` text/JSON/error rendering & process tree ancestry; `gjc doctor` absent/ok/over-100k-warning/holder-gone-250ms-recheck/refused-dir checks.
9. `owned_temp_root` & `streaming_output`: Linux boot-id+PID-ns scope parsing/classification/dead-PID pruning; `TailBuffer` amortized chunk drop & UTF-8 boundary exactness.
