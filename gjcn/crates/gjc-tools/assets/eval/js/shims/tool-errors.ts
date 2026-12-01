// 원본 `tools/tool-errors.ts`의 ToolError·ToolAbortError(표지는 error-classification 대용품이 맡는다).
import { markDesignedError } from "@gajae-code/utils/error-classification";

export class ToolError extends Error {
	constructor(
		message: string,
		readonly context?: Record<string, unknown>,
	) {
		super(message);
		this.name = "ToolError";
		markDesignedError(this);
	}
	render(): string {
		return this.message;
	}
}

export class ToolAbortError extends Error {
	static readonly MESSAGE = "Operation aborted";
	constructor(message: string = ToolAbortError.MESSAGE) {
		super(message);
		this.name = "ToolAbortError";
		markDesignedError(this);
	}
}
