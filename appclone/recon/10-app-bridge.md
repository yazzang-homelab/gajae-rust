# 10. 앱 브리지 `gjcm-bridge` 동작 계약 조사 (Rust 재구현용)

- 대상 저장소: `/root/gajae-mobile-deploy`. 읽기 전용으로 조사했다. 빌드·테스트·git·네트워크 명령은 실행하지 않았다.
- 표시: **O** = observed(코드에서 직접 확인), **I** = inferred(추론), **U** = unknown(확인 못 함).
- 경로는 따로 적지 않으면 `bridge/src/` 기준이다. 예: `hub.ts:369` = `bridge/src/hub.ts:369`.
- 근거가 주석·문서에 적힌 실측 기록뿐인 gjc 동작은 **I**로 둔다.

---

## 1. 범위와 고정점

### 1.1 커밋 (`.git` 파일을 직접 읽음, git은 실행하지 않음)

| 항목 | 값 | 근거 | 표시 |
|---|---|---|---|
| HEAD | `3f85b7287478f86c0f531f33e3472a99785b011a`, ref가 아니라 해시 자체(detached) | `.git/HEAD:1` | O |
| `refs/heads/dev` | `174398019370a0439e87e31d3658475ef9a75e6f`. packed-refs의 `origin/dev`와 같다 | `.git/refs/heads/dev:1`, `.git/packed-refs`(줄 미기록) | O |
| `origin/main` | `a95add5f363e1405b7bbc9dff83b3d1d51cb6d40` | `.git/packed-refs`(줄 미기록) | O |
| HEAD를 가리키는 ref | 찾지 못함. 다른 로컬 브랜치: `issue/hostask-bridge`, `issue/76-echo-hold`, `docs/gjc-0193-facts` | `.git/refs/heads/*`, `.git/packed-refs` | O |
| HEAD와 브랜치의 조상 관계 | 객체를 풀지 않아 모름 | — | U |
| 패키지 | `gjcm-bridge` v0.1.3, bin `gjcm-bridge` → `src/cli.ts`, 런타임 의존성 `qrcode` | `bridge/package.json` | O |
| 코드에 기록된 실측 gjc 버전 | 0.18.7~0.20.0. 트레이스는 0.18.7 | `fixtures/acp-echo-permission.trace:2`, `hub.ts:89-94` | O |

### 1.2 파일과 줄 수

| 묶음 | 파일 | 줄 | 표시 |
|---|---|---|---|
| src | `hub.ts` | 2064 | O |
| src | `server.ts` | 323 | O |
| src | `saved-sessions.ts` | 236 | O |
| src | `tmux.ts` | 230 | O |
| src | `host-asks.ts` | 228 | O |
| src | `client.ts`(참조용 폰 클라이언트) | 159 | O |
| src | `acp.ts` | 154 | O |
| src | `state.ts` | 147 | O |
| src | `crypto.ts` | 132 | O |
| src | `cli.ts` | 120 | O |
| src | `uploads.ts` | 117 | O |
| src | `throughput.ts` | 115 | O |
| src | `offer.ts` | 80 | O |
| src | `sdk-cli.ts` | 73 | O |
| test | `bridge.test.ts` | 1388 | O |
| test | `fake-acp-agent.ts`(gjc 대역) | 630 | O |
| test | `tmux.test.ts` | 374 | O |
| test | `demo.test.ts` | 248 | O |
| test | `e2e-gjc.test.ts`(`GJCM_E2E=1`) | 197 | O |
| test | `saved-sessions.test.ts` | 100 | O |
| test | `throughput.test.ts` | 85 | O |
| test | `e2e-btw.test.ts` | 68 | O |
| test | `helpers.ts` | 66 | O |
| test | `gen-e2ee-vector.ts` | 56 | O |
| test | `crypto.test.ts` | 53 | O |
| test | `serve-fixture.ts` | 44 | O |
| demo | `bridge/demo/demo-agent.ts`(심사용 ACP 대역) | 526 | O |
| 문서 | `bridge/README.md` | 108 | O |
| 문서 | `docs/ARCHITECTURE.ko.md` | 126 | O |
| 문서 | `docs/BTW.ko.md` | 61 | O |
| 픽스처 | `fixtures/e2ee-vector.json` | 18 | O |
| 픽스처 | `fixtures/acp-echo-permission.trace` | 24 | O |
| 배포 | `deploy/gjcm-bridge.service` | 23 | O |
| 배포 | `deploy/gjcm-demo.service` | 약 25 | U |

---

## 2. 구성 요약

```
[iOS/Android 앱] ──WS /ws: 평문 hello/welcome 1왕복, 이후 봉인된 바이너리 프레임──▶ gjcm-bridge (Bun 단일 프로세스)
   server.ts   WS·핸드셰이크·프레임마다 독립 비동기 디스패치
   hub.ts      SessionHub: 세션 상태·재생 버퍼·승인 카드·1초 상태 틱·턴 소유 판단
   acp.ts      오래 사는 자식 프로세스 1개: `gjc --mode=acp` (stdin/stdout NDJSON JSON-RPC 2.0)
   sdk-cli.ts  1회성 자식: `gjc sdk session raw control|query … --json` (tmux 세션의 승인 채널 전용)
   tmux.ts     1회성 자식: `tmux -N …` (opt-in `--tmux-session`)
   saved-sessions.ts / host-asks.ts   gjc 트랜스크립트 JSONL 읽기 전용
   state.ts / uploads.ts              GJCM_HOME 파일
```

| 구성 | 책임 | 근거 | 표시 |
|---|---|---|---|
| 프로세스 | Bun 단일 프로세스, 이벤트 루프 하나. 워커 스레드 없음 | `cli.ts:45-80` | O |
| gjc 연결 | ACP 자식 프로세스 하나가 모든 폰과 모든 세션을 맡는다. 기동은 single-flight | `hub.ts:369-405` | O |
| 폰 연결 | WS 연결마다 `id`를 randomUUID로 새로 만들고 `device` = deviceKey | `server.ts:277-279`, `server.ts:320-322` | O |
| 구독 | 연결별 `sessions` 집합. `session.new/open/fork`가 추가하고 `session.close`가 뺀다 | `hub.ts:359-365`, `hub.ts:1200-1206` | O |

데이터 흐름:

| 흐름 | 경로 | 근거 | 표시 |
|---|---|---|---|
| 폰 요청 | 봉인 프레임 → `onFrame` → `dispatch(m,p)` → `SessionHub` → `acp.request` → gjc 응답 → `{id,r}` 또는 `{id,e}` 봉인 회신 | `server.ts:222-265`, `acp.ts:79-86` | O |
| gjc 스트림 | `session/update` 알림 → `#onNotification` → `#append`(seq 부여, 버퍼 적재) → 구독 연결에 `session.update` | `hub.ts:506-513`, `hub.ts:771-792` | O |
| 승인 | gjc의 `session/request_permission` 요청 → `#onRequest` → 모든 연결에 `permission.request` → 폰의 `permission.respond` → JSON-RPC 응답 `{outcome}` | `hub.ts:720-738`, `acp.ts:129-140` | O |
| 상태 | 활성 세션이 하나라도 있으면 1초마다 `session.stats`·`queue.messages.list`를 조회하고 모든 연결에 `session.status` | `hub.ts:1026-1041` | O |

---

## 3. 앱↔브리지 프로토콜

