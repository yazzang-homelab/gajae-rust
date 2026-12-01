/**
 * gjcn 확장 호스트. 원본 `upstream/packages/coding-agent/src/extensibility/extensions/`
 * (loader.ts·runner.ts·wrapper.ts)의 1단 범위를 bun 자식 프로세스로 옮긴 것이다.
 *
 * Rust와 stdin/stdout JSON 줄로 말한다(설계: appclone/extension-host-design.md).
 *   Rust→호스트: load{paths,cwd,activeTools} · event{id,name,event,ctx} · tool{id,name,toolCallId,params,ctx}
 *                · abort{id} · state{idle} · shutdown
 *   호스트→Rust: loaded{extensions,errors} · result{id,value} · error{id,message}
 *                · update{id,partial} · unsupported{api} · handler_error{path,event,error}
 *                · ui{notify{message,type}}
 *   Rust→호스트(2단): command{id,name,args,ctx}
 *   명령 ctx 세션 조작(4단): 호스트→Rust session_op{id,op,args} · Rust→호스트 op_result{id,value|error}
 *
 * 이 파일은 번들의 소스다. `../build-extension-host.sh`가 zod를 묶어 한 파일로 만든다.
 */
import * as readline from "node:readline";
import * as Zod from "zod/v4";

// ---------------------------------------------------------------------------
// wire.ts의 zod → JSON Schema 변환(원본 `ai/src/utils/schema/wire.ts`).
// ---------------------------------------------------------------------------

const SAFE_INTEGER_MAX = Number.MAX_SAFE_INTEGER;
const SAFE_INTEGER_MIN = Number.MIN_SAFE_INTEGER;

const SCHEMA_VALUE_KEYS = [
	"additionalProperties",
	"unevaluatedProperties",
	"unevaluatedItems",
	"items",
	"contains",
	"propertyNames",
	"if",
	"then",
	"else",
	"not",
];
const SCHEMA_MAP_KEYS = ["properties", "patternProperties", "$defs", "definitions"];
const SCHEMA_ARRAY_KEYS = ["anyOf", "oneOf", "allOf", "prefixItems"];

function isEmptyObject(val: unknown): boolean {
	if (val === null || typeof val !== "object" || Array.isArray(val)) return false;
	for (const _ in val as object) return false;
	return true;
}

/** 원본 `normalizeEmptySchemas`: 스키마 자리의 `{}`를 `true`로 바꾼다(제자리). */
function normalizeEmptySchemas(node: unknown): void {
	if (Array.isArray(node)) {
		for (const child of node) normalizeEmptySchemas(child);
		return;
	}
	if (!node || typeof node !== "object") return;
	const obj = node as Record<string, unknown>;
	for (const key of SCHEMA_VALUE_KEYS) {
		if (Object.hasOwn(obj, key) && isEmptyObject(obj[key])) obj[key] = true;
	}
	for (const mapKey of SCHEMA_MAP_KEYS) {
		const map = obj[mapKey];
		if (map !== null && typeof map === "object" && !Array.isArray(map)) {
			for (const k in map as Record<string, unknown>) {
				if (isEmptyObject((map as Record<string, unknown>)[k])) (map as Record<string, unknown>)[k] = true;
			}
		}
	}
	for (const arrKey of SCHEMA_ARRAY_KEYS) {
		const arr = obj[arrKey];
		if (Array.isArray(arr)) {
			for (let i = 0; i < arr.length; i++) {
				if (isEmptyObject(arr[i])) arr[i] = true;
			}
		}
	}
	for (const k in obj) normalizeEmptySchemas(obj[k]);
}

/** 원본 `postProcess`: `$schema` 제거, default 있는 칸은 required에서 빼기, int 경계 정리. */
function postProcess(schema: Record<string, unknown>): Record<string, unknown> {
	delete schema.$schema;
	walk(schema);
	normalizeEmptySchemas(schema);
	return schema;
}

