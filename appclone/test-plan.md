# 검증 계획 (app-parity-test)

원본(`gjc-real` 0.20.0)과 재구현(`gjcn`)을 같은 로컬 모의 프로바이더(OpenAI Chat Completions)에 붙여 나란히 돌린다. 격리 조건: 빈 `HOME`, 별도 `GJC_CODING_AGENT_DIR`, `-p --model mock/m`.

| 도구 | 무엇을 대조하나 | 산출물 |
|---|---|---|
| `parity/capture.py` + `compare.py` | 19회 도구 호출 시나리오의 마지막 요청 본문(시스템 프롬프트, 메시지, 도구 결과, 도구 스키마), stdout, 종료 코드 | `parity/out/{orig,gjcn}/`, `compare.txt` |
| 같은 스크립트 `KEEP_SESSION=1 … --mode json` | json 이벤트 스트림, 세션 JSONL | `parity/out/{orig,gjcn}-json/` |
| `parity/stability.py` | 고장 14종의 종료 코드·stderr·소요 시간 | `parity/out/stability-*.json` |
| `parity/big_response.py` | 3 MB 응답의 시간·최대 RSS | `parity/out/big-*.txt` |
| `parity/retry_probe.py` | 연결 실패 재시도 횟수·간격 | (출력만) |
| `bench/headless_bench.py` | 시작→첫 요청, 도구 왕복, 벽시계, RSS, CPU | `appclone/bench/headless-*.json` |

대조하지 않은 것: anthropic-messages·openai-responses 프로바이더의 실제 요청, 이미지 입력, 세션 이어하기(-c/-r)의 원본 교차 호환, 병렬 도구 호출, 실제 프로바이더.