### 3.1 전송

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| HTTP 경로 | `GET /health` → `{ok:true,hostId}`(인증 없음). `/ws`는 업그레이드하고 실패하면 426. `/offer`와 `/privacy`는 `--demo-endpoint`가 있을 때만 응답. 그 밖은 404 | `server.ts:270-282` | O |
| WS 설정 | `maxPayloadLength` 32MiB, `idleTimeout` 240초, `sendPings` true | `server.ts:284-286`, `server.ts:29` | O |
| 단계 | `hello` → `confirming` → `open` → `closed` | `server.ts:207-244`, `server.ts:292-305` | O |
| hello 단계 | 텍스트 프레임만 받는다. 바이너리가 오면 `bad_hello`로 끊는다 | `server.ts:292-297` | O |
| open 이후 | 바이너리만 받는다. 텍스트가 오면 close `4400 binary_frames_required` | `server.ts:298-303` | O |
| 핸드셰이크 제한 | 업그레이드 후 15초 안에 첫 봉인 프레임이 복호화되지 않으면 close `4408 handshake_timeout`. **클라이언트가 먼저 프레임을 보내야** open이 된다 | `server.ts:49`, `server.ts:287-291`, `server.ts:238-244` | O |
| 동시 처리 | 프레임마다 `void onFrame(...)`. 요청이 연결 안에서 병렬로 돌고 응답 순서는 요청 순서와 다를 수 있다. 짝은 `id`로 맞춘다 | `server.ts:304` | O |
| 무시하는 메시지 | 숫자 `id`와 문자열 `m`이 없는 복호화 메시지는 응답 없이 버린다 | `server.ts:245-246` | O |
| 송신 한도 | 봉인 전 JSON + 64B가 32MiB를 넘으면: 응답은 `-32030 response_too_large`로 바꾸고, 이벤트는 **로그만 남기고 버린다** | `server.ts:29-31`, `server.ts:82-95`, `server.ts:250-254` | O |
| open 전 송신 | `sendBody`는 phase가 open이 아니면 조용히 버린다 | `server.ts:84-88` | O |
| 연결 종료 | `hub.detach`, 그 연결이 올리던 미완료 업로드 삭제 | `server.ts:306-315` | O |
| 앱의 재연결 정책 | 연결 후 10초 안에 끊기면 1→30초 지수 백오프. 오래 붙어 있던 연결이 끊기면 바로 재연결. `session.open{afterSeq}`로 놓친 것만 받는다 | `docs/ARCHITECTURE.ko.md:86` | I(앱 쪽, 이번 범위 밖) |

### 3.2 페어링

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 오퍼 | `{v:1,hostId,name,hostKey,endpoints[],pairingId,secret,exp}`. `name` = `GJCM_HOST_NAME` 또는 hostname | `offer.ts:11-34` | O |
| URL | `gjcm://pair?o=` + base64url(JSON) | `offer.ts:36-38`, `offer.ts:40-48` | O |
| 코드 | `id` = 랜덤 6B b64url, `secret` = 랜덤 32B b64url, TTL 기본 10분, `reusable` 옵션 | `state.ts:103-113`, `cli.ts:81-82` | O |
| 저장 | `pairings.json`에 추가. 만료된 행은 읽을 때마다 정리 | `state.ts:115-122` | O |
| 소비 | 증명이 맞을 때만 소비하므로 틀린 증명은 코드를 태우지 않는다. 동기 처리라 경쟁하면 하나만 이긴다. `reusable`은 소비하지 않는다 | `state.ts:124-134`, `server.ts:177-186` | O |
| 기기 등록 | `devices.json`에 upsert. `name` 기본값 "iPhone", 최대 64자. 재페어링하면 `pairedAt`을 갱신 | `server.ts:187-191`, `state.ts:83-86` | O |
| 엔드포인트 탐색 | `tailscale status --json`의 IPv4와 DNSName을 먼저 넣고, 이어 사설 IPv4(docker·veth·br-·virbr·tailscale·lo와 100.x 제외). 형식 `ws://<addr>:<port>/ws` | `offer.ts:51-70` | O |
| 데모 오퍼 | `GET /offer` → `{url}`. 30일 재사용 코드이며 만료 하루 전에 새로 만든다 | `offer.ts:72-79`, `server.ts:275-276` | O |
| 테스트 하네스 | 테스트 프로세스가 같은 `GJCM_HOME`에 pairing을 쓰고 실행 중인 브리지가 읽는다. 즉 파일이 프로세스 간 계약이다 | `test/helpers.ts:47`, `test/helpers.ts:17-28` | O |

### 3.3 인증과 해제

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 기존 기기 | `pairing`이 없으면 `devices.json`에 deviceKey가 있어야 한다. 없으면 `unknown_device` | `server.ts:193-195` | O |
| 호스트 인증 | 클라이언트는 오퍼의 `hostKey`로 키를 유도한다. 호스트 키가 다르면 첫 응답을 복호화하지 못한다(묵시적 키 확인). `welcome.hostId`는 검사하지 않는다 | `client.ts:97-107`, `docs/ARCHITECTURE.ko.md:51` | O |
| 해제 | `revoke <prefix|name>`는 deviceKey 접두사 또는 이름이 **정확히 같은** 기기를 모두 지운다 | `state.ts:96-101`, `cli.ts:106-115` | O |
| 해제 반영 | 서버는 **프레임마다** `devices.json`을 다시 읽는다. 없으면 close `4403 device_revoked`. 그래서 다른 프로세스(CLI)가 해제해도 다음 프레임에 반영된다 | `server.ts:232-237`, `state.ts:79-81` | O |
| lastSeen | open으로 바뀔 때 `touchDevice` | `server.ts:238-242`, `state.ts:88-94` | O |
| 무차별 대입 방어 | 연결 수·속도 제한 없음. 인증 전 연결은 15초 타임아웃만 받는다 | `bridge/README.md` "외부망" 절, `server.ts:287-291` | O |

### 3.4 E2EE `gjcm-e2ee-v1` (바이트 수준)

| 요소 | 정의 | 근거 | 표시 |
|---|---|---|---|
| 키 | X25519 raw 32B. JSON에서는 base64url(패딩 없음) | `crypto.ts:28-32`, `crypto.ts:121-127` | O |
| `Nc`, `Ns` | 각 16B. `Ns`는 서버가 랜덤 생성 | `server.ts:173`, `server.ts:197` | O |
| ikm(서버) | `X25519(Es_priv,Ec_pub) ‖ X25519(H_priv,Ec_pub) ‖ X25519(H_priv,D_pub)` = 96B | `crypto.ts:67-70` | O |
| ikm(클라) | `X25519(Ec,Es) ‖ X25519(Ec,H) ‖ X25519(D,H)` | `crypto.ts:73-76` | O |
| salt | `Nc ‖ Ns` (32B) | `crypto.ts:61` | O |
| info | `"gjcm-e2ee-v1"`(ASCII 12B) `‖ D_pub ‖ H_pub ‖ Ec_pub ‖ Es_pub` = 140B | `crypto.ts:18`, `crypto.ts:60` | O |
| OKM | HKDF-SHA256, L=64. `c2s` = [0,32), `s2c` = [32,64) | `crypto.ts:62-63` | O |
| 방향 | 서버 `FrameCipher(send=s2c, recv=c2s)`, 클라이언트는 반대 | `server.ts:207`, `client.ts:106` | O |
| 프레임 | `ctr`(u64 BE, 8B) ‖ AES-256-GCM 암호문(평문과 같은 길이) ‖ 태그 16B | `crypto.ts:93-100` | O |
| GCM nonce | `00 00 00 00 ‖ ctr` (12B) | `crypto.ts:117-119` | O |
| AAD | `"gjcm1"` (5B) | `crypto.ts:19`, `crypto.ts:98`, `crypto.ts:109` | O |
| 송신 카운터 | 방향별 0에서 시작해 1씩 증가. 오버플로 검사 없음 | `crypto.ts:85`, `crypto.ts:94` | O |
| 수신 검사 | 길이 < 24B면 거부. `ctr < recvNext`면 거부. 통과하면 `recvNext = ctr+1`. **건너뛴 카운터는 받아들인다**(연속일 필요 없음) | `crypto.ts:104-112` | O |
| 수신 실패 | 복호화나 JSON 실패 → close `4400 decrypt_failed` | `server.ts:225-230` | O |
| 페어링 증명 | `HMAC-SHA256(key=secret 32B, "gjcm-pair-v1"(12B) ‖ D_pub ‖ Ec_pub)` = 32B, base64url. 길이가 같을 때만 `timingSafeEqual` | `crypto.ts:78-79`, `server.ts:178-182` | O |
| 별도 키 확인 메시지 | 없음. 처음 복호화에 성공한 프레임이 곧 확인 | `server.ts:238-244` | O |
| base64url 관용 | Node `Buffer.from(s,'base64url')`는 잘못된 문자를 무시한다. 길이는 deviceKey·eph·nonce만 검사하고 proof는 길이 비교로 거른다. Rust는 패딩 없는 입력을 받아야 하고, 엄격하게 디코딩하면 거부 범위가 조금 넓어진다 | `crypto.ts:125-127`, `server.ts:166-175` | I |

### 3.5 핸드셰이크 메시지와 종료 코드

