2026-11-21 02:12:22 시작: ACP 색인·브로커 경로 조사
- 원본 ACP 브로커·색인 사용 지점 조사 끝(아래 표). 기준선 acp_probe main 측정 시작.
- 기준선(변경 전 디버그 바이너리 사본 /tmp/acpi-base-gjcn): main 단계 57, 원본끼리 집합 57/57, 원본 대 재구현 집합 53/57 순서 50/57 (원래 29/35 표기는 옛 단계 수)
- 구현: acp/broker.rs 신설(list·endpoint·launch·close·delete), session.rs Lifecycle, agent.rs attach/attach_live/list/close/delete 브로커 경로. 저장 기록 경로는 브로커 `session.list`의 `savedSession`(resolveSessionId+cwd)으로 찾는다(원본 `#resolveSavedSession`). 브로커가 없을 때(Unavailable)만 gjc_session으로 직접 찾아 직접 띄운다

## 원본 ACP의 브로커·색인 사용 지점 (acp-agent.ts)
- `#brokerConnection` 4602-4660: `ensureBroker`+`readSdkBrokerDiscovery`로 연결, 발견 파일이 바뀌면 재연결.
- `listSessions` 2077: 브로커 `session.list` 전체(`collectAcpSessionList` 413) → 임시 세션 제외 → `paginateAcpSessions` 482(cwd 좁히기, 50건 쪽, offset 커서).
- `#attachExisting`→`#resolveExistingAttachment` 3540-3590 + `#scopedBrokerSession` 3597: 색인이 live면 endpoint에 붙음, 아니면 `#resolveSavedSession` 4667(`session.list resolveSessionId`)로 경로를 얻어 `session.resume`.
- `newSession` 1948 / `unstable_forkSession` 2041: `session.create`·`session.fork`(`readinessTimeoutMs` 22000) 뒤 `#attach`(endpoint).
- `#attachEndpoint` 3660-3750: `runtime.capabilities`의 `primaryControlSurface`(startup-provenance.ts)가 `sdk`면 소유(`#ownedSessionIds`), `cli`면 터미널 호스트가 수명을 쥐어 허락·임대를 건드리지 않음.
- `closeSession` 2113 / `#teardownSession` 4535: 소유한 세션만 브로커 `session.close`, 아니면 붙임만 해제. `#dispose` 6540: 연결 종료 때는 `closeRemote=false`(호스트 유지).
- `deleteSession` 2127: 터미널 호스트 세션은 `operation_prohibited`, 소유 세션은 close 뒤 `session.delete`.

## 이번 변경 (재구현)
- 새 `broker.rs`: `gjc_sdk::broker` 블로킹 클라이언트를 `spawn_blocking`으로 호출(list/endpoint/launch/close/delete), `paginate`(원본 `paginateAcpSessions`).
- `session.rs`: `Lifecycle{Direct,Broker,Foreign}`. `agent.rs`: `attach`가 브로커 `session.create/resume/fork`+`get_endpoint`로 호스트를 얻고, `session/load|resume`은 `attach_live`가 색인의 live 호스트에 먼저 붙음(호스트 이중 기동 방지), `session/list`는 브로커 색인, `session/close`는 소유한 호스트만 `session.close`, 연결 종료는 브로커 호스트 유지, `session/delete`는 close 뒤 `session.delete`(터미널 호스트는 거절).
- 직접 띄우기 유지 조건: 브로커 사용 불가(운영 agent-dir에서 Rust 브로커 금지·`GJC_SDK_BROKER_AUTOSTART=0`), 임시 세션(Rust 브로커 `ephemeral_unsupported`), `--session-dir`(브로커가 호스트에 못 넘김).
- 새 대본 `parity/acp_probe.py broker`: 목록·두 번째 연결의 live attach·호스트 수(`live_hosts`)·닫은 뒤 이어받기.

## 측정
- main: 변경 전 집합 53/57 → 후 54/57(list_after_delete 일치).
- broker 대본: 변경 전 12/20(두 번째 연결의 load가 호스트를 하나 더 띄움: hosts_after_peer_load 원본 1/재구현 2) → 후 17/20, 호스트 수 4지점 모두 원본과 일치.
- mobile_e2e rust 27/27. cargo test -p gjc-cli acp 28 통과. clippy 손댄 파일 새 경고 0.

## 남은 차이
- 원본은 두 번째 ACP가 live sdk 세션에 load하면 `provider_lease_conflict`(첫 ACP가 `permission` 임대 보유)로 거절. 재구현 ACP는 허락을 `permission.channel.set`로 처리하고 `permission` provider 임대를 잡지 않아 둘 다 붙는다.
- 저장 기록 경로는 브로커 `savedSession`으로 찾는다(`gjc-broker/ops_list.rs`·`managed_scope.rs`·`recap.rs`). 브로커가 `session.resume|fork`에서 기록을 다시 검증한다. 브로커가 안 뜨는 직접 띄우기 경로만 `gjc_session::session::list`.
- 임시(ephemeral) 세션·MCP 서버는 브로커 미지원이라 직접 경로(`ephemeral_unsupported`).
- delete: 원본 `cleanup_pending` 대비 Rust 브로커는 `ambiguous` 거절(브로커 쪽 차이, 코드는 그대로 전달).
