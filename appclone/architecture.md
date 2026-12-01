# 구조 (app-spec)

## 범위

첫 수직 슬라이스는 **헤드리스(print 모드) 코어**다: 프롬프트 → 프로바이더 스트리밍 → 도구 실행 반복 → 출력·세션 저장. TUI, ACP, 서브커맨드, OAuth, MCP, compaction 실행은 아직 없다(`features.csv`의 `no`).

## 언어 경계: Rust 코어, Zig는 선택 기능

원래 계획은 Rust 코어 + Zig 핫패스였다. 실측 뒤 기본 빌드를 순수 Rust로 바꿨다.

- 원본의 병목은 바이트 스캔이 아니라 시작→첫 요청 3.7~4.4초와 메모리 437 MiB다(`bench/MEASUREMENT.md`).
- 같은 바이트 스캔에서 Zig/Rust 시간 비는 count_newlines 1.14, newline_offsets 0.86, find(miss) 1.70, sse_event_end 0.96이다(`bench/zig-vs-rust.txt`). Rust(memchr)가 이미 SIMD라 Zig의 이득이 없거나 오히려 느리다.
- 그래서 `gjc-hot`은 기본이 순수 Rust이고, Zig 구현(`zig/hot.zig`, C ABI, ReleaseSafe)은 `--features zig`로만 링크된다. 두 구현은 2만 회 차등 테스트로 대조한다. `unsafe`는 이 크레이트의 Zig 래퍼에만 있다.

**Zig 핫패스는 현재 기본 실행 파일에 들어 있지 않다.** 이 점은 원래 목표("Rust+Zig")와 다르다.

## 크레이트

| 크레이트 | 역할 |
|---|---|
| `gjc-core` | 메시지·모델·이벤트·도구 계약. 원본 JSON 필드명과 호환 |
| `gjc-hot` | 바이트 스캔(개행 수, 오프셋, SSE 경계, 부분 문자열, UTF-8 경계) |
| `gjc-ai` | 프로바이더 3종(anthropic-messages, openai-completions, openai-responses) 요청 변환, SSE 디코더, 재시도 |
| `gjc-agent` | 턴 루프, 도구 동시성, 인자 검증 |
| `gjc-tools` | read, bash, edit(hashline·replace), write, find, search, todo_write |
| `gjc-session` | 경로, 세션 JSONL, 설정, models.yml, 시스템 프롬프트, 워크스페이스 트리 |
| `gjc-cli` | 실행 파일 `gjcn`: 플래그, print 모드 text/json, `--list-models` |

## 속도·안정성을 위한 설계 결정

- 프로세스 하나, tokio 워커 2개. 시작 때 읽는 것은 models.yml·설정·컨텍스트 파일·워크스페이스 트리뿐이다.
- 도구는 `tokio::spawn`으로 격리한다. 도구가 패닉해도 `Tool <name> crashed` 오류 결과가 된다.
- 연속한 shared 도구 호출은 병렬, exclusive는 단독 실행.
- 스트리밍 중인 메시지는 `Arc` 스냅샷으로 나눠 준다. 소비자가 앞 스냅샷을 버렸으면 복사 없이 고친다. text 모드는 `message_update`를 만들지 않는다. 3 MB 응답이 8.6초 → 0.06초가 됐다.
- 이벤트 채널에 한도가 없어서 루프가 업데이트마다 양보한다. json 모드 3 MB 응답의 최대 RSS가 4.4 GB → 59 MB가 됐다.
- stdout이 닫혀도(EPIPE) 패닉하지 않고 이후 쓰기를 버린다.
- 테스트 밖에서 `unwrap`/`expect`/패닉 가능 인덱싱을 쓰지 않는다.