| 방향 | 메시지(텍스트 JSON) | 근거 | 표시 |
|---|---|---|---|
| 앱→브리지 | `{t:"hello",v:1,deviceKey,eph,nonce,name?,pairing?:{id,proof}}` | `server.ts:155-176`, `client.ts:62-77` | O |
| 브리지→앱 | `{t:"welcome",v:1,hostId,eph,nonce}` | `server.ts:211-219` | O |
| 브리지→앱 | `{t:"error",code,message}` 다음 close 4401(reason=code). code: `bad_hello` / `pairing_invalid` / `unknown_device` | `server.ts:96-100`, `server.ts:160-194` | O |
| close | `4400 decrypt_failed`, `4400 binary_frames_required`, `4401 <hello 오류 코드>`, `4403 device_revoked`, `4408 handshake_timeout` | `server.ts:99`, `server.ts:229`, `server.ts:235`, `server.ts:289`, `server.ts:301` | O |
| 앱이 닫을 때 | 한도를 넘는 프레임을 받으면 1000으로 닫는다(브리지 로그에서 구분) | `server.ts:307-311` | I(앱 쪽) |

### 3.6 RPC 봉투와 메서드 (암호문 안의 JSON)

봉투: 요청 `{id:number,m,p}`, 응답 `{id,r}` 또는 `{id,e:{code,message,data?}}`, 이벤트 `{ev,p}`. 근거 `server.ts:245-265`, `docs/ARCHITECTURE.ko.md:63-71`. 표시 O. `r`이 undefined이면 `null`을 보낸다(`server.ts:248`, O).

| 메서드 | p | r | 주요 오류 | 근거 | 표시 |
|---|---|---|---|---|---|
| `host.info` | — | `{hostName,agentInfo,defaultCwd,bridgeVersion}`. 호출할 때 ACP가 떠 있기를 기다린다 | -32000(ACP 기동 실패) | `server.ts:105`, `hub.ts:1049-1057` | O |
| `session.list` | `{cwd?,query?,cursor?}` | `{sessions:[{sessionId,cwd,title?,updatedAt,bytes?,running,tokensPerSecond?,queued?}],nextCursor?}`. 페이지 크기는 50으로 고정(폰은 limit을 못 바꿈). 최신순. 첫 페이지 앞에는 이 브리지가 만든 아직 저장 안 된 세션을 붙인다 | — | `server.ts:107`, `hub.ts:1059-1082`, `saved-sessions.ts:69-91` | O |
| `session.new` | `{cwd?}` | OpenSnapshot(3.9). tmux 모드는 TUI에 넘긴 뒤 `session.open`과 같은 결과 | -32602(cwd가 디렉터리가 아님), -32021 `tmux_*` | `server.ts:109`, `hub.ts:1084-1111` | O |
| `session.open` | `{sessionId,cwd?,afterSeq?}` | OpenSnapshot. 적재 안 된 세션은 `session/load` 뒤 reset 스냅샷 | gjc 오류 전달(-32603 등) | `server.ts:111`, `hub.ts:1113-1122` | O |
| `session.fork` | `{sessionId,cwd?}` | 새 세션의 OpenSnapshot | -32002 Unknown session | `server.ts:113`, `hub.ts:1175-1181` | O |
| `session.delete` | `{sessionId}` | `{ok:true}`. 적재 안 됐으면 load 뒤 delete | -32003(실행 중), -32002 | `server.ts:115`, `hub.ts:1184-1198` | O |
| `session.close` | `{sessionId}` | `{ok:true}`. **구독만 해제하고** ACP close는 보내지 않는다 | — | `server.ts:117-119`, `hub.ts:1200-1202` | O |
| `session.prompt` | `{sessionId,prompt:ContentBlock[]}` | 받자마자 `{accepted:true,turnId}` | -32002, -32003(턴 진행 중·끼어들기 중), -32602(빈 배열, `prompt_too_large`: 블록 JSON이 255KiB 초과) | `server.ts:120`, `hub.ts:1273-1319`, `hub.ts:1828-1849` | O |
| `session.interrupt` | `{sessionId}` | `{accepted:true,text}` | -32002, -32005 `no_pending_steer`, -32004 `host_turn` 또는 10초 안에 멈추지 않음, -32003 | `server.ts:122`, `hub.ts:1492-1547` | O |
| `session.cancel` | `{sessionId}` | `{ok:true}` | -32004 `host_turn` | `server.ts:124`, `hub.ts:1345-1373` | O |
| `session.setConfig` | `{sessionId,configId,value:string|boolean}` | `{configOptions}`. `thinking`은 SDK `thinking.set`으로 보내고 `config_option_update`를 직접 합성 | -32002, -32602 | `server.ts:126`, `hub.ts:1568-1602` | O |
| `session.setPermissionMode` | `{sessionId,mode:prompt|allow|deny}` | `{mode}` | -32602, -32002, -32020(`approval_channel_unavailable`, gjc 오류) | `server.ts:128`, `hub.ts:1230-1259` | O |
| `model.roles` | — | `{roles:[{id,name,value?}],profile?}`. `<agentDir>/config.yml`을 직접 읽는다 | — | `server.ts:130`, `hub.ts:1610-1621`, `hub.ts:1806-1812` | O |
| `model.setRole` | `{sessionId,role,value:string|null}` | `model.roles`와 같은 결과 | -32602, -32002, -32020 `profile_active`/`session_busy`/`config_not_flushed` | `server.ts:132`, `hub.ts:1632-1673` | O |
| `sdk.query` | `{sessionId,op,input?}` | `{items,complete}`. `context.get`은 `systemPrompt`를 `systemPromptChars`로 바꾼다 | -32601(허용 목록 밖), -32002 `session_reload_required`, -32020 `host_outdated` 또는 gjc 코드 | `server.ts:134`, `hub.ts:1681-1700`, `hub.ts:1914-1919` | O |
| `sdk.control` | `{sessionId,op,input?,confirm?}` | `{result}`. `turn.btw`는 `{result:{replyText}}` | 위와 같음 | `server.ts:136`, `hub.ts:1681-1740` | O |
| `permission.respond` | `{requestId,optionId?}` | `{ok:boolean}`. 모르는 requestId면 ok:false. optionId가 없으면 `cancelled` | -32602(모르는 option) | `server.ts:138`, `hub.ts:1784-1792` | O |
| `permission.list` | — | `{requests:[{requestId,sessionId,toolCall,options}]}`. 모든 세션 | — | `server.ts:140`, `hub.ts:1794-1796` | O |
| `upload.begin` | `{sessionId,name,size,mimeType?,sha256(소문자 hex)}` | `{uploadId,chunkBytes:524288}` | -32602, -32010(25MiB 초과) | `server.ts:142`, `uploads.ts:46-71` | O |
| `upload.chunk` | `{uploadId,offset,data(base64)}` | `{received}` | -32011(offset), -32012(선언 크기 초과), -32014(남의 업로드·모름), -32602 | `server.ts:144`, `uploads.ts:73-83` | O |
| `upload.commit` | `{uploadId}` | `{uri(file://),path,name,mimeType,size}` | -32013(크기·해시 불일치), -32014 | `server.ts:146`, `uploads.ts:85-99` | O |
| `ping` | — | `{pong:epoch ms}` | — | `server.ts:148` | O |
| 그 밖 | — | — | -32601 `unknown method` | `server.ts:150-151` | O |

파라미터를 검증하지 않는 점: `p.sessionId` 같은 필드에 직접 접근하므로 `p`가 없으면 TypeError가 나고 -32603으로 응답한다(`server.ts:111-147`, `server.ts:260-264`). I. Rust는 -32602로 바꿀지 결정해야 한다.

### 3.7 이벤트

| ev | p | 받는 곳 | 근거 | 표시 |
|---|---|---|---|---|
| `session.update` | `{sessionId,seq,update}` | 그 세션을 구독한 연결. 조용한 재생(`quietReplay`) 중에는 보내지 않는다 | `hub.ts:786-791` | O |
| `session.status` | `{sessionId,running,tokensPerSecond?,queued:[{id,text,mode:"steer"|"followUp"}]}` | 모든 연결. 활성 상태가 바뀔 때와 활성 중 1초마다 | `hub.ts:821-835`, `hub.ts:1026-1041`, `hub.ts:2026-2034` | O |
| `permission.request` | `{requestId:"perm-N",sessionId,toolCall,options:[{optionId,name,kind}]}` | 모든 연결 | `hub.ts:730-732`, `hub.ts:667-681`, `hub.ts:968-991`, `hub.ts:1872-1874` | O |
| `permission.resolved` | `{requestId,sessionId}` | 모든 연결 | `hub.ts:735`, `hub.ts:699`, `hub.ts:999`, `hub.ts:418` | O |

브리지가 만들거나 바꾸는 `update` 종류:

