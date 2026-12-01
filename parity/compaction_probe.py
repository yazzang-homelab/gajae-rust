#!/usr/bin/env python3
"""컨텍스트 유지보수(compaction) 탐침.

모의 Anthropic 프로바이더가 둘째 턴에서 큰 `usage`를 돌려주어 임계 초과를 일으킨다.
요청 본문, json 모드 이벤트, 세션 파일을 `<out>`에 남긴다.

    python3 compaction_probe.py <out> <binary> [--window N] [--big N] [--mode json|text]
    python3 compaction_probe.py --compare <원본 out> <재구현 out>
"""
import glob
import json
import os
import re
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(os.environ.get("GJC_COMPACTION_PORT", "18477"))
D = os.environ.get("GJC_COMPACTION_DIR", "/tmp/gjc-parity-compaction")
WORK = D + "/work"

# 시나리오: `turns`는 턴마다 (도구 호출 또는 None, input_tokens). None인 input_tokens는 `--big` 값이다.
# `prompts`는 차례로 넣는 프롬프트(기본 하나), `config`는 config.yml에 덧붙이는 줄, `fail_summary`는 요약 요청에 400을 준다.
BIG = None
OVERFLOW_BODY = '{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250000 tokens > 40000 maximum"}}'
# 사용 한도 거절(원본 `isUsageLimitError`가 잡는 문구). SDK 재시도는 `x-should-retry: false`로 막는다.
USAGE_LIMIT = {"status": 429, "ctype": "application/json", "headers": {"x-should-retry": "false"},
               "body": '{"type":"error","error":{"type":"rate_limit_error","message":"You have reached your usage limit for this model."}}'}

