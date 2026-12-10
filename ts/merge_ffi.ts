import type { RunReport } from "./types.ts";
import {
  COMMON_SYMBOLS,
  DEFAULT_LIBRARY_PATH,
  lastError,
  pointerTo,
  takeString,
  toCStringBytes,
} from "./ffi_common.ts";

const MERGE_SYMBOLS = {
  loadgen_merge_reports: { parameters: ["pointer"], result: "pointer" },
  ...COMMON_SYMBOLS,
} as const;

/**
 * Merge multiple RunReports (with histogram b64 fields) into a single
 * statistically correct merged report via the Rust FFI.
 */
export function mergeReports(
  reports: RunReport[],
  libraryPath = DEFAULT_LIBRARY_PATH,
): RunReport {
  const lib = Deno.dlopen(libraryPath, MERGE_SYMBOLS);
  try {
    const jsonBytes = toCStringBytes(JSON.stringify(reports));
    const jsonPtr = pointerTo(jsonBytes, "reports JSON");

    const resultPtr = lib.symbols.loadgen_merge_reports(jsonPtr);
    if (resultPtr === null) {
      throw new Error(`loadgen_merge_reports failed: ${lastError(lib) ?? "unknown error"}`);
    }
    return JSON.parse(takeString(lib, resultPtr)) as RunReport;
  } finally {
    lib.close();
  }
}
