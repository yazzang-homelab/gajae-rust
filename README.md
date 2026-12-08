# gajae-rust (gjcn)

[gajae-code](https://github.com/Yeachan-Heo/gajae-code)(gjc 0.22.5-dev, TypeScript/Bun)를 Rust로 다시 구현한 코딩 에이전트다. 실행 파일 이름은 `gjcn`이다.
기본 빌드는 순수 Rust이며, 일부 핫패스(`gjc-hot`)는 선택 기능(`--features zig`)으로 Zig 정적 라이브러리를 링크할 수 있다.

A Rust (pure Rust by default, optional Zig hot paths) reimplementation of the gajae-code coding agent (synced to upstream `dev` gjc 0.22.5). The binary is `gjcn`.
It reads and writes gjc's data as-is (session JSONL, `config.yml`, `models.yml`, session ownership sidecars, SDK protocol), and every ported behaviour was checked against the original binary with differential probes.

## 상태

- 동작 기준은 upstream `Yeachan-Heo/gajae-code` `dev` (`gjc 0.22.5`, 커밋 `253a42a8593c3b126661ab70f760f98f7d3a91c7`, v0.20.0 `b4127889c4` 대비 +1,472커밋 반영)이다. 원본과 다르게 한 곳은 속도·자원·안정성처럼 사용자에게 이득이 되는 쪽뿐이고, 모두 `appclone/`에 적었다.
- 기능별 이식 현황: [`appclone/features.csv`](appclone/features.csv). 수용 기준과 실측: [`appclone/mvp.md`](appclone/mvp.md). 대조 결과: [`appclone/parity.md`](appclone/parity.md).
- 원본 `gjc-dev` (0.22.5) 대비 실측 (모의 공급자, 유휴 호스트, `appclone/bench/after-dev-*` · `appclone/bench/tui/after-dev/`):

  |항목|gjc-dev 0.22.5|gjcn 0.22.5|비율|
  |---|---:|---:|---:|
  |헤드리스 S1 벽시계 / 시작→첫 모델 요청|7,224.8 / 6,406.2 ms|606.9 / 563.2 ms|**11.9× / 11.4×**|
  |헤드리스 S2 도구 왕복 (1회)|246.7 ms|7.0 ms|**35.2×**|
  |헤드리스 S3 도구 왕복 (8회) / 최대 RSS|84.3 ms / 580.8 MB|6.0 ms / 76.1 MB|**14.1× / 7.6×**|
  |헤드리스 S4 8도구·2만 줄 벽시계|8,127.3 ms|754.9 ms|**10.8×**|
  |TUI 첫 프레임 (`20ps-x200` ~ `1000ps-x6000`)|4,280.3 ~ 7,087.6 ms|269.6 ~ 291.6 ms|**15.9× ~ 24.3×**|
  |TUI 스트리밍 중 키 p95 (`1000ps-x6000-sdk2`)|987.4 ms (8 miss)|17.6 ms (0 miss)|**56.1×**|
  |TUI 델타→표시 p95 / 최대 RSS (`1000ps-x6000-sdk2`)|7,435.1 ms / 1,348 MB|83.7 ms / 108 MB|**88.8× / 12.5×**|
  |3시간 TUI soak RSS(처음/최대/끝, v0.20.0 기준)|376/784/597 MB|99/122/115 MB|**~5×**|

  측정 방법과 전 시나리오 표는 `appclone/mvp.md`와 `appclone/bench/MEASUREMENT.md`에 있다.

## 빌드

필요한 것: Rust 1.99 이상(edition 2024), x86-64-v3 CPU, Linux (`gjc-hot`은 기본 순수 Rust 빌드; Zig 0.17.x는 `--features zig` 사용 시에만 필요).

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
