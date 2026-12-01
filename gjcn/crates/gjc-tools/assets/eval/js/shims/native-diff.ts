// 원본 `internal/native-diff.ts`의 `structuredPatchHunks` 대용품: 네이티브 바인딩 대신 호스트(재구현의 Rust 쪽 jsdiff 호환 diff)에 묻는다.
// `worker-main.ts`가 `globalThis.__gjc_host_diff__`를 건다.
export interface NativePatchHunk {
	oldStart: number;
	oldLines: number;
	newStart: number;
	newLines: number;
	lines: string[];
}

export function getNativeDiffBindings(): {
	structuredPatchHunks(oldText: string, newText: string, context?: number): Promise<NativePatchHunk[]>;
} {
	return {
		structuredPatchHunks: (oldText, newText, context) =>
			(globalThis as unknown as { __gjc_host_diff__: (a: string, b: string, c?: number) => Promise<NativePatchHunk[]> }).__gjc_host_diff__(
				oldText,
				newText,
				context,
			),
	};
}
