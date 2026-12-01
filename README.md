# gajae-rust (gjcn)

[gajae-code](https://github.com/Yeachan-Heo/gajae-code)(gjc 0.20.0, TypeScript/Bun)를 Rust로 다시 구현한 코딩 에이전트다. 실행 파일 이름은 `gjcn`이다.
일부 핫패스(유니코드 폭 계산 등)는 Zig로 짜서 정적 라이브러리로 링크한다.

A Rust (+ Zig hot paths) reimplementation of the gajae-code coding agent (gjc 0.20.0). The binary is `gjcn`.
It reads and writes gjc's data as-is (session JSONL, `config.yml`, `models.yml`, SDK protocol), and every ported behaviour was checked against the original binary with differential probes.

## 상태

- 동작 기준은 gjc 0.20.0(원본 커밋 `b4127889c4a849133f868cbf8f4d5a65126baec4`)이다. 원본과 다르게 한 곳은 속도·자원·안정성처럼 사용자에게 이득인 쪽뿐이고, 모두 `appclone/`에 적었다.
- 기능별 이식 현황: [`appclone/features.csv`](appclone/features.csv). 수용 기준과 실측: [`appclone/mvp.md`](appclone/mvp.md).
- 원본 대비 실측(모의 공급자, 같은 호스트):

  |항목|gjc 0.20.0|gjcn|
  |---|---|---|
  |시작→첫 모델 요청|4436 ms|93 ms|
  |도구 왕복(8회 시나리오)|29.6 ms|2.1 ms|
  |최대 RSS(도구 8회)|449 MB|44 MB|
  |3시간 TUI soak RSS(처음/최대/끝)|376/784/597 MB|99/122/115 MB|

  측정 방법과 조건은 `appclone/mvp.md`에 있다.

## 빌드

필요한 것: Rust 1.99 이상(edition 2024), Zig 0.17.x(`PATH`의 `zig` 또는 `ZIG` 환경변수), x86-64-v3 CPU, Linux.

```sh
cd gjcn
cargo build --release -p gjc-cli --bin gjcn
./target/release/gjcn --help
```

`gjcn/deploy/install.sh`는 커밋된 소스만 깨끗한 worktree에서 빌드해 `~/.local/bin/gjcn`에 놓는다(`--status`·`--rollback` 지원).

JS/TS 확장(`~/.gjc/agent/extensions`)이 있을 때만 [bun](https://bun.sh)을 자식 프로세스로 띄운다. 확장이 없으면 bun이 필요 없다.

## 저장소 구성

- `gjcn/` — Cargo 워크스페이스. `crates/gjc-cli`가 실행 파일, 나머지는 코어(`gjc-core`·`gjc-agent`·`gjc-ai`·`gjc-session`·`gjc-tools`)·TUI(`gjc-tui`·`gjc-ui`)·SDK(`gjc-sdk`·`gjc-broker`·`gjc-coordinator`)·연동(`gjc-discord`·`gjc-telegram`·`gjc-mobile`·`gjc-bridge`)·Zig 핫패스(`gjc-hot`).
- `parity/` — 원본과 gjcn을 같은 입력으로 돌려 출력·모델 요청·세션 파일·화면을 견주는 대조 탐침. 원본 실행 파일(`.orig/gjc-0.20.0`)과 원본 소스 클론(`upstream/`)은 싣지 않으며, 탐침은 개발 호스트의 경로 배치를 가정한다.
- `bench/` — 모의 공급자와 벤치마크 스크립트.
- `appclone/` — 정찰·기능표·동작 계약·설계 문서·버그 목록·작업 기록.

## 라이선스

MIT([`LICENSE`](LICENSE)). 원본에서 옮긴 부분과 가져온 크레이트의 출처·라이선스는 [`NOTICE`](NOTICE)에 있다. `gjcn/crates/gjc-mobile`만 AGPL-3.0-only다(gajae-mobile 브리지 이식).

이 프로젝트는 원본 저자와 관계없는 독립 재구현이다.