SCENARIOS = {
    # 줄일 이력이 없는데 사용량만 임계를 넘는다(원본은 유지보수 실패로 끝난다).
    "tiny": {"turns": [
        (("bash", {"command": "echo one"}), 1000),
        (("bash", {"command": "echo two"}), BIG),
        (("bash", {"command": "echo three"}), 3000),
        (None, 3200),
    ]},
    # 한 프롬프트 안에서 큰 읽기 결과가 쌓여 턴 가운데를 자른다(턴 앞부분 요약). 압축 뒤에도 사용량이 커서 두 번째는 실패한다.
    "split": {"turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (("read", {"path": "big.txt:1201-1500"}), 30000),
        (("read", {"path": "big.txt:1501-1800"}), BIG),
        (("bash", {"command": "echo after"}), 21000),
        (None, 21500),
    ]},
    # `--no-session`: 원본은 메모리 세션으로 같은 유지보수(턴 가운데 압축·다음 프롬프트 앞 압축)를 한다.
    "nosession": {"args": ["--no-session"], "prompts": ["one", "two"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (("bash", {"command": "echo after"}), 12000),
        (None, 12500),
        (("read", {"path": "big.txt:1201-1500"}), 19000),
        (("read", {"path": "big.txt:1501-1800"}), 26000),
        (None, 27000),
    ]},
    # 압축 뒤 사용량이 내려가 끝까지 간다.
    "resume": {"turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (("bash", {"command": "echo after"}), 12000),
        (None, 12500),
    ]},
    # 프롬프트 셋: 둘째에서 첫 압축, 셋째에서 앞선 요약을 갱신하는 압축.
    "history": {"prompts": ["first task", "second task", "third task"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (None, 15000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 22000),
        (("bash", {"command": "echo second"}), 9000),
        (None, 9500),
        (("read", {"path": "big.txt:1201-1500"}), 10000),
        (("read", {"path": "big.txt:1501-1800"}), 17000),
        (("read", {"path": "big.txt:1801-2100"}), 24000),
        (None, 8000),
    ]},
    # 요약 요청이 실패한다.
    "sumfail": {"fail_summary": True, "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (None, 12500),
    ]},
    # 요약 요청이 503으로 한 번 거절된다(전송 계층 재시도 중단 헤더). 세션 압축 재시도로 성공한다.
    "sretry503": {"config": "retry:\n  baseDelayMs: 40\n", "summary_sequence": [
        {"status": 503, "headers": {"x-should-retry": "false"}, "body": "service unavailable"},
    ], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (None, 12500),
    ]},
    # 요약 요청이 429 + retry-after로 한 번 거절된다. 세션 재시도는 제공자 힌트(1초)만큼 기다린다.
    "sretry429": {"config": "retry:\n  baseDelayMs: 40\n", "summary_sequence": [
        {"status": 429, "headers": {"x-should-retry": "false", "retry-after": "1"}, "body": "rate limited"},
    ], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (None, 12500),
    ]},
    # 저장 자격 행 3개(models.yml 키는 비어 있는 환경 변수). 요약 요청이 사용 한도로 한 번 거절되면 다른 행으로 옮겨 곧바로 다시 보낸다
    # (원본 `#rotateCompactionCredentialAfterUsageLimit`). `creds`가 있으면 요청에 보낸 키(`_key`)를 적는다.
    "credrot": {"creds": 3, "args": ["--provider-session-id", "probe-session-1"], "config": "retry:\n  baseDelayMs: 40\n", "summary_sequence": [USAGE_LIMIT], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (None, 12500),
    ]},
    # 모든 행이 사용 한도다. 회전할 행이 떨어지면 `retry.*` 판정(재시도 3회)을 받고 실패한다.
    "credrotall": {"creds": 2, "args": ["--provider-session-id", "probe-session-1"], "config": "retry:\n  baseDelayMs: 40\n", "summary_sequence": [USAGE_LIMIT] * 8, "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (None, 12500),
    ]},
    # `--api-key`로 키를 정하면 회전하지 않는다.
    "credrotflag": {"creds": 2, "args": ["--api-key", "sk-flag"], "config": "retry:\n  baseDelayMs: 40\n", "summary_sequence": [USAGE_LIMIT, USAGE_LIMIT], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (None, 12500),
    ]},
    # 적응형 임계(compaction.adaptive): 압축 뒤 호출이 3번을 넘고 창이 기준(85%)의 70% 이상 차 있으면 호출 빈도만큼 임계를 낮춘다.
    # 공격성 1·창 30초(창 안 2번이면 최대)라 넷째 응답(27000 < 기준 34000)에서 바닥 50%(20000)로 압축한다.
    "adaptive": {"config": "compaction:\n  adaptive:\n    enabled: true\n    aggression: 1\n    turnWindow: 0.5\n", "turns": [
        (("read", {"path": "big.txt:1-300"}), 24000),
        (("read", {"path": "big.txt:301-600"}), 25000),
        (("read", {"path": "big.txt:601-900"}), 26000),
        (("read", {"path": "big.txt:901-1200"}), 27000),
        (None, 12500),
    ]},
    # 비율 임계를 정해 두어도 적응형 기준(baseThresholdPercent)을 쓴다. 바닥(minThresholdPercent 70)에서 멈춘다.
    "adaptivepct": {"config": "compaction:\n  thresholdPercent: 95\n  adaptive:\n    enabled: true\n    aggression: 1\n    turnWindow: 0.5\n    baseThresholdPercent: 90\n    minThresholdPercent: 70\n", "turns": [
        (("read", {"path": "big.txt:1-300"}), 26000),
        (("read", {"path": "big.txt:301-600"}), 27000),
        (("read", {"path": "big.txt:601-900"}), 28000),
        (("read", {"path": "big.txt:901-1200"}), 29000),
        (None, 12500),
    ]},
    # 요약 요청이 계속 503이다. `retry.maxRetries`(기본 3)를 다 쓰면 압축은 실패한다.
    "sretrydead": {"config": "retry:\n  baseDelayMs: 40\n",
        "summary_fail": {"status": 503, "headers": {"x-should-retry": "false"}, "body": "service unavailable"}, "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (None, 12500),
    ]},
    # 요약 요청이 컨텍스트 초과로 거절된다. 같은 요청이 다음 프롬프트 앞에서 되풀이되면 건너뛴다.
    "ssig": {"summary_fail": {"status": 400, "ctype": "application/json", "body": OVERFLOW_BODY},
        "prompts": ["first task", "second task"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (None, 12500),
        (None, 12500),
    ]},
    # 임계는 넘었지만 줄일 것이 없고, 예약분을 두고도 창에 들어간다(원본은 그대로 보낸다).
    "fits": {"config": "compaction:\n  thresholdPercent: 50\n", "turns": [
        (("bash", {"command": "echo one"}), 1000),
        (("bash", {"command": "echo two"}), 21000),
        (("bash", {"command": "echo three"}), 3000),
        (None, 3200),
    ]},
    # 마지막 응답의 사용량이 임계를 넘는다(실행이 끝난 뒤의 검사). 줄일 이력은 없다.
    "endbig": {"turns": [
        (("bash", {"command": "echo one"}), 1000),
        (None, BIG),
    ]},
    # 임계를 넘긴 채 끝난 세션에 다음 프롬프트가 들어온다(프롬프트를 넣기 전의 두 검사). 줄일 이력은 없다.
    "endbig2": {"prompts": ["first task", "second task"], "turns": [
        (("bash", {"command": "echo one"}), 1000),
        (None, BIG),
        (None, BIG),
    ]},
    # 마지막 응답의 사용량이 임계를 넘고 줄일 이력이 있다.
    "endcut": {"config": "compaction:\n  keepRecentTokens: 5000\n", "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (None, 23700),
        (None, 9000),
        (None, 9100),
    ]},
    # 임계 바로 아래에서 끝난 뒤 긴 프롬프트가 들어온다(프롬프트를 넣기 전의 검사).
    "preprompt": {"config": "compaction:\n  keepRecentTokens: 5000\n", "prompts": ["first task", "second task " + "word " * 1200], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (None, 23000),
        (("bash", {"command": "echo second"}), 9000),
        (None, 9500),
    ]},
    # 프롬프트 다섯: 넷째의 턴 사이 검사에서 앞선 턴들을 요약하고, 다섯째가 끝난 뒤 앞선 요약을 이어받아 다시 요약한다.
    "multi": {"config": "compaction:\n  keepRecentTokens: 2000\n", "prompts": ["first task", "second task", "third task", "fourth task", "fifth task"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (None, 9000),
        (("bash", {"command": "echo two"}), 9500),
        (None, 9800),
        (("read", {"path": "big.txt:301-600"}), 10000),
        (None, 17000),
        (("bash", {"command": "echo four"}), 24000),
        (None, 9000),
        (("read", {"path": "big.txt:601-900"}), 10000),
        (None, 24500),
    ]},
    # 이어받기: 첫 실행이 만든 세션을 둘째 실행(`--then <바이너리>`)이 `--continue`로 잇는다. 압축은 없다.
    "cross": {"prompts": ["first task"], "then_prompts": ["second task"], "turns": [
        (("read", {"path": "big.txt:1-40"}), 2000),
        (("bash", {"command": "echo one; echo err >&2; exit 3"}), 3000),
        (None, 4000),
        (("read", {"path": "big.txt:41-60"}), 5000),
        (None, 6000),
    ]},
    # 이어받기: 첫 실행이 끝에서 압축한 세션(원본은 요약된 구간의 본문을 덜어 낸다)을 둘째 실행이 잇는다.
    "crosscut": {"config": "compaction:\n  keepRecentTokens: 5000\n", "prompts": ["first task"], "then_prompts": ["second task"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (None, 23700),
        (("bash", {"command": "echo second"}), 9000),
        (None, 9500),
    ]},
    # `crosscut`을 한 프로세스에서: 끝에서 압축한 뒤 둘째 프롬프트 앞의 사용량 검사가 줄일 것 없이 건너뛴다.
    "endcut2": {"config": "compaction:\n  keepRecentTokens: 5000\n", "prompts": ["first task", "second task"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (None, 23700),
        (("bash", {"command": "echo second"}), 9000),
        (None, 9500),
    ]},
    # 이어받기: 압축 없이 끝 사용량만 큰 세션을 둘째 실행이 잇는다(사용량 검사와 어림 검사가 둘 다 건너뛴다).
    "crossbig": {"prompts": ["first task"], "then_prompts": ["second task"], "turns": [
        (("bash", {"command": "echo one"}), 2000),
        (None, 30000),
        (("bash", {"command": "echo second"}), 9000),
        (None, 9500),
    ]},
    # 에이전트 턴의 요청이 400으로 거절된다(오류 문구와 요청 덤프). 본문은 Anthropic 오류 JSON, 그다음은 JSON이 아닌 글.
    "turn400": {"turns": [
        (("bash", {"command": "echo one"}), 1000),
        (("http", 400, "application/json", '{"type":"error","error":{"type":"invalid_request_error","message":"mock: turn refused"}}'), 0),
    ]},
    "turn400text": {"turns": [
        (("http", 400, "text/plain", "mock gateway said no\n"), 0),
    ]},
    # 오버플로: 둘째 읽기 뒤 요청이 컨텍스트 초과로 거절된다. 압축하고 다시 보낸다(원본 `reason: overflow`, `willRetry`).
    "overflow": {"config": "compaction:\n  keepRecentTokens: 5000\n", "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (None, 8000),
    ]},
    # 큰 창 모델로 올리기(`contextPromotion.enabled`, 모델의 `contextPromotionTarget`). `promote`는 대상 모델 `mock/big`의 창이다.
    # 오버플로면 압축하지 않고 큰 모델로 바꿔 다시 보낸다.
    "promoteoverflow": {"config": "contextPromotion:\n  enabled: true\ncompaction:\n  keepRecentTokens: 5000\n", "promote": 400000, "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (("bash", {"command": "echo promoted"}), 30000),
        (None, 31000),
    ]},
    # 임계 넘김이면 압축 대신 큰 모델로 바꾼다(실행은 그대로 끝). 다음 프롬프트는 큰 모델로 간다.
    "promotethreshold": {"config": "contextPromotion:\n  enabled: true\n", "promote": 400000, "prompts": ["one", "two"], "turns": [
        (("bash", {"command": "echo one"}), 1000),
        (None, BIG),
        (("bash", {"command": "echo two"}), 36000),
        (None, 37000),
    ]},
    # 실행 가운데 큰 모델로 올라탄 뒤 다음 프롬프트도 큰 모델로 가고, 실행 끝 검사는 큰 창으로 본다(다시 올라타거나 압축하지 않는다).
    "promotemid2": {"config": "contextPromotion:\n  enabled: true\n", "promote": 400000, "prompts": ["one", "two"], "turns": [
        (("bash", {"command": "echo one"}), 1000),
        (("bash", {"command": "echo two"}), 36000),
        (("bash", {"command": "echo three"}), 37000),
        (None, 38000),
        (None, 39000),
    ]},
    # 비상 압축(원본 F6): 압축을 꺼도 지금 대화의 제공자 바이트가 24MiB를 넘으면 프롬프트 앞에서 `overflow` 까닭으로 압축한다.
    # 둘째 프롬프트 앞에서는 요약할 턴이 없어 건너뛰고(skipped), 셋째 앞에서는 첫 턴을 요약한다.
    "emergency": {"config": "compaction:\n  enabled: false\n", "huge": (6, 4_500_000), "prompts": [f"@huge{n}.txt" for n in range(6)] + ["one", "two", "three"], "turns": [
        (None, 1000),
        (("bash", {"command": "echo two"}), 2000),
        (None, 2500),
        (None, 3000),
    ]},
    # 큰 파일(16K자 넘음)의 편집 결과는 세션 파일에 oldText·newText 대신 영수증(oldTextDigest·newTextDigest)으로 적힌다.
    "editsnap": {"config": "edit:\n  mode: replace\n", "turns": [
        (("edit", {"path": "big.txt", "edits": [{"old_text": "line 0001 ", "new_text": "LINE 0001 "}]}), 1000),
        (None, 1500),
    ]},
    # 올라탄 큰 창(1M)은 기본 임계 천장(300K) 대신 예약 기반 임계(창 - 15%)를 쓴다: 400K 사용량에도 압축하지 않는다.
    # 대상은 같은 공급자의 id만 적었다(`promote_target`).
    "promoteceiling": {"config": "contextPromotion:\n  enabled: true\n", "promote": 1000000, "promote_target": "big", "prompts": ["one", "two"], "turns": [
        (("bash", {"command": "echo one"}), 1000),
        (None, BIG),
        (("bash", {"command": "echo two"}), 400000),
        (None, 401000),
    ]},
    # 실행 가운데 유지보수(도구 결과 뒤 다음 요청 앞)가 임계를 넘겨 큰 모델로 올라탄다.
    "promotemid": {"config": "contextPromotion:\n  enabled: true\n", "promote": 400000, "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("read", {"path": "big.txt:901-1200"}), 23000),
        (("read", {"path": "big.txt:1201-1500"}), 30000),
        (("bash", {"command": "echo after"}), 36000),
        (None, 37000),
    ]},
    # 대상의 창이 지금보다 크지 않으면 올리지 않고 압축한다.
    "promotesmall": {"config": "contextPromotion:\n  enabled: true\n", "promote": 40000, "turns": [
        (("bash", {"command": "echo one"}), 1000),
        (("bash", {"command": "echo two"}), BIG),
        (("bash", {"command": "echo three"}), 3000),
        (None, 3200),
    ]},
    # 설정이 꺼져 있으면 대상이 있어도 올리지 않는다.
    "promoteoff": {"promote": 400000, "turns": [
        (("bash", {"command": "echo one"}), 1000),
        (("bash", {"command": "echo two"}), BIG),
        (("bash", {"command": "echo three"}), 3000),
        (None, 3200),
    ]},
    # 프롬프트 앞 오버플로 복구: 첫 프롬프트가 오버플로 두 번으로 끝나(복구는 한 번뿐) 마지막 응답이 오버플로 오류다.
    # 둘째 프롬프트를 넣기 전 사용량 검사가 그 오류를 본다.
    "overflowpre": {"config": "compaction:\n  keepRecentTokens: 5000\n", "prompts": ["one", "two"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (("bash", {"command": "echo two"}), 8000),
        (None, 8500),
    ]},
    # 프롬프트 앞 오버플로 복구가 실제로 압축한다: 첫 복구 뒤 읽기가 더 쌓인 다음 둘째 오버플로로 끝난다.
    "overflowpre2": {"config": "compaction:\n  keepRecentTokens: 5000\n", "prompts": ["one", "two"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (("read", {"path": "big.txt:901-1200"}), 12000),
        (("read", {"path": "big.txt:1201-1500"}), 19000),
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (("bash", {"command": "echo two"}), 8000),
        (None, 8500),
    ]},
    # 오버플로인데 줄일 이력이 없다.
    "overflowtiny": {"turns": [
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (None, 8000),
    ]},
    # 오버플로가 두 번 난다(복구는 한 번뿐).
    "overflow2": {"config": "compaction:\n  keepRecentTokens: 5000\n", "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (None, 8000),
    ]},
    # 오버플로인데 자동 압축이 꺼져 있다(원본은 오류 메시지를 지운 채 한 번 다시 보낸다).
    "overflowoff": {"config": "compaction:\n  enabled: false\n", "turns": [
        (("bash", {"command": "echo one"}), 1000),
        (("http", 400, "application/json", OVERFLOW_BODY), 0),
        (None, 8000),
    ]},
    # 압축 전 도구 출력 가지치기 — 임계 아래 유지보수(켜 둬야 한다 `maintenancePruningEnabled`).
    # 프롬프트가 4개라 최신 2턴 울타리 밖의 1턴 낡은 읽기(같은 경로를 다시 읽은 것)가 대상이다.
    # `read` 결과는 도구가 ~12KB로 자르므로 낡은 쌍을 8개 쌓아 최소 절약(기본 20000)을 넘긴다.
    "prunelow": {"config": "compaction:\n  maintenancePruningEnabled: true\n",
        "prompts": ["one", "two", "three", "four"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 5000),
        (("read", {"path": "big.txt:301-600"}), 5000),
        (("read", {"path": "big.txt:601-900"}), 5000),
        (("read", {"path": "big.txt:901-1200"}), 5000),
        (("read", {"path": "big.txt:1201-1500"}), 5000),
        (("read", {"path": "big.txt:1501-1800"}), 5000),
        (("read", {"path": "big.txt:1801-2100"}), 5000),
        (("read", {"path": "big.txt:2101-2400"}), 5000),
        (("read", {"path": "big.txt:1-300"}), 5500),
        (("read", {"path": "big.txt:301-600"}), 5500),
        (("read", {"path": "big.txt:601-900"}), 5500),
        (("read", {"path": "big.txt:901-1200"}), 5500),
        (("read", {"path": "big.txt:1201-1500"}), 5500),
        (("read", {"path": "big.txt:1501-1800"}), 5500),
        (("read", {"path": "big.txt:1801-2100"}), 5500),
        (("read", {"path": "big.txt:2101-2400"}), 5500),
        (None, 1500),
        (None, 1500),
        (None, 1500),
        (None, 1500),
    ]},
    # 가지치기 — 실행 도중 임계를 넘은 뒤 낡은 출력을 줄여 압축을 피한다(중간 유지보수).
    "prunemid": {"prompts": ["one", "two", "three"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 5000),
        (("read", {"path": "big.txt:301-600"}), 5000),
        (("read", {"path": "big.txt:601-900"}), 5000),
        (("read", {"path": "big.txt:901-1200"}), 5000),
        (("read", {"path": "big.txt:1201-1500"}), 5000),
        (("read", {"path": "big.txt:1501-1800"}), 5000),
        (("read", {"path": "big.txt:1801-2100"}), 5000),
        (("read", {"path": "big.txt:2101-2400"}), 5000),
        (("read", {"path": "big.txt:1-300"}), 5500),
        (("read", {"path": "big.txt:301-600"}), 5500),
        (("read", {"path": "big.txt:601-900"}), 5500),
        (("read", {"path": "big.txt:901-1200"}), 5500),
        (("read", {"path": "big.txt:1201-1500"}), 5500),
        (("read", {"path": "big.txt:1501-1800"}), 5500),
        (("read", {"path": "big.txt:1801-2100"}), 5500),
        (("read", {"path": "big.txt:2101-2400"}), 5500),
        (None, 1500),
        (None, 1500),
        (("bash", {"command": "echo hi"}), 30000),
        (None, 1500),
    ]},
    # 가지치기 어림이 압축을 피하게 못 하면(절약 부족) 그대로 압축한다.
    "prunefall": {"prompts": ["one", "two", "three"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 5000),
        (("read", {"path": "big.txt:301-600"}), 5000),
        (("read", {"path": "big.txt:601-900"}), 5000),
        (("read", {"path": "big.txt:901-1200"}), 5000),
        (("read", {"path": "big.txt:1201-1500"}), 5000),
        (("read", {"path": "big.txt:1501-1800"}), 5000),
        (("read", {"path": "big.txt:1801-2100"}), 5000),
        (("read", {"path": "big.txt:2101-2400"}), 5000),
        (("read", {"path": "big.txt:1-300"}), 5500),
        (("read", {"path": "big.txt:301-600"}), 5500),
        (("read", {"path": "big.txt:601-900"}), 5500),
        (("read", {"path": "big.txt:901-1200"}), 5500),
        (("read", {"path": "big.txt:1201-1500"}), 5500),
        (("read", {"path": "big.txt:1501-1800"}), 5500),
        (("read", {"path": "big.txt:1801-2100"}), 5500),
        (("read", {"path": "big.txt:2101-2400"}), 5500),
        (None, 1500),
        (None, 1500),
        (("bash", {"command": "echo hi"}), 60000),
        (None, 1500),
    ]},
    # 길이 제한으로 끊긴 응답의 사용량이 임계를 넘는다: 압축한 뒤 이어 가라는 프롬프트가 들어간다(원본 자동 계속).
    "autocont": {"config": "compaction:\n  keepRecentTokens: 5000\n", "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("length",), BIG),
        (None, 8000),
    ]},
    # 활성 ralplan 실행이 있는 채 압축한다(#4560 워크플로 계약 투영): 요약 문맥에 활성 스킬·계약 줄이 들어가고,
    # 길이 제한으로 끊긴 뒤의 이어가기는 일반 문구 대신 계약 이어가기 프롬프트다. `gjc`는 시험하는 실행 파일이다.
    "wfralplan": {"gjc": True, "config": "compaction:\n  keepRecentTokens: 5000\n", "prompts": ["first task", "second task"], "turns": [
        (("bash", {"command": "gjc ralplan 'build the widget'"}), 1000),
        (("bash", {"command": "gjc ralplan --write --stage planner --stage_n 1 --artifact \"$(printf '%s')\"" % "# Plan\n\nBuild the widget end to end.\n\n## Scope\n- core parser\n- cli\n\n## Non-goals\n- web ui\n\n## Acceptance Criteria\n1. tests pass\n2. docs <updated>\n"}), 1500),
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (None, 16000),
        (("read", {"path": "big.txt:601-900"}), 17000),
        (("length",), BIG),
        (None, 8000),
    ]},
    # 활성 ultragoal 계획(목표 셋, 첫째 시작)이 있는 채 압축한다.
    "wfultragoal": {"gjc": True, "delay": 1.0, "config": "compaction:\n  keepRecentTokens: 5000\n", "turns": [
        (("bash", {"command": "gjc ultragoal create-goals --brief \"$(printf '## One\\nfirst part\\n## Two\\nsecond part\\n')\" && gjc ultragoal complete-goals"}), 1000),
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (("length",), BIG),
        (None, 8000),
    ]},
    # 인계 전략: 실행 끝 사용량이 임계를 넘는다. 원본은 인계를 프롬프트 뒤 작업으로 미뤄 새 세션으로 갈아탄다.
    "handoff": {"config": "compaction:\n  strategy: handoff\n  keepRecentTokens: 5000\n", "prompts": ["first task", "second task"], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (None, BIG),
        (("bash", {"command": "echo second"}), 3000),
        (None, 3200),
    ]},
    # 인계 전략 + 길이 제한으로 끊긴 응답: 인계 뒤 새 세션에서 이어 가라는 프롬프트가 들어간다.
    "handoffcont": {"config": "compaction:\n  strategy: handoff\n  keepRecentTokens: 5000\n", "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("length",), BIG),
        (None, 3000),
    ]},
    # 인계 전략 + 실행 가운데 임계 초과: 턴 사이 유지보수는 인계를 하지 않고 실행 끝으로 미룬다.
    "handoffmid": {"config": "compaction:\n  strategy: handoff\n  keepRecentTokens: 5000\n", "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), BIG),
        (("bash", {"command": "echo after"}), BIG),
        (None, BIG),
    ]},
    # 인계 전략 + 프롬프트 앞 어림 초과: 원본은 미루지 않고 그 자리에서 인계한 뒤 새 세션에서 프롬프트를 넣는다.
    "handoffpre": {"config": "compaction:\n  strategy: handoff\n  keepRecentTokens: 5000\n", "prompts": ["first task", "second task " + "word " * 1200], "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (("read", {"path": "big.txt:601-900"}), 16000),
        (None, 23000),
        (("bash", {"command": "echo second"}), 9000),
        (None, 9500),
    ]},
    # 인계 문서가 비었다: 시작 이벤트를 다시 내지 않고 맥락 전체 압축으로 넘어간다. 프롬프트는 하나다(원본은 둘째 프롬프트 앞
    # 사용량 검사의 인계를 미뤄 그 실행과 겹쳐 돌린다 — 재구현은 그 검사의 인계를 하지 않는다, `maintain.rs` 모듈 문서).
    "handoffempty": {"config": "compaction:\n  strategy: handoff\n  keepRecentTokens: 5000\n", "handoff_empty": True, "turns": [
        (("read", {"path": "big.txt:1-300"}), 2000),
        (("read", {"path": "big.txt:301-600"}), 9000),
        (None, BIG),
    ]},
    # 압축을 껐다.
    "off": {"config": "compaction:\n  enabled: false\n", "turns": [
        (("bash", {"command": "echo one"}), 1000),
        (("bash", {"command": "echo two"}), 30000),
        (None, 3200),
    ]},
}
SCENARIO = SCENARIOS["tiny"]
TURNS = SCENARIO["turns"]

