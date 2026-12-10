import type { StepRequest, StepResponse, StepSessionConfig } from "./types.ts";
import {
  COMMON_SYMBOLS,
  DEFAULT_LIBRARY_PATH,
  lastError,
  pointerTo,
  takeString,
  toCStringBytes,
} from "./ffi_common.ts";

const SYMBOLS = {
  loadgen_step_abi_version: { parameters: [], result: "u32" },
  loadgen_step_session_create: { parameters: ["pointer"], result: "pointer" },
  loadgen_step_execute: { parameters: ["pointer", "pointer"], result: "pointer", nonblocking: true },
  loadgen_step_snapshot: { parameters: ["pointer"], result: "pointer" },
  loadgen_step_session_reset: { parameters: ["pointer"], result: "void" },
  loadgen_step_session_destroy: { parameters: ["pointer"], result: "void" },
  ...COMMON_SYMBOLS,
} as const;

type StepLibrary = Deno.DynamicLibrary<typeof SYMBOLS>;

export class LoadgenStepFFI {
  private lib: StepLibrary;
  private sessionHandle: Deno.PointerValue | null;

  constructor(sessionConfig: StepSessionConfig, libraryPath = DEFAULT_LIBRARY_PATH) {
    this.lib = Deno.dlopen(libraryPath, SYMBOLS);

    const configBytes = toCStringBytes(JSON.stringify(sessionConfig));
    const configPtr = pointerTo(configBytes, "step session config");

    this.sessionHandle = this.lib.symbols.loadgen_step_session_create(configPtr);
    if (this.sessionHandle === null) {
      throw new Error(this.lastError() ?? "loadgen_step_session_create failed");
    }
  }

  abiVersion(): number {
    return this.lib.symbols.loadgen_step_abi_version();
  }

  async execute(stepRequest: StepRequest): Promise<StepResponse> {
    const session = this.requireSessionHandle();
    const reqBytes = toCStringBytes(JSON.stringify(stepRequest));
    const reqPtr = pointerTo(reqBytes, "step request");

    const responsePtr = await this.lib.symbols.loadgen_step_execute(session, reqPtr);
    if (responsePtr === null) {
      throw new Error(this.lastError() ?? "loadgen_step_execute failed");
    }
    return JSON.parse(takeString(this.lib, responsePtr)) as StepResponse;
  }

  snapshot(): Record<string, unknown> {
    const session = this.requireSessionHandle();
    const ptr = this.lib.symbols.loadgen_step_snapshot(session);
    if (ptr === null) {
      throw new Error(this.lastError() ?? "loadgen_step_snapshot failed");
    }
    return JSON.parse(takeString(this.lib, ptr)) as Record<string, unknown>;
  }

  reset(): void {
    const session = this.requireSessionHandle();
    this.lib.symbols.loadgen_step_session_reset(session);
  }

  close(): void {
    if (this.sessionHandle !== null) {
      this.lib.symbols.loadgen_step_session_destroy(this.sessionHandle);
      this.sessionHandle = null;
    }
    this.lib.close();
  }

  private lastError(): string | null {
    return lastError(this.lib);
  }

  private requireSessionHandle(): Deno.PointerValue {
    if (this.sessionHandle === null) {
      throw new Error("step session is closed");
    }
    return this.sessionHandle;
  }
}
