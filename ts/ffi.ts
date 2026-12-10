import type { BenchConfig, RunReport } from "./types.ts";
import {
  COMMON_SYMBOLS,
  DEFAULT_LIBRARY_PATH,
  lastError,
  pointerTo,
  takeString,
  toCStringBytes,
} from "./ffi_common.ts";

const SYMBOLS = {
  loadgen_abi_version: { parameters: [], result: "u32" },
  loadgen_create: { parameters: ["pointer"], result: "pointer" },
  loadgen_run: { parameters: ["pointer"], result: "pointer", nonblocking: true },
  loadgen_metrics_snapshot: { parameters: ["pointer"], result: "pointer" },
  loadgen_destroy: { parameters: ["pointer"], result: "void" },
  ...COMMON_SYMBOLS,
} as const;

type LoadgenLibrary = Deno.DynamicLibrary<typeof SYMBOLS>;

export class LoadgenFFI {
  private lib: LoadgenLibrary;
  private handle: Deno.PointerValue | null;

  constructor(config: BenchConfig, libraryPath = DEFAULT_LIBRARY_PATH) {
    this.lib = Deno.dlopen(libraryPath, SYMBOLS);

    const configBytes = toCStringBytes(JSON.stringify(config));
    const configPtr = pointerTo(configBytes, "config bytes");

    this.handle = this.lib.symbols.loadgen_create(configPtr);
    if (this.handle === null) {
      const error = this.lastError();
      throw new Error(error ?? "loadgen_create failed");
    }
  }

  abiVersion(): number {
    return this.lib.symbols.loadgen_abi_version();
  }

  async run(): Promise<RunReport> {
    const handle = this.requireHandle();
    const resultPtr = await this.lib.symbols.loadgen_run(handle);
    if (resultPtr === null) {
      throw new Error(this.lastError() ?? "loadgen_run failed");
    }
    return JSON.parse(takeString(this.lib, resultPtr)) as RunReport;
  }

  snapshot(): Record<string, unknown> {
    const handle = this.requireHandle();
    const snapshotPtr = this.lib.symbols.loadgen_metrics_snapshot(handle);
    if (snapshotPtr === null) {
      throw new Error(this.lastError() ?? "loadgen_metrics_snapshot failed");
    }
    return JSON.parse(takeString(this.lib, snapshotPtr)) as Record<string, unknown>;
  }

  close(): void {
    if (this.handle !== null) {
      this.lib.symbols.loadgen_destroy(this.handle);
      this.handle = null;
    }
    this.lib.close();
  }

  private lastError(): string | null {
    return lastError(this.lib);
  }

  private requireHandle(): Deno.PointerValue {
    if (this.handle === null) {
      throw new Error("loadgen handle is closed");
    }
    return this.handle;
  }
}