function walk(node: unknown): void {
	if (Array.isArray(node)) {
		for (const child of node) walk(child);
		return;
	}
	if (!node || typeof node !== "object") return;
	const obj = node as Record<string, unknown>;
	if (obj.type === "integer") {
		if (obj.minimum === SAFE_INTEGER_MIN) delete obj.minimum;
		if (obj.maximum === SAFE_INTEGER_MAX) delete obj.maximum;
	}
	if (Array.isArray(obj.required) && obj.properties && typeof obj.properties === "object") {
		const properties = obj.properties as Record<string, unknown>;
		const required = obj.required as string[];
		const filtered = required.filter(name => {
			const propertySchema = properties[name];
			if (!propertySchema || typeof propertySchema !== "object") return true;
			return !("default" in (propertySchema as Record<string, unknown>));
		});
		if (filtered.length !== required.length) {
			if (filtered.length === 0) {
				delete obj.required;
			} else {
				obj.required = filtered;
			}
		}
	}
	for (const k in obj) walk(obj[k]);
}

/** 원본 `isZodSchema`: 살아 있는 zod 스키마 인스턴스인가. */
function isZodSchema(value: unknown): boolean {
	return (
		typeof value === "object" &&
		value !== null &&
		"_zod" in value &&
		typeof (value as { _zod?: unknown })._zod === "object" &&
		typeof (value as { parse?: unknown }).parse === "function"
	);
}

/** 원본 `toolWireSchema`: zod는 draft-2020-12로 변환, 납품된 JSON 스키마는 정규화만 한다. */
function toolWireSchema(params: unknown): Record<string, unknown> {
	if (isZodSchema(params)) {
		const raw = Zod.z.toJSONSchema(params as Zod.ZodType, { target: "draft-2020-12" }) as Record<string, unknown>;
		return postProcess(raw);
	}
	if (params !== null && typeof params === "object" && !Array.isArray(params)) {
		const copy = structuredClone(params) as Record<string, unknown>;
		normalizeEmptySchemas(copy);
		return copy;
	}
	return { type: "object" };
}

// ---------------------------------------------------------------------------
// 작은 유틸.
// ---------------------------------------------------------------------------

/** 원본 `safeErrorDescription`. */
function safeErrorDescription(value: unknown): string {
	if (value instanceof Error && typeof value.message === "string") return value.message;
	try {
		return String(value);
	} catch {
		return "<unprintable error>";
	}
}

// 파이프 stdout은 비동기라 쓰기가 끝나기 전에 process.exit하면 줄이 잘린다.
// 쓰기를 직렬 줄로 묶고, 나갈 때는 줄이 빌 때까지 기다린다.
let writeChain: Promise<void> = Promise.resolve();
let pendingWrites = 0;

function send(obj: unknown): void {
	const line = `${JSON.stringify(obj)}\n`;
	pendingWrites++;
	writeChain = writeChain.then(
		() =>
			new Promise<void>(resolve => {
				process.stdout.write(line, () => {
					pendingWrites--;
					resolve();
				});
			}),
	);
}

function exitWhenDrained(): void {
	writeChain.then(() => process.exit(0));
}

// stderr로 나가는 확장 로그(원본 `logger`). 호스트 stderr는 gjcn 로그로 간다.
const logger = {
	debug: (...args: unknown[]) => writeLog("debug", args),
	info: (...args: unknown[]) => writeLog("info", args),
	warn: (...args: unknown[]) => writeLog("warn", args),
	error: (...args: unknown[]) => writeLog("error", args),
};

function writeLog(level: string, args: unknown[]): void {
	const text = args
		.map(a => {
			if (typeof a === "string") return a;
			try {
				return JSON.stringify(a);
			} catch {
				return String(a);
			}
		})
		.join(" ");
	process.stderr.write(`[extension-host ${level}] ${text}\n`);
}

// ---------------------------------------------------------------------------
// 상태.
// ---------------------------------------------------------------------------

interface RegisteredTool {
	definition: any;
	extensionPath: string;
}

interface ExtensionState {
	path: string;
	/** 사건별 처리기. 등록 차례를 전역으로 매긴다. */
	handlers: Array<{ event: string; handler: (...args: unknown[]) => unknown; order: number }>;
	tools: Map<string, RegisteredTool>;
	/** 원본 `extension.commands`: 이름 → `{name, description, handler}`. */
	commands: Map<string, { name: string; description?: unknown; handler: (args: string, ctx: any) => unknown }>;
}