| sessionUpdate | 형태 | 근거 | 표시 |
|---|---|---|---|
| (gjc 원본) | `session/update.params.update`를 그대로 넘긴다. tmux 세션에서는 대기 중인 ask `tool_call`을 "터미널에서 답하라"는 형태로 바꾼다 | `hub.ts:510`, `host-asks.ts:108-121` | O |
| `x_gjcm_turn_end` | `{stopReason,turnId?,undelivered?,error?}`. `turnId`는 브리지가 시작한 턴에만 붙는다. `undelivered:true`는 preflight 취소일 때 | `hub.ts:1298-1315`, `hub.ts:1321-1331`, `hub.ts:1428-1431` | O |
| `x_gjcm_agent_exit` | `{code,stderrTail(≤2000자)}`. ACP가 죽을 때 실행 중이던 세션에 붙는다 | `hub.ts:420-427` | O |
| `x_gjcm_permission_mode` | `{mode}` | `hub.ts:684-689`, `hub.ts:1256` | O |
| `config_option_update` | `{configOptions}`. gjc가 보낸 것은 `mode`의 `plan` 선택지를 빼서 넘기고, `thinking` 변경 때는 브리지가 직접 합성한다 | `hub.ts:772-775`, `hub.ts:1600`, `hub.ts:1927-1934` | O |
| 호스트 ask | `tool_call` + `_meta.gjcm.hostAsk:true`, 끝나면 `tool_call_update` | `host-asks.ts:88-100`, `host-asks.ts:123-135`, `hub.ts:882-914` | O |
| `x_gjcm_turn_start` | 내부 추적용. 버퍼와 폰에는 가지 않는다 | `hub.ts:1296` | O |

### 3.8 오류 코드

| code | 뜻(`data.code`) | 근거 | 표시 |
|---|---|---|---|
| -32601 | 모르는 메서드, 허용 목록 밖 SDK op, gjc의 지원하지 않는 역방향 요청 | `server.ts:151`, `hub.ts:1692`, `hub.ts:721` | O |
| -32602 | 입력 오류. `prompt_too_large`는 data에 `{bytes,limit}` | `hub.ts:1281`, `hub.ts:1838-1849` | O |
| -32603 | AcpError가 아닌 예외 전부 | `server.ts:260` | O |
| -32000 | ACP 프로세스 종료 또는 미실행(메시지에 stderr 꼬리) | `acp.ts:63-72`, `acp.ts:79-80` | O |
| -32002 | 세션이 열려 있지 않음(`session_reload_required`), Unknown session | `hub.ts:1278`, `hub.ts:1762-1768` | O |
| -32003 | 턴 진행 중, 실행 중 삭제, 끼어들기 진행 중 | `hub.ts:1279-1280`, `hub.ts:1186`, `hub.ts:1511` | O |
| -32004 | `host_turn`, 끼어들기 뒤 10초 안에 멈추지 않음 | `hub.ts:2001-2004`, `hub.ts:1500-1510`, `hub.ts:1529-1530` | O |
| -32005 | `no_pending_steer` | `hub.ts:2006-2008` | O |
| -32010~-32014 | 업로드 | `uploads.ts:49-113` | O |
| -32020 | gjc SDK 실패. data.code는 gjc 코드, `host_outdated`, `profile_active`, `session_busy`, `config_not_flushed`, `approval_channel_unavailable`, `internal` | `hub.ts:1769-1781`, `hub.ts:1641`, `hub.ts:1670-1672`, `hub.ts:1657` | O |
| -32021 | tmux 인계 실패. `tmux_failed`, `tmux_window_exited`, `tmux_ready_timeout`, `tmux_handoff_failed` | `hub.ts:1098-1104`, `tmux.ts:24` | O |
| -32030 | `response_too_large`. data `{bytes,limit}` | `server.ts:250-254` | O |
| gjc 원본 | ACP 오류 `{code,message,data}`를 code·data 그대로 넘긴다 | `acp.ts:150-152`, `server.ts:259-264` | O |

### 3.9 OpenSnapshot과 재생 규칙

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 형태 | `{sessionId,cwd,configOptions,running,seq,reset,updates:[{seq,update}],permissions,permissionMode}` | `hub.ts:316-327`, `hub.ts:1204-1224` | O |
| reset 조건 | 다음 중 하나라도 참이면 reset: `forceReset`, 그 기기가 resync 대상, `afterSeq==0`, `afterSeq < firstSeq-1`, `afterSeq > seq`, `afterSeq < historySeq` | `hub.ts:1207-1209` | O |
| reset일 때 | 버퍼 전체를 보낸다. 아니면 `seq > afterSeq`인 것만 | `hub.ts:1219` | O |
| 버퍼 한도 | 5000개 또는 UTF-8 기준 24MiB(최소 1개는 남김). 넘치면 앞에서부터 버린다 | `hub.ts:349`, `hub.ts:779-786`, `hub.ts:1824` | O |
| load | 버퍼를 비우고 gjc의 전체 재생을 새 seq로 다시 쌓는다. 끝나면 `historySeq = seq` | `hub.ts:1125-1157` | O |
| 브리지 재시작 | 메모리 상태가 모두 사라지고 seq가 0부터 다시 시작한다. `afterSeq > seq`이면 reset | `hub.ts:740-768`, `hub.ts:1209` | O |
| running | `state.running`(브리지 턴) 또는 `hostRunning`(`session_info_update._meta.running`) | `hub.ts:2010-2012`, `hub.ts:814-818` | O |

---

## 4. 브리지↔gjc 프로토콜

### 4.1 ACP 전송

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 실행 | `--gjc` 문자열을 공백으로 나눈 argv(따옴표 처리 없음). env는 상속하고, cwd는 브리지 프로세스의 cwd(cli는 cwd를 넘기지 않음) | `cli.ts:49`, `acp.ts:54-61` | O |
| 프레이밍 | 한 줄에 JSON-RPC 2.0 하나. 쓸 때마다 flush. JSON이 아닌 줄은 무시 | `acp.ts:96-99`, `acp.ts:101-114`, `acp.ts:123-129` | O |
| id | 브리지 요청은 1부터 증가. gjc→브리지 요청은 gjc가 정한 id(예: 0)에 응답하며, 응답과는 `method` 필드 유무로 구분 | `acp.ts:79-86`, `acp.ts:129-140`, `fixtures/acp-echo-permission.trace` | O |
| 타임아웃 | **없음** | `acp.ts:79-86` | O |
| 종료 | stderr가 비워지기를 최대 500ms 기다린 뒤, 대기 중 요청을 모두 -32000으로 거절하고 `onExit`. stderr 꼬리는 8192자 | `acp.ts:63-72`, `acp.ts:116-121` | O |
| 역방향 요청 | `session/request_permission`만 처리하고 나머지는 -32601 | `hub.ts:720-721` | O |
| initialize | `{protocolVersion:1, clientCapabilities:{fs:{readTextFile:false,writeTextFile:false},terminal:false,_meta:{gjc:{permissionHandling:"prompt"}}}, clientInfo:{name:"gjc-mobile-bridge",version}}`. `agentInfo`를 저장 | `hub.ts:385-394` | O |

### 4.2 ACP 메서드

| 메서드 | 방향/종류 | params | 쓰는 곳 | 근거 | 표시 |
|---|---|---|---|---|---|
| `initialize` | 요청 | 4.1 참고 | 기동 | `hub.ts:385` | O |
| `session/new` | 요청 | `{cwd,mcpServers:[]}` | `session.new` | `hub.ts:1091` | O |
| `session/load` | 요청 | `{sessionId,cwd,mcpServers:[]}`. 전체 기록을 `session/update`로 재생 | open, reattach, release, delete 전 | `hub.ts:1148`, `hub.ts:1192` | O |
| `session/close` | 요청 | `{sessionId}` | tmux 인계, 걸린 턴 풀기 | `hub.ts:1096`, `hub.ts:1415` | O |
| `session/fork` | 요청 | `{sessionId,cwd,mcpServers:[]}` | fork | `hub.ts:1179` | O |
| `session/delete` | 요청 | `{sessionId}` | delete | `hub.ts:1194` | O |
| `session/prompt` | 요청 | `{sessionId,prompt}`. 결과 `{stopReason}`가 턴 끝 | prompt | `hub.ts:1297-1316` | O |
| `session/cancel` | **알림**(응답 없음) | `{sessionId}` | cancel, interrupt | `hub.ts:1371` | O |
| `session/set_config_option` | 요청 | `{sessionId,configId,value}`. boolean이면 `type:"boolean"`도 붙인다 | setConfig | `hub.ts:1575-1579` | O |
| `_gjc/sdk/query` | 요청 | `{sessionId,query:op,input}`. 결과 `{page:{items,complete}}`, 실패 `{ok:false,error}` | 조회 전부 | `hub.ts:1753`, `hub.ts:1759-1781` | O |
| `_gjc/sdk/control` | 요청 | `{sessionId,operation,input,confirm?}` | 제어 전부 | `hub.ts:1754-1758`, `hub.ts:1262` | O |
| `session/update` | gjc→알림 | `{sessionId,update}` | 스트림 | `hub.ts:506-513` | O |
| `session/request_permission` | gjc→요청 | `{sessionId,toolCall,options}`, 응답 `{outcome:{outcome:"selected",optionId}|{outcome:"cancelled"}}` | 승인 | `hub.ts:720-738`, `fixtures/acp-echo-permission.trace` | O |

