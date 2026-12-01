# oh-my-pi 계보와 재사용 방침 (2026-11-23)

사용자 결정(2026-11-23): **동작 기준은 gjc 0.20.0(`b412788`) 그대로 둔다.** oh-my-pi(`can1357/oh-my-pi`, MIT)는 계보 자료이자 재사용 자료로만 쓴다. 기능표·원본 대조·수용 기준은 바뀌지 않는다.

## 계보 사실

- gjc는 oh-my-pi **v15.3.2**(`7acc631`, 2026-05-25)에서 갈라졌다. 근거는 gjc `packages/{ai,tui}/CHANGELOG.md`에 상속된 마지막 omp 버전이 15.3.2이고 `packages/agent`가 15.3.0이라는 점, gjc 0.1.1이 2026-05-28이라는 점이다.
- gjc는 그 뒤 Rust 크레이트를 omp **`a85bd522`**(18.3.1, 2026-09-25)에 다시 맞췄다. 근거는 gjc `NOTICE.md`와 `docs/rust-porting-inventory.md`다.
- omp 최신판(`31ffee5`, 19.1.1, 2026-11-23)은 크레이트 이름을 바꾸고(pi-X → X) 셸을 brush에서 자체 `crates/shell`로 옮기는 등 크게 갈라졌다.
- 받은 소스: `omp-upstream/`(읽기 전용 얕은 복제, git 제외). 세 지점은 `git archive`로 풀어 비교했다. 서드파티 코드는 실행하지 않았다.

## 줄 단위 계보 지도

`parity/omp_lineage.py`가 gjc 파일마다 omp 짝을 찾아 겹친 줄을 센다. 결과는 `appclone/recon/omp-lineage.csv`(파일별)와 `omp-lineage.md`(묶음별)에 있다.

- gjc 0.20.0의 코드(`.ts/.tsx/.rs`)는 시험 포함 216.9만 줄이다. 이 가운데 omp 줄은 50.5만 줄(23%)이다. 소스만(src·crates) 보면 105.7만 줄 중 37.0만 줄(35%)이다.
- **gjc 고유(omp 줄 0~5%)**: `src/sdk`(14.3만), `gjc-runtime`(5.6만: 텔레그램·디스코드·앱·슬랙), `coordinator-mcp`, `crates/gjc-sdk`, `setup`, `skill-state`, `harness-control-plane`, `session-import`, `hooks`, `hashline`, `crash`, `vim`, `migrate`, 워크플로 스킬 4종.
- **omp 바탕을 gjc가 크게 키움(omp-extended)**: `session-manager.ts`(omp 3.3k → gjc 24k줄, omp 줄의 84%가 남음), `agent-session.ts`(→ 32k줄), `session-storage.ts`, `config/*`, `runtime-mcp`.
- **대부분 omp(50% 이상)**: `crates/pi-edit` 98%, `brush-core-vendored` 97%, `pi-walker` 90%, `lsp` 89%, `brush-builtins` 85%, `pi-shell` 79%, `web` 78%, `ai/providers` 62%, stats, dap, memories, hindsight.

기능표 `lineage` 열의 값은 다음 셋이다. 판정 근거는 기능마다 주요 소스 파일의 겹친 줄 비율이다. 계산 스크립트는 `parity/omp_feature_lineage.py`다.

|값|기준|
|---|---|
|`omp`|gjc 줄의 50% 이상이 omp 줄|
|`omp+gjc`|15% 이상이거나, omp 파일의 50% 이상을 품고 gjc가 키운 경우|
|`gjc`|그 밖|

## 재사용 방침

1. **동작의 정본은 늘 gjc 0.20.0이다.** omp 코드를 가져올 때도 gjc `b412788`에 실린 판(=omp `a85bd522`나 v15.3.2 계열에 gjc 수정이 얹힌 것)을 기준으로 한다. omp 최신판의 동작은 gjc와 다를 수 있으므로 원본 대조 없이 들여오지 않는다.
2. **gjc 저장소 안의 Rust 크레이트는 다시 옮겨 적지 않는다.** pi-edit·pi-shell·brush·pi-walker·pi-vfs·pi-ast·pi-diff·pi-iso·pi-natives 일부는 이미 Rust이고 MIT다. 재구현이 같은 동작을 내야 하는 곳에서는 줄 단위 재작성보다 출처와 라이선스를 붙여 가져오는 쪽이 동등성과 유지보수에 낫다. 가져올 때는 다음을 지킨다.
   - 파일 머리에 출처(omp 커밋·gjc 경로)와 라이선스를 적는다.
   - NOTICE에 추가한다.
   - N-API 결합(`napi`)은 떼어 낸다.
   - 새로 생기는 전이 의존성은 그 작업 안에서 목록을 만들어 검토한다. "기존 `Cargo.lock` 크레이트만" 규칙의 예외는 그 작업에 한정해 기록한다.
