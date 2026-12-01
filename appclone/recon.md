# 조사 요약 (app-recon)

- 대상: gajae-code (TypeScript/Bun, MIT). 기준 커밋 `b4127889c4a849133f868cbf8f4d5a65126baec4`(`upstream/`, 얕은 클론). 실측 대상 바이너리는 설치된 0.20.0 릴리스(`/root/.local/bin/gjc-real`, 163,566,792바이트). **기준 커밋과 릴리스 바이너리는 같은 커밋이 아니다** — 소스 근거와 실측이 어긋나면 실측을 따랐다.
- 방식: 원본 소스를 읽고 옮기는 직접 이식(clean-room 아님). 저장소 루트 `NOTICE` 참조.
- 근거 목록: `sources.csv`(SRC1~SRC11). 기능표: `features.csv`.
- 세부 계약 문서(`recon/`):
  - `01-cli.md` — 플래그, 모드 결정, print 모드, 종료 코드
  - `02-agent-loop-and-providers.md` — 턴 루프, 프로바이더 3종 요청·SSE
  - `03-session-config-prompt.md` — 세션 JSONL, 설정, models.yml, 시스템 프롬프트
  - `04-tools.md` — 내장 도구
  - `omp-reuse.md`·`omp-lineage.md`·`omp-lineage.csv` — oh-my-pi 계보(갈라진 지점 v15.3.2, Rust 재동기화 `a85bd522`). 파일별 omp 줄 귀속과 재사용 방침을 담는다. 동작 기준은 계속 gjc 0.20.0이다(2026-11-23 추가, SRC10·SRC11)
- 원본 규모(테스트 제외 줄 수, observed): coding-agent 772,773 / ai 110,470 / pi-natives 67,874 / tui 26,715 / agent 23,196.
- craft-anything 0.4.0(커밋 `62187d5`)은 gjc-box-2에서만 실행했다. 릴리스 바이너리 `--deep triage` 결과는 `craft/triage.md`. ELF x86_64·툴체인 힌트 수준이라 계약 근거로는 쓰지 않았다. `rebuild`는 박스에 로그인된 코딩 에이전트가 필요해 쓰지 못했다(차단).

## 소스만으로는 알 수 없어 실측으로 확정한 것 (observed, `parity/out/`)

| 항목 | 실측 내용 |
|---|---|
| 기본 편집 모드 | hashline. read 출력은 `<줄번호><2글자 해시>\|<내용>` |
| read 줄 수 | 끝 개행 뒤 빈 줄을 한 줄로 센다(300줄 파일 → 301) |
| 프롬프트 앞 메시지 | `<system-reminder>`(워크스페이스 트리·날짜·cwd)가 user 메시지로 먼저 간다. 세션 파일에는 쓰지 않고 json 이벤트에는 `role:"custom"`으로 나온다 |
| user 메시지 | `content`는 항상 블록 배열, `attribution:"user"` |
| 도구 스키마 | 모든 도구 맨 앞에 선택 문자열 `_i` |
| 인자 검증 문구 | `  - path: Invalid input: expected string, received undefined` + `Rejected fields:\n  - /path` |
| bash 실패 문구 | `<출력>\n\nCommand exited with code N`, 시간 초과는 출력 앞에 `[Command timed out after N seconds]\n` |
| search 결과 | `<untrusted-content>`로 감싼다 |
| json 이벤트 | 모든 이벤트에 `scope{attemptId,generation,lineage}`, 턴마다 generation 증가 |
| 세션 시작 엔트리 | model_change → thinking_level_change(`inherit`) → model_change(role=default) → configured_model_chain×2 → custom(workflow-intent-diff) |
| 연결 실패 재시도 | 8회 시도, 간격 약 1.4·0.6·0.5·0.8·2.0·3.1·6.7초 |
| 오류 종료 코드 | HTTP 400 → 1, 컨텍스트 초과 → 78, 모르는 플래그 → 2, 스트림 도중 끊김(텍스트 일부 수신) → 0, SIGINT → 0 |