### 4.3 SDK 연산

허용 목록(폰 passthrough):
- 조회: `context.get, usage.get, session.stats, session.metadata, session.last_assistant, todo.list, skill.list/state, models.list/current, queue.messages.list, workflow.gates.list, diff.list_files, diff.list_hunks, diff.read_hunk, goal.list/get, runtime.jobs.list, extensions.list, providers.list/active`
- 제어: `turn.steer, turn.btw, turn.follow_up, compaction.run, context.clear, session.rename, session.export_html, mode.goal.operate, model.set, thinking.set, service_tier.set, queue.message.remove, todo.replace, ask.answer, workflow.gate_answer, workflow.plan_approve, extension.set_enabled`
- 빠진 것: `turn.abort`, `turn.abort_and_prompt`, `retry.*`, `mode.plan.set`, `config.patch`
- 근거: `hub.ts:32-77`. 표시 O.

브리지가 스스로 보내는 SDK 호출:

| op | 종류 | 언제 | 근거 | 표시 |
|---|---|---|---|---|
| `session.stats` | query | 턴 시작·끝, 활성 중 1초마다(세션당 한 번에 하나) | `hub.ts:841-853` | O |
| `queue.messages.list` | query | 활성 중 1초마다, 붙잡아 둔 에코가 있으면 0.3초마다, interrupt 때 | `hub.ts:860-875`, `hub.ts:537-545`, `hub.ts:1549-1552` | O |
| `ask.requests.list` | query | 트랜스크립트에 미응답 ask가 있는 동안 1초마다. `host_outdated`가 오면 멈춘다 | `hub.ts:922-966` | O |
| `runtime.capabilities` + `context.get` | query | cancel 판단, 걸린 턴 감시(15초 간격) | `hub.ts:1381-1398`, `hub.ts:1440-1463` | O |
| `runtime.capabilities` | query | `/btw`마다(캐시 안 함) | `hub.ts:1717-1740` | O |
| `ask.answer` | control | 폰이 호스트 ask 카드에 답할 때 | `hub.ts:1007-1023` | O |
| `permission_mode.set` | control | 모드 변경, 세션 load 뒤 다시 적용 | `hub.ts:1261-1270`, `hub.ts:1163` | O |
| `thinking.set` | control | `setConfig(thinking)` | `hub.ts:1591-1602` | O |
| `queue.message.remove` | control | interrupt 뒤 남은 steer 제거 | `hub.ts:1533-1536` | O |
| `config.patch` | control(internal) | `model.setRole`. **쉬는 세션에 실어 보낸다** | `hub.ts:1647-1648`, `hub.ts:1663-1673` | O |
| `turn.btw` / `btw.ask` | control | `/btw`. capabilities에 따라 고른다 | `hub.ts:1726-1739`, `docs/BTW.ko.md:30-37` | O |
| `{ok:false}` 변환 | — | 메시지에 `SDK session attachment is stale`이 있으면 -32002(그리고 loaded=false). `unknown_operation`이면 -32020 `host_outdated`. 그 밖은 -32020 + gjc code | `hub.ts:1759-1781` | O |

### 4.4 다중화와 수명

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 단일 ACP | 모든 폰·세션이 ACP 프로세스 하나를 쓴다. 세션은 `sessionId`로 구분 | `hub.ts:369-375`, `hub.ts:740-768` | O |
| 기동 실패 | 백오프 1초에서 두 배씩, 최대 30초 | `hub.ts:400-404`, `hub.ts:412` | O |
| 종료 처리 | ACP로 받은 승인은 cancelled로 끝내고, 채널 승인 카드는 내리기만 한다. 모든 세션 loaded=false. 실행 중이던 세션에 `x_gjcm_agent_exit`. tmux 세션이 있으면 바로 재기동 | `hub.ts:407-432` | O |
| 재부착 | 기동 뒤 `@gjcm_session` 태그가 붙은 tmux 창의 세션을 조용히 load | `hub.ts:445-458` | O |
| 브로커 소실 | 오류에 "outcome is uncertain after the frame was sent"가 있고 실행 중 턴·대기 승인이 없으면 프로세스를 버린다 | `hub.ts:466-474` | O |
| SIGHUP 재시작 | 실행 중 턴, `remoteAskAnswers`, 대기 승인이 모두 0일 때만 | `hub.ts:481-502`, `cli.ts:75-78` | O |
| 권한 모드 | gjc는 attach할 때마다 prompt로 되돌리므로 브리지가 모드를 기억해 load 뒤 다시 적용 | `hub.ts:161-166`, `hub.ts:1160-1163` | O |
| 끼어들기 조립 | `queue.messages.list` → `session/cancel` → 최대 10초 정착 대기 → 남은 steer 제거 → 아직 전달 안 된 steer만 새 prompt로 | `hub.ts:1521-1547` | O |
| 걸린 턴 풀기 | 터미널 턴 뒤의 폰 턴이고 호스트가 쉬면: `session/close` → 5초 안에 정착하지 않으면 직접 cancelled로 끝냄 → 조용히 다시 load | `hub.ts:1407-1435`, `hub.ts:1440-1463` | O |
| 에코 붙잡기 | 터미널 턴 중의 폰 프롬프트는 `user_message_chunk` 에코를 대기열에서 빠질 때까지 붙잡는다(유예 1.5초) | `hub.ts:523-573`, `hub.ts:282-285` | O |

### 4.5 세션 CLI(tmux 승인 채널)

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 명령 | `<gjc에서 --mode=acp를 뺀 argv> sdk session raw control <sid> --op <op> --json-input <json> --json`, 또는 `… query <sid> --query <q> --json`. cwd = 세션 cwd. `GJC_CODING_AGENT_DIR`를 넘긴다 | `sdk-cli.ts:35-51`, `tmux.ts:50-63` | O |
| 결과 | stdout JSON `{ok:true,result}`. 실패는 `{ok:false,error}` 또는 command-error 봉투 | `sdk-cli.ts:53-67` | O |
| 비용 | 호출마다 gjc를 띄우므로 2.2~3.8초. 20초 넘으면 kill | `sdk-cli.ts:6`, `sdk-cli.ts:26`, `sdk-cli.ts:51` | O |
| 쓰는 연산 | `permission.channel.set{enabled:true}`, `permission.requests.list`, `permission.respond{sessionId,id,optionId}` | `hub.ts:588`, `hub.ts:636`, `hub.ts:711` | O |
| 읽는 시점 | 대기 중인 tool_call이 오면. 트리거당 최대 4번, 1초 간격 | `hub.ts:600-665`, `hub.ts:242-243` | O |

### 4.6 tmux(opt-in)

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 공통 | 모든 호출에 `tmux -N`을 붙여 서버를 시작하지 않는다 | `tmux.ts:110-120` | O |
| 사용 가능 판단 | `list-sessions`가 실패하면 tmux 없이 ACP로 연다 | `tmux.ts:122-126`, `hub.ts:1089-1090` | O |
| 창 생성 | `has-session`, 그다음 `new-window -d` 또는 `new-session -d`. `-c cwd`(`#`→`##`), `-e GJC_CODING_AGENT_DIR=…`, 명령 `<tui> --resume <sid>`. 생성은 한 번에 하나 | `tmux.ts:132-145`, `tmux.ts:176-200` | O |
| 태그 | 창 옵션 `@gjcm_session=<sid>` | `tmux.ts:40`, `tmux.ts:192` | O |
| 준비 판단 | `<cwd>/.gjc/state/sdk/<sid>.json`의 `pid`가 창 pane pid의 자손이 될 때까지. 200ms 간격, 30초 제한 | `tmux.ts:202-219`, `tmux.ts:35-36` | O |
| 순서 | ACP `session/new` → `session/close` → tmux 창 → `session.open`(load) | `hub.ts:1091-1106` | O |
| 세션 이름 | `^[A-Za-z0-9_-]+$` | `tmux.ts:38`, `tmux.ts:41` | O |