const extensions: ExtensionState[] = [];
/** 사건별 처리기 색인(등록 차례). */
const handlersByEvent = new Map<string, Array<{ ext: ExtensionState; handler: (...args: unknown[]) => unknown; order: number }>>();
const tools = new Map<string, RegisteredTool>();
let registrationOrder = 0;
let lastIdle = true;
/** `ctx.waitForIdle()`이 기다리는 쪽. 쉼으로 바뀌면 모두 깨운다. */
let idleWaiters: Array<() => void> = [];
function setIdle(idle: boolean): void {
	lastIdle = idle;
	if (!idle || idleWaiters.length === 0) return;
	const waiters = idleWaiters;
	idleWaiters = [];
	for (const wake of waiters) wake();
}
let lastActiveTools: string[] = [];
/** 마지막으로 본 ctx. `api.getActiveTools()` 따위가 이벤트 사이에도 같은 값을 보게 한다. */
let lastCtxData: any = undefined;

const unsupportedReported = new Set<string>();

function reportUnsupported(api: string): void {
	if (unsupportedReported.has(api)) return;
	unsupportedReported.add(api);
	send({ unsupported: { api } });
}

// ---------------------------------------------------------------------------
// ctx: Rust가 보낸 값 위에 원본 `ExtensionContext`의 동기 멤버를 얹는다.
// ---------------------------------------------------------------------------

function makeSessionManager(data: any): unknown {
	const sessionId = data?.sessionId;
	return {
		getSessionId: () => sessionId,
	};
}

function buildCtx(data: any): any {
	lastCtxData = data;
	const hasUI = data?.hasUI === true;
	const uiMethod = (name: string) => {
		reportUnsupported(`ctx.ui.${name}`);
		return undefined;
	};
	const ui = new Proxy(
		{},
		{
			get(_t, prop) {
				if (typeof prop !== "string") return undefined;
				// 원본 `showHookNotify`: 대화형이면 상태·경고·오류 줄로 보인다. 화면이 없으면 원본 `noOpUIContext`처럼 아무것도 하지 않는다.
				if (prop === "notify") {
					return (message: unknown, type?: unknown) => {
						if (hasUI) send({ ui: { notify: { message: String(message), type: typeof type === "string" ? type : "info" } } });
					};
				}
				return (..._args: unknown[]) => uiMethod(prop);
			},
		},
	);
	return {
		cwd: data?.cwd,
		hasUI: data?.hasUI === true,
		ui,
		sessionManager: makeSessionManager(data),
		sessionMetadata: data?.sessionMetadata,
		model: data?.model,
		settings: undefined,
		isIdle: () => lastIdle,
		getActiveTools: () => [...lastActiveTools],
		signal: undefined,
	};
}

// ---------------------------------------------------------------------------
// 미지원 API는 부르면 `unsupported{api}`를 한 번 남기고 undefined를 돌려준다.
// 원본은 없는 멤버가 undefined라 부르면 TypeError로 깨졌지만, 이 쪼개기의 계약은
// "not supported yet" 보고이며 확장을 깨지 않는다(appclone/extension-host-design.md 1단).
// ---------------------------------------------------------------------------

function unsupportedMember(name: string): unknown {
	if (name === "then" || name === "catch" || name === "finally" || name === "inspect") return undefined;
	const fn = (..._args: unknown[]) => {
		reportUnsupported(name);
		return undefined;
	};
	return fn;
}

function makeApi(ext: ExtensionState): any {
	const real: Record<string, unknown> = {
		logger,
		zod: Zod,
		typebox: undefined,
		on(event: string, handler: (...args: unknown[]) => unknown): void {
			const order = registrationOrder++;
			ext.handlers.push({ event, handler, order });
			let list = handlersByEvent.get(event);
			if (!list) {
				list = [];
				handlersByEvent.set(event, list);
			}
			list.push({ ext, handler, order });
		},
		registerTool(definition: any): void {
			if (!definition || typeof definition.name !== "string") return;
			const registered = { definition, extensionPath: ext.path };
			ext.tools.set(definition.name, registered);
			tools.set(definition.name, registered);
		},
		// 원본 `registerCommand(name, {description, handler})`: 같은 이름이면 그 확장 안에서 덮어쓴다.
		registerCommand(name: string, options: any): void {
			if (typeof name !== "string" || !options || typeof options.handler !== "function") return;
			ext.commands.set(name, { name, ...options });
		},
		// 원본 `sendMessage(message, options)`: 세션에 custom 메시지를 보낸다. 전달 방식은 Rust가 판단한다(돌려주는 값 없음).
		sendMessage(message: any, options?: any): void {
			send({ send_message: { message, options: options ?? {} } });
		},
		// 원본 `ExtensionRuntime`의 읽기 동작 가운데 값만으로 답할 수 있는 것.
		getActiveTools: () => [...lastActiveTools],
		getAllTools: () => [...lastActiveTools],
		getSessionName: () => undefined,
	};
	return new Proxy(real, {
		get(target, prop) {
			if (typeof prop !== "string") return undefined;
			if (prop in target) return target[prop];
			return unsupportedMember(prop);
		},
	});
}

