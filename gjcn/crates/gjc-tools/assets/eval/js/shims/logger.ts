// 원본 `@gajae-code/utils/logger`의 `debug`·`warn`: 보조 프로세스에는 로그 파일이 없으니 버린다(원본 워커도 로그를 호스트로 넘겨 로그 파일에 적을 뿐 도구 출력에는 싣지 않는다).
export function debug(_message: string, _meta?: Record<string, unknown>): void {}
export function warn(_message: string, _meta?: Record<string, unknown>): void {}
export function error(_message: string, _meta?: Record<string, unknown>): void {}