### 4.7 저장된 세션 목록

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 원천 | `<agentDir>/sessions/<bucket>/*.jsonl` 중 크기가 0보다 큰 파일. ACP `session/list`는 쓰지 않는다 | `saved-sessions.ts:4-15`, `saved-sessions.ts:116-146` | O |
| 헤더 | 첫 레코드 `{type:"session",id,cwd,title?}`. 앞 64KiB만 읽는다 | `saved-sessions.ts:31`, `saved-sessions.ts:150-170` | O |
| 패치 | 뒤에 붙는 `header_patch`를 이어서 스캔하고 마지막 것이 이긴다 | `saved-sessions.ts:11-15`, `saved-sessions.ts:32-34` | O |
| 페이지 | 최신순(mtime). cursor = 10진 offset 문자열. limit은 1~200 사이(기본 50) | `saved-sessions.ts:69-91` | O |

### 4.8 업로드

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 경로 | `GJCM_HOME/uploads/<sid>/<uuid 앞 8자>-<정리한 이름>`, 임시 `.<name>.part`. 디렉터리 0700, 파일 0600 | `uploads.ts:51-70` | O |
| 한도 | 파일 25MiB, 청크 512KiB. sid는 `^[A-Za-z0-9._-]{1,128}$` | `uploads.ts:14-16` | O |
| 소유 | 연결 id에 묶인다. 연결이 끊기면 미완료분 삭제 | `uploads.ts:101-115`, `server.ts:314` | O |
| 프롬프트 연결 | 이미지는 inline `image` 블록, 그 밖의 파일은 `resource_link`(file:// uri) | `uploads.ts:1-7`, `test/e2e-gjc.test.ts:139-158` | O |

### 4.9 처리량과 상태

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 기준 값 | `session.stats` items의 `output` 합(누적) | `hub.ts:2015-2024`, `throughput.ts:64-80` | O |
| 추정 | 마지막 usage 이후 스트리밍된 텍스트: ASCII/4 + 그 밖의 글자×0.7 | `throughput.ts:15-23` | O |
| 모델 시간 | 경과 시간에서 도구 실행 시간을 뺀 값. 1초보다 짧으면 1초로 친다. 소수 첫째 자리로 반올림 | `throughput.ts:98-107` | O |
| 대기열 | `queue.messages.list` items의 `{id,text,mode}`. 쉬는 중에는 빈 배열 | `hub.ts:2037-2055`, `hub.ts:827` | O |

### 4.10 호스트 ask(트랜스크립트 스캔)

| 항목 | 계약 | 근거 | 표시 |
|---|---|---|---|
| 이유 | TUI가 소유한 턴의 ask·승인은 ACP로 오지 않는다 | `host-asks.ts:1-11` | I(주석의 실측 기록) |
| 스캔 | 트랜스크립트 끝 1MiB. assistant의 `toolCall name=ask` 중 `toolResult`가 없는 것 | `host-asks.ts:15`, `host-asks.ts:34-85` | O |
| 답하기 | 호스트가 `ask.requests.list`를 지원하면 selector 질문을 카드로 보이고, 답은 `ask.answer {id, answer:{kind:value|control}}` | `host-asks.ts:171-227`, `hub.ts:968-1023` | O |

---

## 5. 상태와 파일

| 위치 | 내용 | 접근 | 근거 | 표시 |
|---|---|---|---|---|
| `GJCM_HOME`(기본 `~/.gjc-mobile`) | 디렉터리 0700. 시작할 때 chmod | 읽고 씀 | `state.ts:34-45` | O |
| `host.json` | `{v:1,hostId(랜덤 12B b64url),publicKey,privateKey}`(X25519 raw b64url). 없으면 생성 | 읽고 씀 | `state.ts:51-69` | O |
| `devices.json` | `[{deviceKey,name,pairedAt,lastSeenAt?}]` | 프레임마다 읽음 | `state.ts:14-19`, `state.ts:71-101` | O |
| `pairings.json` | `[{id,secret,expiresAt,reusable?}]` | hello마다 읽음 | `state.ts:21-27`, `state.ts:103-134` | O |
| 쓰기 방식 | `<file>.<pid>.tmp`에 0600으로 쓴 뒤 rename(원자적). 잠금 없음 | — | `state.ts:142-146` | O |
| `uploads/` | 4.8 참고. **커밋된 파일은 지우지 않는다** | 씀 | `uploads.ts:85-109` | O |
| `<agentDir>` | `GJC_CODING_AGENT_DIR` 또는 `~/.gjc/agent` | — | `cli.ts:51` | O |
| `<agentDir>/sessions/**.jsonl` | 목록·ask 스캔 | 읽기만 | `saved-sessions.ts:66-67`, `hub.ts:885` | O |
| `<agentDir>/config.yml` | `modelRoles`, `task.agentModelOverrides`, `modelProfile.default` | 읽기만(쓰기는 gjc `config.patch`) | `hub.ts:1850-1870` | O |
| `<cwd>/.gjc/state/sdk/<sid>.json` | 세션 호스트 endpoint의 `pid` | 읽기만 | `tmux.ts:153`, `tmux.ts:204`, `tmux.ts:221-228` | O |
| 메모리 | 세션 맵·버퍼·승인·구독. 재시작하면 사라진다. 세션 항목은 delete 외에는 지우지 않는다 | — | `hub.ts:335-345`, `hub.ts:1195` | O |
| 로그 | stdout에 ISO 시각을 붙여 기록. 프롬프트 본문은 남기지 않고, 5초 이상 걸린 RPC와 실패한 RPC만 기록 | — | `cli.ts:47`, `server.ts:34-48`, `server.ts:255-262` | O |
| `logs/bridge.log` | README는 append한다고 하지만 unit 파일에는 리다이렉트가 없다 | — | `bridge/README.md:18`, `deploy/gjcm-bridge.service:18` | U |

환경변수:

| 변수 | 쓰임 | 근거 | 표시 |
|---|---|---|---|
| `GJCM_HOME` | 상태 디렉터리 | `state.ts:35` | O |
| `GJCM_HOST_NAME` | 오퍼의 name, `host.info`의 hostName | `offer.ts:27`, `hub.ts:1052` | O |
| `GJC_CODING_AGENT_DIR` | 에이전트 디렉터리. tmux 창과 CLI 자식에도 넘긴다 | `cli.ts:51`, `hub.ts:353-354`, `sdk-cli.ts:46` | O |
| `GJC_ACP_SESSION_READINESS_TIMEOUT_MS` | 공식 gjc는 읽지 않는다(로컬 패치 0002 빌드만) | `deploy/gjcm-bridge.service:12-15`, README "gjc 요구 사항" 절 | I |
| `GJCM_TEST_*` | 테스트 하네스 전용: AGENT, CWD, TMUX, STUCK_TURN_MS, MAX_BUFFERED_BYTES, DEMO_ENDPOINT | `test/serve-fixture.ts:13-28` | O |

---

## 6. CLI

| 명령 | 옵션(기본값) | 동작 | 근거 | 표시 |
|---|---|---|---|---|
| `serve` | `--host 0.0.0.0`, `--port 7787`, `--cwd`(홈), `--gjc "gjc --mode=acp"`, `--tmux-session`, `--demo-endpoint` | 서버를 띄우고 "listening" 로그를 찍은 뒤 ACP를 기동(실패해도 계속 실행) | `cli.ts:21-39`, `cli.ts:46-80` | O |
| `pair` | `--port`, `--endpoint`(여러 번 가능), `--ttl-min 10`, `--png FILE`, `--reusable` | 코드 생성 → 엔드포인트 탐색(없으면 exit 1) → 터미널 QR + URL + 안내. `--png`면 512px PNG | `cli.ts:81-99` | O |
| `devices` | — | `deviceKey 앞 12자  name  paired=…  lastSeen=…` | `cli.ts:100-105` | O |
| `revoke` | `<prefix|name>` | 인자가 없으면 exit 2. 결과 출력 | `cli.ts:106-115` | O |
| 그 밖 | — | 사용법 출력. `help`면 exit 0, 아니면 2 | `cli.ts:116-118` | O |
| 신호 | SIGINT/SIGTERM → `hub.stop` + `server.stop(true)` + exit 0. SIGHUP → 쉬게 되면 ACP 재시작 | `cli.ts:67-78` | O |
| 운영 | systemd: `bun src/cli.ts serve … --cwd /home/gajae/projects`, `Restart=on-failure` 3초 | `deploy/gjcm-bridge.service:16-20` | O |
| 배포 | `bridge-v<ver>` 태그 → npm 워크플로 | `bridge/README.md:16` | I(워크플로 파일은 읽지 않음) |

상태 파일을 공유하므로 `pair`·`devices`·`revoke`는 실행 중인 `serve`와 별개 프로세스로 같은 `GJCM_HOME`을 고친다. `serve`는 매번 파일을 다시 읽으므로 즉시 반영된다(`state.ts:71-81`, `state.ts:115-134`). O.

---

## 7. 멈춤·실패 지점

### 7.1 gjc `ordered` 세션별 제어 체인에 걸리는가

배경: gjc 세션 호스트는 `ordered` 제어를 세션마다 한 줄로 처리한다. `turn.steer`와 `retry.now`는 예외다. 턴 중의 `model.set`은 턴이 끝날 때까지 줄을 잡고, 그 뒤에 온 `ask.answer` 같은 제어도 막는다. 출처는 다른 조사 문서다(`appclone/build-log.md:77`, `appclone/bugs.md:31-35`, `recon/09-sdk-remote-commands.md:40`). 이 저장소 밖의 근거이므로 **I**로 둔다.

| 경로 | 이 브리지에서 일어나는 일 | 근거 | 표시 |
|---|---|---|---|
| `_gjc/sdk/control`이 그 체인을 지나가는가 | 브리지 주석에 실측 기록이 있다: `config.patch`가 "바쁜 세션에서 턴이 끝날 때까지 막히고 약 40초 뒤 `uncertain_after_send`". 같은 ACP 경로가 체인에 걸린다는 뜻 | `hub.ts:1627-1630` | I |
| `config.patch`(`model.setRole`) | **회피한다.** 요청한 세션이 바쁘면 다른 쉬는 세션에 실어 보내고, 쉬는 세션이 없으면 바로 -32020 `session_busy` | `hub.ts:1647-1648`, `hub.ts:1663-1673`, `test/bridge.test.ts:405-415` | O |
| `model.set`(폰 `sdk.control`) | **걸린다.** 허용 목록에 있고 `sdk()`는 턴 상태를 검사하지 않는다. 턴 중에 보내면 턴 끝까지 막힌다(브리지 쪽에서 무한 대기, gjc ACP 타임아웃 약 40초 추정) | `hub.ts:67`, `hub.ts:1681-1714` | O(통과) / I(막힘) |
| 현재 앱이 `model.set`을 보내는가 | iOS·Android 소스에서 `model.set` 호출을 찾지 못했다. 모델 변경은 `session.setConfig(model)` 경로 | `ios/App/ChatModel.swift:628`(op는 동적), `docs/ARCHITECTURE.ko.md:103` | O(검색 결과) |
| 브리지 자신의 제어가 뒤에 줄 서는가 | `ask.answer`, `permission_mode.set`, `queue.message.remove`, `thinking.set`, `btw.ask/turn.btw`가 같은 `_gjc/sdk/control`을 쓴다. 앞에 `model.set`이 서 있으면 함께 막힌다. `thinking.set`과 `turn.steer`는 ordered가 아니어서 빠르다는 측정이 있다 | `hub.ts:1010`, `hub.ts:1262`, `hub.ts:1535`, `hub.ts:1598`, `appclone/build-log.md:77` | I |
| 교착 시나리오(U-01과 같은 모양) | tmux/TUI 세션 + `ask.requests.list`를 지원하는 호스트. ask 대기 중 폰이 `model.set` → 폰이 ask 카드에 답 → `ask.answer`가 줄 뒤에 섬 → 턴은 답을, 답은 `model.set`을, `model.set`은 턴을 기다린다. 브리지는 실패하면 카드를 다시 보여 주므로 계속 막히고, `remoteAskAnswers>0`이라 SIGHUP 재시작도 막힌다. 풀려면 터미널에서 답하거나 Esc | `hub.ts:968-1023`, `hub.ts:498` | I |
| ACP 승인 응답(`session/request_permission`)도 체인을 지나는가 | 모른다 | — | U |
| 그 밖의 허용 제어 중 ordered이면서 턴을 기다리는 것 | `compaction.run`(압축이 끝난 뒤 응답), `context.clear`, `session.rename`, `mode.goal.operate`, `service_tier.set`, `todo.replace`, `workflow.gate_answer`, `permission_mode.set` 각각을 확인하지 못했다 | `recon/09-sdk-remote-commands.md:60` | U |
| 연결은 막히는가 | 아니다. 프레임마다 따로 디스패치하므로 같은 폰의 ping 등은 계속 처리된다 | `server.ts:304` | O |

Rust 재구현이 지킬 것: 제어 op마다 `{턴 중 허용, ordered 여부, 턴을 기다리는지}` 표를 두고, 턴 중의 `model.set` 같은 변경 연산은 거절하거나 턴이 끝난 뒤 적용한다(`appclone/build-log.md:84`의 add-on 정책과 같은 방향). I.

### 7.2 "턴을 시작한 연결만 `turn.abort`" 규칙

| 항목 | 이 브리지 | 근거 | 표시 |
|---|---|---|---|
| `turn.abort` 사용 | 안 쓴다. 허용 목록에 없고, 주석은 "ACP에서 `uncertain_after_send`, 약 80초 대기"라고 적는다 | `hub.ts:32-37`, `hub.ts:1470-1474`, `bridge/README.md:40` | O |
| 멈춤 수단 | ACP `session/cancel` 알림. 끝은 `session/prompt` 결과(`cancelled`)로 확인 | `hub.ts:1367-1373` | O |
| 소유자 | 폰이 시작한 턴은 모두 ACP 프로세스의 세션 attachment가 소유한다. 브리지는 연결별 소유를 검사하지 않으므로 **어느 폰이든** 폰 턴을 멈출 수 있다 | `server.ts:120-125`(clientId를 넘기지 않음) | O |
| 터미널이 시작한 턴 | 바로 -32004 `host_turn`(cancel, interrupt 모두) | `hub.ts:1355-1364`, `hub.ts:1500-1504`, `hub.ts:2001-2004` | O |
| 터미널 턴 뒤에 들어간 폰 프롬프트 | gjc가 그 턴의 steer로 대기열에 넣는다. `session/cancel`을 보내면 사진째 지워지므로 거절한다. 호스트가 쉬면 `#releaseTurn` | `hub.ts:1283`, `hub.ts:1352-1364`, `hub.ts:1505-1510` | O |
| gjc ACP가 스스로 호스트하는 세션(`sdk`) | 그냥 `session/cancel`을 보낸다 | `hub.ts:1360-1365`, `hub.ts:1388-1392` | O |
| 판단 불가일 때 | 다른 턴 뒤에 들어간 폰 턴이면 거절, 나머지는 cancel | `hub.ts:1363` | O |
| 재부착 뒤 | close나 load로 attachment가 바뀌면 이전 턴의 소유권은 넘어오지 않는다고 본다. 그래서 release는 cancelled로 끝내고 새 attachment에서 시작한다 | `hub.ts:1407-1435` | I |
| Rust 함의 | ACP를 쓰지 않고 SDK WS로 직접 붙는다면, 턴 시작·멈춤 제어를 **세션마다 오래 사는 연결 하나**로 보내야 한다. 요청마다 연결을 새로 열면 `no_active_turn`이 된다 | `appclone/build-log.md:79`, `appclone/build-log.md:85` | I |

### 7.3 대기·제한 값

| 지점 | 값 | 근거 | 표시 |
|---|---|---|---|
| ACP 요청 | 브리지 쪽 타임아웃 없음 | `acp.ts:79-86` | O |
| 승인 대기 | 브리지 쪽 타임아웃 없음. 폰이 하나도 없으면 무기한 | `hub.ts:720-738` | O |
| gjc 쪽 승인·SDK 타임아웃 | SDK는 약 40초(주석). 승인은 모름 | `hub.ts:1628` | I / U |
| 핸드셰이크 | 15초 | `server.ts:49` | O |
| WS idle | 240초, Bun 자동 ping | `server.ts:285-286` | O |
| `session.new` | 중간값 6.2초(4.7~13.8초), tmux는 15~23초 | `docs/ARCHITECTURE.ko.md:75` | I(실측 기록) |
| 콜드 재개 | 공식 gjc는 22초에서 실패할 수 있다 | `bridge/README.md` "gjc 요구 사항" 절 | I |
| 끼어들기 정착 | 10초 | `hub.ts:1814` | O |
| 걸린 턴 판단 | 15초 간격으로 두 번 연속 쉼 + 그 사이 업데이트 없음. close 정착 5초 | `hub.ts:1816-1818` | O |
| config 저장 확인 | 100ms 간격으로 최대 5초 | `hub.ts:1652-1660`, `hub.ts:1813` | O |
| 세션 CLI | 호출당 2.2~3.8초, 20초에 kill | `sdk-cli.ts:6`, `sdk-cli.ts:26` | O |
| tmux 준비 | 30초 | `tmux.ts:35` | O |
| ACP 재기동 | 1초→30초 | `hub.ts:402` | O |

### 7.4 실패 처리 요약

| 상황 | 결과 | 근거 | 표시 |
|---|---|---|---|
| ACP 사망 | 대기 요청 -32000, 실행 중 세션에 `x_gjcm_agent_exit`, ACP 승인은 cancelled, 다음 요청 때 재기동(tmux 세션이 있으면 즉시) | `acp.ts:63-72`, `hub.ts:407-432` | O |
| attachment stale | -32002 `session_reload_required`. 폰이 다시 open | `hub.ts:1762-1768`, `hub.ts:1311` | O |
| 32MiB 넘는 이벤트 | 버린다(폰은 그 업데이트를 놓친다). 재연결 스냅샷으로 복구 가능한지는 버퍼 한도에 달렸다 | `server.ts:89-95` | O |
| 대기 승인이 남아 있음 | SIGHUP 재시작이 무기한 미뤄진다 | `hub.ts:498` | O |
| 걸린 폰 턴 | 자동 풀기. TUI 호스트에는 영향 없음 | `hub.ts:1407-1463` | O |
| preflight 취소 | `stopReason:"cancelled", undelivered:true` | `hub.ts:89-94`, `hub.ts:1313` | O |
| 프레임마다 파일 I/O | `devices.json`을 동기로 읽고 파싱 | `server.ts:233`, `state.ts:79-81` | O |

---

## 8. 동등성 픽스처

| 픽스처 | 고정하는 것 | Rust 쪽 쓰임 | 근거 | 표시 |
|---|---|---|---|---|
| `fixtures/e2ee-vector.json` | 고정 키(host·device·clientEph 비밀키, serverEph 공개키), Nc=0x01×16, Ns=0x02×16, `c2s/s2c`, s2c 프레임 2개(ctr 0 = 한글·이모지 `session.update`, ctr 1 = `{}`), 페어링 secret=0x07×32와 proof | 클라이언트 쪽 키 유도, 프레임 열기, HMAC를 바이트 단위로 재현. 서버 쪽은 serverEph 비밀키가 없으므로 seal과 키 유도를 같은 입력으로 비교 | `test/gen-e2ee-vector.ts:18-52` | O |
| `fixtures/acp-echo-permission.trace` | gjc 0.18.7 ACP 실제 왕복: initialize → session/new → session/prompt → tool_call(pending) → `session/request_permission`(id 0) → 응답 → tool_call_update → message chunk → `{stopReason:"end_turn"}` | ACP 클라이언트 파서와 역방향 요청 처리 | `fixtures/acp-echo-permission.trace:1-24` | O |
| `test/bridge.test.ts` + `test/fake-acp-agent.ts` | 블랙박스 WS 시나리오: 페어링, 재연결 afterSeq, 턴 거절, 프롬프트 한도, 버퍼 바이트, 응답 한도, 설정, 권한 모드, model.setRole, stale, 목록, fork/delete, 브로커 소실, interrupt, host_turn, 에코 붙잡기, release, 호스트 ask, status, SIGHUP, SDK 허용 목록, /btw, 업로드 | 하네스는 `serve-fixture.ts`(TS 내부 생성자)를 띄운다. Rust 바이너리가 같은 env(`GJCM_HOME`, `GJCM_TEST_*`)를 받고 stdout 첫 줄에 `{"port":N}`을 찍으면 테스트를 거의 그대로 재사용할 수 있다 | `test/helpers.ts:17-45`, `test/serve-fixture.ts:13-44` | O(구조) / I(재사용 가능성) |
| `test/tmux.test.ts` | tmux 인계, 승인 채널, 재부착 | tmux 설치 필요 | `test/tmux.test.ts:75-374` | O |
| `test/demo.test.ts` + `demo/demo-agent.ts` | 심사용 데모 흐름, `/offer` | 같은 하네스 | `test/helpers.ts:10`, `test/helpers.ts:30` | O |
| `test/e2e-gjc.test.ts`, `test/e2e-btw.test.ts` | 실제 gjc: 승인, allow 모드, 이미지, resource_link, 목록, SDK, fork/delete, BTW | `GJCM_E2E=1`, 실제 gjc 필요 | `test/e2e-gjc.test.ts:81-197` | O |
| `test/crypto.test.ts` | 양쪽 키 일치, 잘못된 호스트 키, 변조·재전송 거부 | 단위 테스트 | `test/crypto.test.ts:15-45` | O |
| `test/saved-sessions.test.ts`, `test/throughput.test.ts` | 목록 정렬·header_patch, tok/s 계산 | 단위 테스트 | 각 파일 | O |

---

## 9. 최소 수직 슬라이스 (순서만)

1. `crypto`: X25519, HKDF, AES-GCM 프레임, HMAC. `e2ee-vector.json`을 재현.
2. `state`: `GJCM_HOME`의 세 JSON 파일을 같은 형식으로 읽고 쓰기(tmp+rename, 0600). `pair`/`devices`/`revoke` CLI.
3. WS 서버: `/health`, `/ws`, hello/welcome/error, 4400/4401/4403/4408, 15초 타임아웃, 프레임마다 병렬 디스패치, `ping`/`host.info`.
4. ACP 클라이언트: 자식 프로세스, NDJSON, initialize, 역방향 `session/request_permission`, 종료 처리.
5. `session.new` → `session.prompt` → `session.update`(seq) → `x_gjcm_turn_end`, 그리고 `permission.request`/`respond`/`resolved`. `acp-echo-permission.trace`로 확인.
6. 재생 버퍼와 `session.open{afterSeq}`, reset 규칙, `session.close`, 32MiB/24MiB 한도.
7. `session.cancel`(브리지 턴만) + `host_turn` 거절 골격.
8. `session.list`(트랜스크립트 헤더·patch), fork, delete.
9. `setConfig`(thinking 지름길), `setPermissionMode`(load 뒤 재적용), `sdk.query/control` 허용 목록과 오류 변환. 7.1의 op 정책 표를 이 단계에서 넣는다.
10. 업로드.
11. 1초 상태 틱(`session.stats`, `queue.messages.list`), tok/s.
12. interrupt 조립, 에코 붙잡기, 걸린 턴 풀기.
13. 호스트 ask, tmux 인계, 세션 CLI 승인 채널, 재부착, SIGHUP 재시작, /btw 분기, 데모 `/offer`.

---

## 10. 미확인(unknown)

| 항목 | 이유 | 확인 방법 |
|---|---|---|
| HEAD 커밋과 dev·main의 관계 | 객체를 풀지 않았다 | `git log`(이번에는 금지) |
| 허용 제어 중 어느 것이 ordered이고 턴 끝을 기다리는지 | gjc 소스를 이번 범위에서 보지 않았다 | gjc `operation-registry.ts`의 idempotency 열과 `withSdkControlMutation` 호출처 |
| ACP `session/request_permission` 응답과 `session/set_config_option`이 ordered 체인을 지나는지 | 코드와 문서 모두 언급이 없다 | 턴 중 `model.set` 뒤 승인 응답 지연 측정 |
| gjc 쪽 ACP 승인 타임아웃, SDK 요청 타임아웃의 정확한 값 | 주석의 "약 40초"뿐 | gjc acp-agent 소스 |
| ACP가 직접 호스트한 세션에서 ACP가 죽은 뒤 턴이 어떻게 되는지 | 코드는 버퍼에 종료만 표시한다 | 실측 |
| `logs/bridge.log` append 방식 | unit 파일에 리다이렉트가 없다 | 운영 호스트 설정 |
| `deploy/gjcm-demo.service`의 정확한 줄 수와 내용 | 이번에 다시 읽지 않았다 | 파일 읽기 |
| 앱 쪽 요청 타임아웃과 재연결의 정확한 구현 | 범위 밖(iOS/Android) | `ios/Core/.../BridgeClient.swift` |
| 테스트 통과 여부 | 실행 금지 | `bun test` |
| `.git/packed-refs`의 줄 번호 | 읽을 때 줄을 기록하지 않았다 | 파일 다시 읽기 |