3. **omp 최신판은 결함 수정의 참고처로만 쓴다.** gjc 판에서 버그를 찾았을 때 omp 최신판이 이미 고쳤는지 본다. 고친 것을 들여오면 그 차이는 원본 대조에서 "원본 결함 수정"으로 따로 표시한다.
4. **gjc 고유 층(SDK·브로커·Coordinator·연동·워크플로)**은 omp에 짝이 없다. 지금처럼 gjc 원본만 보고 이식한다.

## 크레이트별 현황과 후보

|gjc 0.20.0 크레이트|줄|omp 줄|omp 최신에 남은 비율|재구현 쪽 현재|후보|
|---|---|---|---|---|---|
|brush-core-vendored + brush-builtins-vendored|3.2만|약 94%|4%(최신은 자체 shell)|**없음**: bash 도구가 시스템 `bash -c`를 쓴다(`gjc-tools/src/bash.rs`·`gjc-cli/src/host_bash.rs` 머리 주석)|**1순위**: 기능표 41·42행(bash 도구 내장 셸)의 남은 차이 대부분이 여기서 온다. gjc판 그대로 가져와 pi-shell과 묶는다.|
|pi-shell|1.7만|79%|57%|없음(위와 같음)|brush와 한 묶음이다. 프로세스 그룹·취소·출력 예산·HMAC은 gjc 고유 수정이다.|
|pi-edit|2.7만|98%|91%|`gjc-tools` edit·fuzzy·hashline·patch를 TS 원본에서 다시 씀|gjc가 실제로 N-API로 쓰는 부분만 해당한다(matcher·fuzzy, rust-porting-inventory 2.7). 바꾸려면 edit 대조(43행)로 동등성을 먼저 확인한다.|
|pi-walker·pi-vfs|1.3만|90~99%|1~97%|`ignore`·`walkdir` 크레이트|find·search 대조가 이미 일치(45·46행)하므로 보류한다.|
|pi-ast|0.5만|85%|73%|`gjc-ast`(ast-grep-core)|요약 대조 47/47이므로 보류한다.|
|pi-natives(text·keys·highlight·grep·html·pty 등)|6.4만|42%|33%|`gjc-unicode`·`gjc-tui`·`gjc-tools` 일부|TUI 폭 계산·키 해석은 이미 이식했다. 차이가 생길 때 해당 파일만 참고한다.|
|gjc-sdk|1.0만|0%|0%|`gjc-sdk`|gjc 고유이므로 그대로 둔다.|

## 진행 순서에 주는 영향

- 기능표의 우선순위·수용 기준은 바꾸지 않는다.
- 다음 재구현 묶음을 고를 때 `lineage=omp`이고 gjc 저장소에 이미 Rust 구현이 있는 기능은 가져오기로 처리해 빨리 닫는다. 지금까지는 `gjc`·`omp+gjc` 층(SDK·TUI·세션)에 시간을 썼고, 앞으로도 이 층이 주 목적(SDK 리비전·TUI 속도/프리징)과 겹친다.
- 첫 가져오기 후보는 bash 내장 셸(brush+pi-shell)이다. 전이 의존성을 검토한 뒤 착수한다.

## 전이 의존성 검토: pi-shell + brush (2026-11-23)

- 방법: gjc 상류 워크스페이스에서 `cargo metadata --locked --filter-platform x86_64-unknown-linux-gnu`를 돌렸다. 이 명령은 의존성을 해석하고 내려받기만 하며 빌드 스크립트는 실행하지 않는다. 그 결과에서 pi-shell의 일반·빌드 의존 폐포를 구해 `gjcn/Cargo.lock`과 비교했다. 전체 목록은 `omp-reuse-deps-pi-shell.txt`에 있다.
- 결과: 폐포는 234개다(로컬 4: pi-shell·brush-core·brush-builtins·pi-vfs).
  - 같은 판이 이미 있는 것: 48개
  - 이름은 있고 판만 다른 것: 77개(대부분 semver 호환이라 lock 통일로 흡수될 것으로 본다)
  - **새 크레이트: 105개**(build.rs 13개·proc-macro 15개). 예: brush-parser·bon·cached·rpds·archery·darling·clap·nix 계열.
- 걸림: 새 크레이트의 build.rs와 proc-macro는 빌드할 때 실행되는 서드파티 코드다. `/root/AGENTS.md`의 "외부 출처 스크립트는 gjc-box에서만" 규칙과 충돌하므로 pve3에서 바로 빌드하지 않는다. 박스에서 시험 빌드와 pi-shell 자체 시험부터 하고, pve3 빌드에 들일지는 사용자 결정으로 둔다.
- 박스 시험(2026-11-23, gjc-box `instabox-q ci Yeachan-Heo/gajae-code --ref b412788 -- cargo test -p pi-shell --locked`, 작업 `20261123T070759470833878-pve3-ci-gajae-code`, 123초): 빌드에 성공했고 시험은 248 통과·1 실패였다. 실패한 것은 `process::tests::observe_reports_absent_for_owned_exited_child`(`process.rs:2958` "owned child must observe as present before it is killed")로, 박스의 프로세스 관찰 환경 문제로 보인다. 원인은 아직 확인하지 않았다.