// ---------------------------------------------------------------------------
// 싣기(원본 loader.ts의 `loadExtension`).
// ---------------------------------------------------------------------------

async function loadExtension(extensionPath: string): Promise<{ error: string | null }> {
	try {
		const module = await import(extensionPath);
		const factory = typeof module === "function" ? module : module.default;
		if (typeof factory !== "function") {
			return { error: `Extension does not export a valid factory function: ${extensionPath}` };
		}
		const ext: ExtensionState = { path: extensionPath, handlers: [], tools: new Map(), commands: new Map() };
		const api = makeApi(ext);
		await factory(api);
		extensions.push(ext);
		return { error: null };
	} catch (err) {
		return { error: `Failed to load extension: ${safeErrorDescription(err)}` };
	}
}

async function loadAll(paths: string[], activeTools: string[]): Promise<void> {
	lastActiveTools = [...activeTools];
	const errors: Array<{ path: string; error: string }> = [];
	for (const extPath of paths) {
		const { error } = await loadExtension(extPath);
		if (error) errors.push({ path: extPath, error });
	}
	const loadedExtensions = extensions.map(ext => ({
		path: ext.path,
		tools: [...ext.tools.values()].map(rt => ({
			name: rt.definition.name,
			label: typeof rt.definition.label === "string" ? rt.definition.label : rt.definition.name,
			description: typeof rt.definition.description === "string" ? rt.definition.description : "",
			parameters: toolWireSchema(rt.definition.parameters),
		})),
		events: [...new Set(ext.handlers.map(h => h.event))],
		commands: [...ext.commands.values()].map(c => ({ name: c.name, description: typeof c.description === "string" ? c.description : null })),
	}));
	send({ loaded: { extensions: loadedExtensions, errors } });
}

// ---------------------------------------------------------------------------
// 사건 처리(원본 runner.ts).
// ---------------------------------------------------------------------------

function sortedHandlers(event: string): Array<{ ext: ExtensionState; handler: (...args: unknown[]) => unknown; order: number }> {
	const exact = handlersByEvent.get(event) ?? [];
	const wildcard = handlersByEvent.get("*") ?? [];
	return [...exact, ...wildcard].sort((a, b) => a.order - b.order);
}

// 처리기 오류는 Rust가 원본 print 모드의 자리(`runner.onError` → stderr `Extension error (<path>): <error>`)에 쓸 수 있게 프로토콜로 올린다.
function emitError(ext: ExtensionState, event: string, error: unknown): void {
	send({ handler_error: { path: ext.path, event, error: safeErrorDescription(error) } });
}

// 원본 `EXTENSION_HANDLER_TIMEOUT_MS`: 관찰 사건·`before_agent_start`·`tool_result` 처리기는 30초를 넘기면 오류로 남기고 결과를 버린다.
const HANDLER_TIMEOUT_MS = 30_000;
const TIMED_OUT = Symbol("timed-out");

/** 원본 `#runHandlerWithTimeout`: 던지거나 시간을 넘기면 `handler_error`를 남기고 undefined를 돌려준다. */
async function runWithTimeout(indexed: { ext: ExtensionState; handler: (...args: unknown[]) => unknown }, name: string, event: any, ctx: any): Promise<any> {
	let timer: ReturnType<typeof setTimeout> | undefined;
	try {
		const timeout = new Promise<typeof TIMED_OUT>(resolve => {
			timer = setTimeout(() => resolve(TIMED_OUT), HANDLER_TIMEOUT_MS);
		});
		const result = await Promise.race([Promise.resolve(indexed.handler(event, ctx)), timeout]);
		if (result === TIMED_OUT) {
			emitError(indexed.ext, name, `handler timed out after ${HANDLER_TIMEOUT_MS}ms`);
			return undefined;
		}
		return result;
	} catch (err) {
		emitError(indexed.ext, name, err);
		return undefined;
	} finally {
		if (timer !== undefined) clearTimeout(timer);
	}
}