state = {"turn": 0, "requests": [], "big": 30000, "fail_summary": False, "summary_spec": None, "summary_sequence": [], "lock": threading.Lock()}


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def message(mid, blocks, stop, input_tokens, output_tokens=20):
    ev = [{"type": "message_start", "message": {"id": mid, "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                 "usage": {"input_tokens": input_tokens, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    for i, b in enumerate(blocks):
        if b["type"] == "tool_use":
            ev.append({"type": "content_block_start", "index": i, "content_block": {"type": "tool_use", "id": b["id"], "name": b["name"], "input": {}}})
            ev.append({"type": "content_block_delta", "index": i, "delta": {"type": "input_json_delta", "partial_json": json.dumps(b["input"], ensure_ascii=False)}})
        else:
            ev.append({"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}})
            ev.append({"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": b["text"]}})
        ev.append({"type": "content_block_stop", "index": i})
    ev += [{"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": output_tokens}}, {"type": "message_stop"}]
    return sse(ev)


def answer(body, key=None):
    with state["lock"]:
        if SCENARIO.get("creds"):
            body["_key"] = key
        state["requests"].append(body)
        state.setdefault("times", []).append(round(time.time(), 3))
        # `tool_choice: none` 요청은 인계 문서 요청이다(원본 `generateHandoff`).
        if (body.get("tool_choice") or {}).get("type") == "none":
            k = sum(1 for r in state["requests"] if (r.get("tool_choice") or {}).get("type") == "none")
            text = "" if SCENARIO.get("handoff_empty") else f"## Handoff\nprobe handoff {k}\n\n## Next\n- continue"
            blocks = [{"type": "text", "text": text}] if text else []
            return message(f"msg_hof_{k}", blocks, "end_turn", 600, 50)
        # 도구가 없는 요청은 요약 요청으로 본다(에이전트 턴은 늘 도구를 싣는다).
        if not body.get("tools"):
            k = sum(1 for r in state["requests"] if not r.get("tools"))
            if state["fail_summary"]:
                return None
            seq = state["summary_sequence"]
            if seq:
                if k - 1 < len(seq) and seq[k - 1] != "ok":
                    return ("summary", seq[k - 1])
            elif state["summary_spec"]:
                return ("summary", state["summary_spec"])
            return message(f"msg_sum_{k}", [{"type": "text", "text": f"## Goal\nprobe summary {k}\n\n## Progress\n- ran echo commands"}], "end_turn", 500, 40)
        n = state["turn"]
        state["turn"] += 1
    call, tokens = TURNS[min(n, len(TURNS) - 1)]
    if call is not None and call[0] == "http":
        return call
    tokens = state["big"] if tokens is None else tokens
    if call is not None and call[0] == "length":
        return message(f"msg_{n}", [{"type": "text", "text": "partial answer that was cut"}], "max_tokens", tokens)
    if call is None or n >= len(TURNS):
        return message(f"msg_{n}", [{"type": "text", "text": "all done"}], "end_turn", tokens)
    return message(f"msg_{n}", [{"type": "tool_use", "id": f"toolu_{n:03d}", "name": call[0], "input": call[1]}], "tool_use", tokens)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, ctype, data, headers=None):
        self.send_response(code)
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.send_header("content-type", ctype); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    def do_GET(self):
        self.reply(404, "application/json", b'{"error":{"type":"not_found_error","message":"mock: no GET route"}}')

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        if not self.path.split("?")[0].endswith("/messages"):
            return self.reply(404, "application/json", b'{"error":{"type":"not_found_error","message":"mock: no such route"}}')
        text = answer(json.loads(raw), self.headers.get("x-api-key") or self.headers.get("authorization"))
        # 실행기가 도구 끝 이벤트의 비동기 후속(원본 목표 모드 요청 소비 등)을 다음 요청 전에 끝낼 틈을 준다.
        if SCENARIO.get("delay"):
            time.sleep(SCENARIO["delay"])
        if isinstance(text, tuple) and text[0] == "summary":
            spec = text[1]
            return self.reply(spec["status"], spec.get("ctype", "text/plain"), spec["body"].encode(), spec.get("headers"))
        if isinstance(text, tuple):
            return self.reply(text[1], text[2], text[3].encode())
        if text is None:
            return self.reply(400, "application/json", b'{"type":"error","error":{"type":"invalid_request_error","message":"mock: summary refused"}}')
        self.reply(200, "text/event-stream", text.encode())


def opt(name, default):
    if name in sys.argv:
        i = sys.argv.index(name)
        v = sys.argv[i + 1]
        del sys.argv[i : i + 2]
        return v
    return default


def run(out, binary, window, mode, scenario, then=None):
    os.makedirs(out, exist_ok=True)
    subprocess.run(["rm", "-rf", D]); agent = D + "/agent"; os.makedirs(agent); os.makedirs(WORK)
    open(WORK + "/big.txt", "w", encoding="utf-8").write("".join(f"line {i:04d} " + "abcdefghij" * 6 + " 끝\n" for i in range(1, 2401)))
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    # `huge`: (개수, 바이트) — 작업 폴더에 `huge<n>.txt`를 만든다(프롬프트에서 `@huge<n>.txt`로 붙인다; 파일 하나는 5MB까지 붙는다).
    # 비상 압축(제공자 바이트 바닥)을 걸 때 쓴다.
    # 아래 대기 앞에 만들어 작업 폴더 나무가 실행 도중 바뀌지 않게 한다.
    if scenario.get("huge"):
        count, size = scenario["huge"]
        for n in range(count):
            open(f"{WORK}/huge{n}.txt", "w").write("".join(f"blob {n}{i:06d} " + "x" * 50 + "\n" for i in range(size // 64)))
    # 방금(1초 안에) 만든 파일은 작업 폴더 나무에 크기·나이가 붙지 않는다. 두 구현의 시작 시간이 달라도 같은 나무가 나오게 기다린다.
    time.sleep(1.5)
    open(agent + "/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        f"      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: {window}\n      maxTokens: 8000\n"
        + (f"      contextPromotionTarget: {scenario.get('promote_target', 'mock/big')}\n    - id: big\n      name: mock big\n      reasoning: false\n      input: [text]\n"
           f"      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: {scenario['promote']}\n      maxTokens: 8000\n" if scenario.get("promote") else ""))
    if scenario.get("config"):
        open(agent + "/config.yml", "w").write(scenario["config"])
    if scenario.get("creds"):
        # 저장 자격 행이 키를 내도록 models.yml 키를 비어 있는 환경 변수로 바꾼다.
        yml = open(agent + "/models.yml").read().replace("    apiKey: sk-mock\n", "    apiKeyEnv: MOCK_KEY_UNSET\n")
        open(agent + "/models.yml", "w").write(yml)
        sql = ("CREATE TABLE auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL); INSERT INTO auth_schema_version VALUES (1, 5);"
               "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0);"
               + "".join(f"INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('mock','api_key','{{\"type\":\"api_key\",\"key\":\"sk-row{i}\"}}');" for i in range(1, scenario["creds"] + 1)))
        subprocess.run(["sqlite3", agent + "/agent.db", sql], check=True)
    path = os.environ["PATH"]
    if scenario.get("gjc"):
        os.makedirs(D + "/bin"); os.symlink(os.path.abspath(binary), D + "/bin/gjc"); path = D + "/bin:" + path
    env = {"PATH": path, "HOME": D, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    argv = [binary, "-p", "--model", "mock/m"] + scenario.get("args", []) + (["--mode", "json"] if mode == "json" else []) + scenario.get("prompts", ["do the thing"])
    p = subprocess.run(argv, cwd=WORK, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    if then:
        # 둘째 실행: 같은 HOME·작업 폴더에서 다른(또는 같은) 바이너리가 방금 세션을 잇는다. 대조하는 출력은 둘째 실행의 것이다.
        open(out + "/stdout1.txt", "wb").write(p.stdout); open(out + "/stderr1.txt", "wb").write(p.stderr)
        json.dump({"first_exit": p.returncode, "first_requests": len(state["requests"])}, open(out + "/phase.json", "w"))
        # `--then-no-model`: 둘째 실행에 `--model`을 주지 않는다(세션에 적힌 모델을 되살리는지 본다).
        pick = [] if "--then-no-model" in sys.argv else ["--model", "mock/m"]
        # `--then-args "<인자들>"`: 둘째 실행에만 덧붙이는 인자(예: `--thinking high`).
        extra = opt("--then-args", "").split()
        argv = [then, "-p"] + pick + extra + ["--continue"] + (["--mode", "json"] if mode == "json" else []) + scenario["then_prompts"]
        p = subprocess.run(argv, cwd=WORK, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    files = sorted(glob.glob(agent + "/sessions/**/*.jsonl", recursive=True))
    rows = [json.loads(l) for f in files for l in open(f, encoding="utf-8") if l.strip()]
    json.dump(state["requests"], open(out + "/requests.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    # 요청이 닿은 시각(대조하지 않는다: 재시도 간격을 사람이 볼 때 쓴다).
    json.dump(state.get("times", []), open(out + "/times.json", "w"))
    json.dump(rows, open(out + "/session.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    open(out + "/stdout.txt", "wb").write(p.stdout); open(out + "/stderr.txt", "wb").write(p.stderr); open(out + "/exit.txt", "w").write(str(p.returncode))
    # HTTP 400 요청 덤프(`<로그 폴더>/http-400-requests/<ms>-<해시>.json`). 이름 순이 시간 순이다.
    dumps = sorted(glob.glob(D + "/.gjc/logs/http-400-requests/*.json"))
    json.dump([{"mode": oct(os.stat(f).st_mode & 0o777), "dump": json.load(open(f, encoding="utf-8"))} for f in dumps], open(out + "/dumps.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    # 덜어 낸 본문을 옮겨 둔 블롭(`<agent>/blobs/<sha256>`): 이름(해시)·크기·권한.
    blob_files = sorted(glob.glob(agent + "/blobs/*"))
    json.dump({"dir": oct(os.stat(agent + "/blobs").st_mode & 0o777) if os.path.isdir(agent + "/blobs") else None,
               "files": [[os.path.basename(f), os.stat(f).st_size, oct(os.stat(f).st_mode & 0o777)] for f in blob_files]}, open(out + "/blobs.json", "w"))
    print(binary, "exit", p.returncode, "requests", len(state["requests"]), "summary requests", sum(1 for r in state["requests"] if not r.get("tools")),
          "session entries", [r.get("type") for r in rows].count("compaction"), "compaction /", len(rows), "files", len(files))


# 세션 헤더(`session`)만 대조에서 뺀다. `custom:workflow-intent-diff`는 재구현도 같이 적으므로 대조에 넣는다.
DUMP_PATH = re.compile(r"(raw-http-request=\S*/http-400-requests/)\d+-[0-9a-z]+\.json")


def hide_dump_name(text):
    """요청 덤프의 파일 이름(시각-해시)은 실행마다 다르다."""
    return DUMP_PATH.sub(r"\1<dump>.json", text) if isinstance(text, str) else text


def load_dumps(out):
    path = out + "/dumps.json"
    if not os.path.exists(path):
        return None
    dumps = json.load(open(path, encoding="utf-8"))
    for d in dumps:
        body = d["dump"].get("body")
        if isinstance(body, dict):
            d["dump"]["body"] = norm_requests([body])[0]
    return dumps


def load(out):
    text = open(out + "/stdout.txt", encoding="utf-8").read()
    try:
        events = [json.loads(l) for l in text.splitlines() if l.strip()]
    except ValueError:
        # text 모드: 표준 출력과 표준 오류를 글 그대로 견준다.
        events = [{"type": "text", "stdout": text, "stderr": hide_dump_name(open(out + "/stderr.txt", encoding="utf-8").read())}]
    return events, json.load(open(out + "/requests.json", encoding="utf-8")), json.load(open(out + "/session.json", encoding="utf-8")), open(out + "/exit.txt").read().strip()


def entry_order(rows):
    """엔트리 id → 메시지 엔트리 가운데 몇 번째인가(id는 실행마다 다르다)."""
    ids = [r["id"] for r in rows if r.get("type") == "message"]
    return {i: f"message#{n}" for n, i in enumerate(ids)}


def brief(m):
    if not isinstance(m, dict):
        return m
    out = {"role": m.get("role"), "keys": sorted(m)}
    for k in ("stopReason", "errorMessage", "customType", "toolName", "isError", "usage"):
        if k in m:
            out[k] = hide_dump_name(m[k])
    # 요청 앞부분 지문: 해시는 시각이 든 글에 달려 실행마다 다르다. 바뀜 종류와 메시지 수만 견준다.
    if isinstance(m.get("promptPrefix"), dict):
        out["promptPrefix"] = {k: v for k, v in m["promptPrefix"].items() if k != "hash"}
    c = m.get("content")
    out["content"] = c if isinstance(c, str) else [{k: v for k, v in b.items() if k != "thoughtSignature"} for b in (c or [])]
    if m.get("role") == "custom":
        out["content"] = "<volatile>"
    return out


def norm_goal(g):
    """목표의 시각·id·경과 초는 실행마다 다르다. 토큰·상태·목적·출처는 견준다."""
    if not isinstance(g, dict):
        return g
    return {k: ("<t>" if k in ("id", "createdAt", "updatedAt", "timeUsedSeconds") else v) for k, v in g.items()}


def norm_events(events, rows):
    order = entry_order(rows)
    attempts = {}
    out = []
    for e in events:
        e = dict(e)
        t = e.get("type")
        if t == "session":
            out.append({"type": t, "keys": sorted(e)})
            continue
        # 스트리밍 도중의 이벤트는 대조하지 않는다: 개수가 도착 시점에 달려 있고(`tool_execution_update`),
        # 원본의 assistant `message_start`는 같은 묶음으로 도착한 뒤쪽 조각까지 담고 나온다(bugs.md B-06).
        if t in ("message_update", "tool_execution_update"):
            continue
        if t == "message_start" and isinstance(e.get("message"), dict) and e["message"].get("role") == "assistant" and e["message"].get("stopReason") != "error":
            e["message"] = {"role": "assistant"}
        scope = e.pop("scope", None)
        if scope is not None:
            scope = {"attempt": attempts.setdefault(scope["attemptId"], len(attempts)), "generation": scope["generation"], "lineage": scope["lineage"]}
        for k in ("message",):
            if k in e:
                e[k] = brief(e[k])
        if "messages" in e:
            e["messages"] = [brief(m) for m in e["messages"]]
        if "toolResults" in e:
            e["toolResults"] = [brief(m) for m in e["toolResults"]]
        if t == "auto_compaction_end" and isinstance(e.get("result"), dict):
            e["result"] = dict(e["result"], firstKeptEntryId=order.get(e["result"].get("firstKeptEntryId"), "?"))
        if t in ("tool_execution_start", "tool_execution_end", "tool_execution_update"):
            e.pop("durationMs", None)
        if "errorMessage" in e:
            e["errorMessage"] = hide_dump_name(e["errorMessage"])
        if isinstance(e.get("error"), dict) and "message" in e["error"]:
            e["error"] = dict(e["error"], message=hide_dump_name(e["error"]["message"]))
        if t == "goal_updated":
            if "goal" in e:
                e["goal"] = norm_goal(e["goal"])
            if isinstance(e.get("state"), dict) and "goal" in e["state"]:
                e["state"] = dict(e["state"], goal=norm_goal(e["state"]["goal"]))
        # 재구현에 없는 `agent_end`의 부가 정보(bugs.md B-06).
        if t == "agent_end":
            e.pop("coverage", None)
            e.pop("telemetry", None)
        out.append({"scope": scope, **e})
    return out


def covered_ids(rows):
    """압축이 요약으로 바꾼 구간의 메시지 엔트리 id(첫 엔트리부터 `firstKeptEntryId` 앞까지)."""
    covered = set()
    for c in (r for r in rows if r.get("type") == "compaction"):
        for r in rows:
            if r.get("id") == c.get("firstKeptEntryId") or r is c:
                break
            if r.get("type") == "message":
                covered.add(r["id"])
    return covered


def norm_session(rows):
    order = entry_order(rows)
    covered = covered_ids(rows)
    out = []
    for r in rows:
        t = r.get("type")
        if t == "session":
            continue
        # 요약으로 바뀐 구간의 메시지: 큰 본문은 블롭으로 옮겨지고(`evictCompactedContent`) 엔트리에 `evictedContent` 표지가 붙는다.
        # 표지의 `evictedAt`만 시각이라 뺀다.
        if t == "message" and r["id"] in covered:
            m = r.get("message") or {}
            marker = dict(r.get("evictedContent") or {})
            marker.pop("evictedAt", None)
            if marker:
                marker["compactionEntryId"] = "<compaction>"
                marker["firstKeptEntryId"] = order.get(marker.get("firstKeptEntryId"), "?")
            out.append({"type": t, "covered": True, "message": {**brief(m), "details": m.get("details")}, "evictedContent": marker or None})
            continue
        if t == "compaction":
            c = {k: v for k, v in r.items() if k not in ("id", "parentId", "timestamp")}
            c["firstKeptEntryId"] = order.get(r.get("firstKeptEntryId"), "?")
            c["parent"] = order.get(r.get("parentId"), "?")
            out.append(c)
        elif t == "message":
            out.append({"type": t, "message": brief(r.get("message"))})
        elif t == "mode_change":
            data = dict(r.get("data") or {})
            if "goal" in data:
                data["goal"] = norm_goal(data["goal"])
            out.append({"type": t, "mode": r.get("mode"), "data": data})
        elif t == "custom_message":
            out.append({"type": t, **{k: r.get(k) for k in ("customType", "display", "attribution", "details")}, "content": r.get("content") if r.get("customType") == "goal-mode-context" else "<custom>"})
        else:
            out.append({"type": t, "keys": sorted(k for k in r if k not in ("id", "parentId", "timestamp"))})
    return out


def norm_requests(reqs):
    out = []
    for r in reqs:
        summary = not r.get("tools")
        handoff = (r.get("tool_choice") or {}).get("type") == "none"
        msgs = []
        for m in r["messages"]:
            c = m["content"]
            blocks = [{"type": "text", "text": c}] if isinstance(c, str) else c
            norm = []
            for b in blocks:
                b = dict(b)
                # 휘발 컨텍스트(작업 폴더 나무·날짜)는 실행마다 다르다.
                if b.get("type") == "text" and b["text"].startswith("<system-reminder>\n<workspace-tree>"):
                    b["text"] = "<volatile>"
                # 나무가 없는 휘발 컨텍스트는 날짜와 시각만 가린다.
                elif b.get("type") == "text" and "Today is " in b["text"]:
                    b["text"] = re.sub(r"Today is \d{4}-\d\d-\d\d \(\w+\), the local time is \d\d:\d\d", "Today is <date>, the local time is <time>", b["text"])
                norm.append(b)
            msgs.append({"role": m["role"], "string": isinstance(c, str), "content": norm})
        item = {"kind": "handoff" if handoff else "summary" if summary else "turn", "keys": sorted(r), "max_tokens": r.get("max_tokens"), "messages": msgs, "thinking": r.get("thinking")}
        if summary or handoff:
            item["system"] = r.get("system")
        if handoff:
            item["tool_choice"] = r.get("tool_choice")
            item["tools"] = [t.get("name") for t in r.get("tools") or []]
        out.append(item)
    return out


def first_diff(a, b, path=""):
    if type(a) is not type(b):
        return f"{path}: 형 다름 {type(a).__name__} / {type(b).__name__}: {str(a)[:200]!r} / {str(b)[:200]!r}"
    if isinstance(a, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a or k not in b:
                return f"{path}.{k}: 한쪽에만 있음 (원본 {k in a}, 재구현 {k in b}): {str(a.get(k, b.get(k)))[:200]!r}"
            d = first_diff(a[k], b[k], f"{path}.{k}")
            if d:
                return d
        return None
    if isinstance(a, list):
        if len(a) != len(b):
            return f"{path}: 길이 {len(a)} / {len(b)}"
        for i, (x, y) in enumerate(zip(a, b)):
            d = first_diff(x, y, f"{path}[{i}]")
            if d:
                return d
        return None
    if a != b:
        if isinstance(a, str):
            n = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))
            return f"{path}: 글 다름 @{n} (길이 {len(a)}/{len(b)}): {a[max(0, n - 60):n + 80]!r} / {b[max(0, n - 60):n + 80]!r}"
        return f"{path}: {a!r} / {b!r}"
    return None


def compare(orig, ours):
    eo, ro, so, xo = load(orig)
    en, rn, sn, xn = load(ours)
    bad = 0
    err = lambda out: hide_dump_name(open(out + "/stderr.txt", encoding="utf-8").read())
    items = [("exit", xo, xn), ("stderr", err(orig), err(ours)), ("events", norm_events(eo, so), norm_events(en, sn)), ("requests", norm_requests(ro), norm_requests(rn)), ("session", norm_session(so), norm_session(sn))]
    # 요청 덤프는 양쪽에 다 모아 둔 실행에서만 견준다(덤프를 모으기 전의 산출물에는 없다).
    do, dn = load_dumps(orig), load_dumps(ours)
    if do is not None and dn is not None:
        items.append(("dumps", do, dn))
    # 블롭 목록도 양쪽에 다 있을 때만 견준다(옛 산출물에는 없다).
    if os.path.exists(orig + "/blobs.json") and os.path.exists(ours + "/blobs.json"):
        items.append(("blobs", json.load(open(orig + "/blobs.json")), json.load(open(ours + "/blobs.json"))))
    # 워크플로 실행 id(UUID)는 실행마다 다르다.
    uuid = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
    mask = lambda v: json.loads(uuid.sub("<uuid>", json.dumps(v, ensure_ascii=False)))
    for name, a, b in items:
        a, b = mask(a), mask(b)
        d = first_diff(a, b, name)
        n = len(a) if isinstance(a, list) else 1
        print(("다름  " if d else "같음  ") + f"{name} ({n}개)" + (f"\n      {d}" if d else ""))
        bad += bool(d)
    evicted = lambda rows: sum(1 for r in rows if r.get("evictedContent"))
    print(f"참고  요약으로 바뀐 구간에서 본문을 덜어 낸 엔트리: 원본 {evicted(so)}개, 재구현 {evicted(sn)}개 (위 session에서 표지·자리표시 글까지 대조)")
    return bad


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        sys.exit(1 if compare(sys.argv[2], sys.argv[3]) else 0)
    window = int(opt("--window", "40000")); state["big"] = int(opt("--big", "30000")); mode = opt("--mode", "json")
    SCENARIO = SCENARIOS[opt("--scenario", "tiny")]
    TURNS[:] = SCENARIO["turns"]
    state["fail_summary"] = bool(SCENARIO.get("fail_summary"))
    state["summary_spec"] = SCENARIO.get("summary_fail")
    state["summary_sequence"] = SCENARIO.get("summary_sequence", [])
    then = opt("--then", None)
    run(sys.argv[1], sys.argv[2], window, mode, SCENARIO, then)
