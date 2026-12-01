# gjc-sdk-state 진행 기록 (S1 공유 SDK 상태층)

원본 근거 경로: `U/` = `upstream/packages/coding-agent/src/`.

## 만든 것
- `src/js.rs`: JS `Number#toString`·`JSON.stringify` 서식. 정확한 동률(예: 1794375766196.53125)은 짝수 쪽을 고른다(Rust `{:e}`는 올림이라 달랐다. 운영 색인 스냅샷의 `endpointMtimeMs` 두 줄이 체크섬 불일치로 "invalid snapshot"이 되던 원인. 이 수정으로 gjcn `gc --json`도 운영 사본에서 healthy가 된다).
- `src/process.rs`: pid 생존·`/proc/<pid>/stat` incarnation(`linux:<ticks>`)·`ps -o lstart=`(LC_ALL=C TZ=UTC) 시작 시각.
- `src/host_identity.rs`: `config/machine-identity.ts`(HMAC v2 호스트 id, 설치 비밀 0600), `lock-host-identity.ts`(`broker_lock_host_identity`: `<agentDir>/sdk` 루트, 레거시 id를 previousOwnerHostIds로). `gjc-cli/src/sidecar/lock.rs`의 `installation_host_id`·`hex`는 이 크레이트 재노출로 바꿨다.
- `src/file_lock.rs`: `U/config/file-lock.ts` Linux 이식.
  - 옮김: 기본 옵션(staleMs 10_000·retries 50·retryDelay 100, `DEFAULT_OPTIONS`), 색인용 옵션(600회·100ms, session-index.ts ~821-835), `<file>.lock/` 디렉터리와 `info` JSON(키 순서 pid·start_time·start_time_format·process_incarnation·timestamp·owner_token·owner_host_id), staging 디렉터리 이름·발행·고아 청소, 제거 전환(`<lock>.removing`+`.removing.owner` 기록, 64KB 상한, 고아 15_000ms = 10_000 grace + 5_000 adoption buffer, file-lock.ts 160-194), 죽은 소유자·다른 호스트·이전 호스트 id·pid 재사용(incarnation 불일치) 회수(`staleLockSnapshot` 2772-2810, `lockRecordIsForeignHost` ~2660), 해제 재시도(20회×25ms), `acquireFileLock` 3617, `withFileLock` 3875.
  - 제거 경로: pi-natives `exact_remove_directory_tree_with_mode`(path_identity.rs 8710)의 POSIX 동작(no-replace rename → 스크럽 → 트리 삭제 → 기록 정리)을 `rename_noreplace`(renameat2, 실패 시 mkdir 폴백)로 옮겼다.
  - 건너뜀: Windows·darwin 분기, 중단 신호·콜백·테스트 훅, 프로세스 내 비동기 큐(전부 동기 블로킹; 비동기 호출자는 `spawn_blocking`).
- `src/generation.rs`: `allocateSessionEventGeneration`(session-index.ts 1193). `<agent>/sdk/event-generations/<sha256(sessionId)>.json` = `{"version":1,"sessionId":..,"generation":N}\n`, `next = max(고수위+1, floor, 1)`, 잠금 아래. 읽을 수 없는 기록은 0이 아니라 오류.
- `src/index.rs`: `session-index.ts` 이식.
  - 체크섬 299-300, `isValidSnapshot` 942, `compactEvents` 975, `admitEvents` 275-340, `reduceEvents` 640-830, `#scan` 1622, `diagnose` 1759, `repair` 1777, `append` 1904-1969, `#rotate` 2222, 감사 원장.
  - append 키 순서: 입력 키, version, indexSeq, ts, hostIncarnation(자기 pid), checksum. 0600 파일·0700 디렉터리, fsync.
  - 옮기지 않음(S3 몫): 브로커 전용 `retireStaleIfCurrent`·`unregisterIfCurrent`(2061)·`generationStatus`, 변경 스탬프 폴링 최적화.
- `examples/sdk_state_probe.rs`, `parity/sdk_state_probe.py`: 골든·live·동시 쓰기·잠금 상호 배제 확인.
- gjc-cli `subcmd/gc_index.rs`: 체크섬·스냅샷 검증·스캔·compact를 이 크레이트로 교체(복구 쓰기 흐름은 그대로, 잠금 없이 유지).

## 확인 결과
- `cargo test -p gjc-sdk-state` 32개 통과, `cargo clippy -p gjc-sdk-state --all-targets` 경고 0, `cargo check -p gjc-cli` 통과.
- `subcmd_probe.py gc-` 27/27 SAME.
- (a) 운영 색인 사본: 405세션 sessionId·live·ambiguous·endpointGeneration·indexSeq·pid 405/405 일치.
- live 판정(실프로세스·틀린 incarnation·죽은 pid) 3/3 일치.
- (b) Rust 4스레드 1000줄 + 원본 `-p` 8프로세스(16줄) 동시: 1016줄 연속·유일, 원본·gjcn `gc --json` healthy, 유실 0.
- (c) Rust가 잠금을 15초 쥐는 동안 시작한 원본의 등록 줄이 해제 후 +15ms에 기록(대조군 1.6초).

## 남은 차이·미검증
- 원본이 잠금을 쥔 동안 Rust가 기다리는 반대 방향은 원본 점유 시점을 고정할 수 없어 시험하지 않았다(Rust 단위 시험은 있음).
- 원본 `reduceEvents`의 `terminal` 필드는 공개 목록에 나오지 않아 비교 불가(live·deleted로만 노출).
- `gc` 쪽 `config.rs`의 `js_json`·`js_number`에도 같은 동률 오류가 남아 있다(이 크레이트 것으로 바꾸는 것을 권장).