/** 이벤트 하나를 처리기들에 차례로 보낸다. 사건 종류별 결과 모으기는 원본 `emit*`을 따른다. */
async function dispatchEvent(name: string, event: any, ctx: any): Promise<unknown> {
	const handlers = sortedHandlers(name);
	if (handlers.length === 0) return undefined;

	if (name === "before_agent_start") {
		// 원본 `emitBeforeAgentStart`: systemPrompt는 사슬로 이어지고, message는 모은다.
		const messages: unknown[] = [];
		let systemPromptModified = false;
		const originalSystemPrompt = JSON.stringify(event.systemPrompt);
		for (const indexed of handlers) {
			const r = await runWithTimeout(indexed, name, event, ctx);
			if (!r) continue;
			if (r.message) messages.push(r.message);
			if (r.systemPrompt !== undefined) {
				event.systemPrompt = r.systemPrompt;
			}
		}
		if (JSON.stringify(event.systemPrompt) !== originalSystemPrompt) systemPromptModified = true;
		const out: any = {};
		if (messages.length > 0) out.messages = messages;
		if (systemPromptModified) out.systemPrompt = event.systemPrompt;
		return Object.keys(out).length > 0 ? out : undefined;
	}

	if (name === "tool_call") {
		// 원본 `emitToolCall`: block이 나오면 멈춘다. 처리기 실패는 block으로 바꾼다.
		let legacyResult: unknown;
		for (const indexed of handlers) {
			try {
				const result = (await indexed.handler(event, ctx)) as any;
				if (result?.block) return result;
				if (result) legacyResult = result;
			} catch (err) {
				const message = safeErrorDescription(err);
				emitError(indexed.ext, name, err);
				return { block: true, reason: `Extension ${indexed.ext.path} failed: ${message}` };
			}
		}
		return legacyResult;
	}

	if (name === "input") {
		// 원본 `emitInput`: handled면 멈추고, text를 돌려주면 다음 처리기에 바뀐 글이 간다.
		// 바꾼 글에 딸린 `images`는 다음 처리기와 제출에 이어진다(원본 `result.images ?? currentEvent.images`).
		const original = event.text;
		const originalImages = event.images;
		for (const indexed of handlers) {
			const result = await runWithTimeout(indexed, name, event, ctx);
			if (result?.handled) return { handled: true, text: result.text };
			if (result?.text !== undefined) {
				event.text = result.text;
				event.images = result.images ?? event.images;
			}
		}
		return event.text !== original || event.images !== originalImages ? { text: event.text, images: event.images } : undefined;
	}

	if (name === "tool_result") {
		// 원본 `emitToolResult`: 처리기마다 content·details·isError를 덮어 다음 처리기로 넘긴다. 하나라도 바꿨을 때만 돌려준다.
		let transformed = false;
		for (const indexed of handlers) {
			const result = await runWithTimeout(indexed, name, event, ctx);
			if (result?.content !== undefined) {
				event.content = result.content;
				transformed = true;
			}
			if (result?.details !== undefined) {
				event.details = result.details;
				transformed = true;
			}
			if (result?.isError !== undefined) {
				event.isError = result.isError;
				transformed = true;
			}
		}
		return transformed ? { content: event.content, details: event.details, isError: event.isError } : undefined;
	}

	// 원본 `emit`의 `session_before_*` 갈래: 결과가 있는 처리기의 값을 남기고, `cancel`이면 바로 돌려준다.
	// 원본 압축·트리 사건의 `signal`은 같은 프로세스의 AbortSignal이다. 여기서는 Rust가 보낼 수 없어 끊기지 않는 신호를 단다
	// (`session_before_switch`에는 원본도 없다).
	if (name.startsWith("session_before_")) {
		if (name === "session_before_compact" || name === "session_before_tree") event.signal = new AbortController().signal;
		// 원본 `CompactionPreparation`은 이전 압축이 없어도 `previousSummary`·`previousPreserveData` 칸을 undefined로 둔다(JSON으로는 못 보낸다).
		if (name === "session_before_compact" && event.preparation && typeof event.preparation === "object") {
			for (const key of ["previousSummary", "previousPreserveData"]) {
				if (!(key in event.preparation)) event.preparation[key] = undefined;
			}
		}
		let result: any;
		for (const indexed of handlers) {
			const r = await runWithTimeout(indexed, name, event, ctx);
			if (!r) continue;
			result = r;
			if (r.cancel) break;
		}
		return result;
	}

	// 원본 `session_tree`는 요약이 없어도 `summaryEntry`·`fromExtension` 칸을 undefined로 둔다.
	if (name === "session_tree") {
		for (const key of ["summaryEntry", "fromExtension"]) {
			if (!(key in event)) event[key] = undefined;
		}
	}
	// 관찰 사건(원본 `emit`): 차례로 부르고 결과는 모으지 않는다.
	for (const indexed of handlers) {
		await runWithTimeout(indexed, name, event, ctx);
	}
	return undefined;
}

// ---------------------------------------------------------------------------
// 도구 실행(원본 `RegisteredToolAdapter.execute`).
// ---------------------------------------------------------------------------

const executions = new Map<number, AbortController>();

// `load`가 끝나기 전에 도구 호출이 오면 기다린다(Rust는 loaded를 받고 나서야 보내지만, 줄 경합을 닫는다).
let loadDone: Promise<void> = Promise.resolve();
/** 아직 끝나지 않은 도구 실행. 나가기 전에 기다린다. */
const pendingTools = new Set<Promise<void>>();

async function executeTool(id: number, name: string, toolCallId: string, params: unknown, ctxData: any): Promise<void> {
	await loadDone;
	const registered = tools.get(name);
	if (!registered) {
		send({ error: { id, message: `Extension tool not found: ${name}` } });
		return;
	}
	const controller = new AbortController();
	executions.set(id, controller);
	try {
		const ctx = buildCtx(ctxData);
		const onUpdate = (partial: unknown) => {
			send({ update: { id, partial } });
		};
		const value = await registered.definition.execute(toolCallId, params, controller.signal, onUpdate, ctx);
		send({ result: { id, value: value === undefined ? null : value } });
	} catch (err) {
		send({ error: { id, message: safeErrorDescription(err) } });
	} finally {
		executions.delete(id);
	}
}

// ---------------------------------------------------------------------------
// 확장 명령(원본 `#tryExecuteExtensionCommand`): 나중에 실린 확장의 같은 이름이 이긴다(`runner.getCommand`).
// 처리기 오류는 `command:<이름>`으로 보고하고 명령은 처리된 것으로 끝난다.
// ---------------------------------------------------------------------------

// 원본 `CombinedAutocompleteProvider`의 명령 인자 완성: `getArgumentCompletions(argumentText)`를 기다려 배열이 아니거나 비었으면 없음.
// 항목은 화면이 쓰는 칸(value·label·description)만 문자열로 넘긴다. 처리기가 던지면 완성 없음으로 끝낸다.
async function completeArguments(id: number, name: string, prefix: string): Promise<void> {
	const command = findCommand(name) as any;
	let items: unknown = null;
	if (command && typeof command.getArgumentCompletions === "function") {
		try {
			items = await command.getArgumentCompletions(prefix);
		} catch {
			items = null;
		}
	}
	const value = Array.isArray(items)
		? items
				.filter(item => item && typeof item.value === "string")
				.map(item => ({
					value: item.value,
					label: typeof item.label === "string" ? item.label : item.value,
					description: typeof item.description === "string" ? item.description : null,
				}))
		: null;
	send({ result: { id, value: value && value.length > 0 ? value : null } });
}

// ---------------------------------------------------------------------------
// 명령 ctx의 세션 조작(원본 `ExtensionCommandContextActions`, modes/runtime-init.ts·extension-ui-controller.ts).
// ---------------------------------------------------------------------------

let nextOpId = 1;
const pendingOps = new Map<number, { resolve: (value: any) => void; reject: (error: Error) => void }>();

/** Rust에 세션 조작을 맡기고 답을 기다린다. 실패는 원본 오류 문구 그대로 던진다. */
function sessionOp(op: string, args: Record<string, unknown>): Promise<any> {
	const id = nextOpId++;
	return new Promise((resolve, reject) => {
		pendingOps.set(id, { resolve, reject });
		send({ session_op: { id, op, args } });
	});
}

/** 원본 `prohibitBrokerLifecycleOperation`: 세션 생애 조작은 브로커 생애 서비스만 한다. */
function prohibitBrokerLifecycleOperation(operation: string): never {
	throw Object.assign(new Error(`${operation} is available only through the Broker lifecycle service.`), { code: "operation_prohibited" });
}

function commandActions(ctxData: any): Record<string, unknown> {
	// `getContextUsage`는 명령을 시작할 때의 값이고, 이 명령이 압축하면 압축 뒤 값으로 바뀐다.
	let usage: any = ctxData?.contextUsage ?? undefined;
	return {
		getContextUsage: () => (usage ? { ...usage } : undefined),
		waitForIdle: () => (lastIdle ? Promise.resolve() : new Promise<void>(resolve => idleWaiters.push(resolve))),
		newSession: async () => prohibitBrokerLifecycleOperation("session.new"),
		branch: async () => prohibitBrokerLifecycleOperation("session.branch"),
		switchSession: async () => prohibitBrokerLifecycleOperation("session.switch"),
		// 원본 `session.navigateTree(targetId, {summarize})`: `{cancelled}`만 돌려준다.
		navigateTree: async (targetId: string, navOptions?: { summarize?: boolean }) => {
			const value = await sessionOp("navigateTree", { targetId, summarize: navOptions?.summarize ?? false });
			usage = value?.usage ?? usage;
			return { cancelled: value?.cancelled === true };
		},
		// 원본 `session.reload()`: 지금 세션 파일을 다시 연다(`session_before_switch`·`session_switch`, reason resume).
		reload: async () => {
			const value = await sessionOp("reload", {});
			usage = value?.usage ?? usage;
		},
		// 원본 `runExtensionCompact`: 문자열은 지시문, 객체는 onComplete·onError 콜백이다.
		compact: async (instructionsOrOptions?: unknown) => {
			const instructions = typeof instructionsOrOptions === "string" ? instructionsOrOptions : undefined;
			const options: any = instructionsOrOptions && typeof instructionsOrOptions === "object" ? instructionsOrOptions : undefined;
			try {
				const value = await sessionOp("compact", { instructions: instructions ?? null });
				usage = value?.usage ?? undefined;
				if (value?.result) options?.onComplete?.(value.result);
			} catch (error) {
				options?.onError?.(error);
				throw error;
			}
		},
	};
}

function findCommand(name: string) {
	for (let index = extensions.length - 1; index >= 0; index -= 1) {
		const command = extensions[index]?.commands.get(name);
		if (command) return command;
	}
	return undefined;
}

async function executeCommand(id: number, name: string, args: string, ctxData: any): Promise<void> {
	await loadDone;
	const command = findCommand(name);
	if (!command) {
		send({ result: { id, value: false } });
		return;
	}
	// 원본 `ExtensionCommandContext`: 이벤트 ctx에 세션 조작이 붙는다. 이 판에는 없는 멤버는 부르면 알린다.
	const base = buildCtx(ctxData);
	Object.assign(base, commandActions(ctxData));
	const ctx = new Proxy(base, {
		get(target, prop) {
			if (typeof prop !== "string") return undefined;
			if (prop in target) return target[prop];
			return unsupportedMember(`ctx.${prop}`);
		},
	});
	try {
		await command.handler(args, ctx);
	} catch (err) {
		send({ handler_error: { path: `command:${name}`, event: "command", error: safeErrorDescription(err) } });
	}
	send({ result: { id, value: true } });
}

// ---------------------------------------------------------------------------
// 입력 줄 처리. 사건은 세게 직렬로 처리해 차례를 지킨다(원본의 처리기 직렬 계약).
// ---------------------------------------------------------------------------

let chain: Promise<void> = Promise.resolve();

function enqueue(job: () => Promise<void>): void {
	chain = chain.then(job, job);
}

async function handleEventMessage(msg: any): Promise<void> {
	setIdle(msg.ctx?.isIdle !== false);
	if (Array.isArray(msg.ctx?.activeTools)) lastActiveTools = msg.ctx.activeTools;
	const ctx = buildCtx(msg.ctx);
	try {
		const value = await dispatchEvent(msg.name, msg.event, ctx);
		send({ result: { id: msg.id, value: value === undefined ? null : value } });
	} catch (err) {
		send({ error: { id: msg.id, message: safeErrorDescription(err) } });
	}
}

function handleLine(line: string): void {
	let msg: any;
	try {
		msg = JSON.parse(line);
	} catch {
		return;
	}
	if (msg.load) {
		// 싣기는 줄 밖에서 바로 시작해 `loadDone`을 같은 틱에 세운다(도구 호출이 앞설 수 없게).
		// 사건 직렬 줄에는 싣기가 끝나는 것만 걸어 사건이 앞서 처리되지 않게 한다.
		const loading = loadAll(msg.load.paths ?? [], msg.load.activeTools ?? []);
		loadDone = loading.then(() => {});
		enqueue(async () => {
			await loading;
		});
		return;
	}
	if (msg.event !== undefined && typeof msg.id === "number") {
		enqueue(async () => {
			await handleEventMessage(msg);
		});
		return;
	}
	if (typeof msg.tool === "string" && typeof msg.id === "number") {
		// 도구 실행은 원본처럼 동시에 돌린다(사건 직렬 줄과는 별개).
		const run = executeTool(msg.id, msg.tool, msg.toolCallId ?? "", msg.params, msg.ctx);
		pendingTools.add(run);
		run.finally(() => pendingTools.delete(run));
		return;
	}
	if (typeof msg.command === "string" && typeof msg.id === "number") {
		// 명령은 원본처럼 사건 줄과 따로, 실행 중에도 바로 돈다. 쉴 때 받은 명령은 앞서 받은 관찰 사건(`agent_end` 등)이 끝난 뒤
		// 돈다: 원본 `prompt()`는 그 처리기를 마친 뒤 돌아오므로 다음 명령이 앞지를 수 없다.
		const before = msg.ctx?.isIdle !== false ? chain : Promise.resolve();
		const run = before.then(() => executeCommand(msg.id, msg.command, typeof msg.args === "string" ? msg.args : "", msg.ctx));
		pendingTools.add(run);
		run.finally(() => pendingTools.delete(run));
		return;
	}
	if (typeof msg.complete === "string" && typeof msg.id === "number") {
		// 인자 자동완성은 입력창이 기다리므로 사건 줄을 거치지 않고 바로 답한다.
		void completeArguments(msg.id, msg.complete, typeof msg.prefix === "string" ? msg.prefix : "");
		return;
	}
	if (typeof msg.abort === "number") {
		executions.get(msg.abort)?.abort(new Error("Tool execution aborted"));
		return;
	}
	if (msg.state) {
		setIdle(msg.state.idle !== false);
		return;
	}
	if (msg.op_result && typeof msg.op_result.id === "number") {
		const waiter = pendingOps.get(msg.op_result.id);
		pendingOps.delete(msg.op_result.id);
		if (!waiter) return;
		if (typeof msg.op_result.error === "string") waiter.reject(new Error(msg.op_result.error));
		else waiter.resolve(msg.op_result.value ?? null);
		return;
	}
	if (msg.shutdown) {
		enqueue(async () => {
			await Promise.allSettled([...pendingTools]);
			exitWhenDrained();
		});
		return;
	}
}

const rl = readline.createInterface({ input: process.stdin, terminal: false });
rl.on("line", handleLine);
rl.on("close", () => {
	// stdin이 닫히면(Rust가 죽었을 때) 따라 끝는다. 아직 처리 중인 사건·도구가 끝난 뒤에 나간다.
	enqueue(async () => {
		await Promise.allSettled([...pendingTools]);
		exitWhenDrained();
	});
});

// 미처리 거절이 호스트를 통째로 죽이지 않게 한다(원본은 처리기 오류를 회수해 보고한다).
process.on("unhandledRejection", reason => {
	process.stderr.write(`[extension-host error] unhandled rejection: ${safeErrorDescription(reason)}\n`);
});
