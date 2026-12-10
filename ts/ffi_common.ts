// Shared by the FFI wrappers (ffi.ts, step_ffi.ts, merge_ffi.ts).

export const DEFAULT_LIBRARY_PATH = "./target/release/libloadgen_ffi.so";

/** Symbols every wrapper needs: error text and freeing returned strings. */
export const COMMON_SYMBOLS = {
  loadgen_last_error: { parameters: [], result: "pointer" },
  loadgen_free_string: { parameters: ["pointer"], result: "void" },
} as const;

/** A library opened with at least `COMMON_SYMBOLS`. */
export type CommonLibrary = Deno.DynamicLibrary<typeof COMMON_SYMBOLS>;

/** `value` as a NUL-terminated UTF-8 C string. Keep the returned bytes alive
 * for as long as the pointer to them is in use. */
export function toCStringBytes(value: string): Uint8Array<ArrayBuffer> {
  const body = new TextEncoder().encode(value);
  const out = new Uint8Array(new ArrayBuffer(body.length + 1));
  out.set(body, 0);
  out[body.length] = 0;
  return out;
}

/** Pointer to `bytes`; `what` names them in the error. */
export function pointerTo(bytes: Uint8Array<ArrayBuffer>, what: string): Deno.PointerObject {
  const ptr = Deno.UnsafePointer.of(bytes);
  if (ptr === null) {
    throw new Error(`failed to get pointer for ${what}`);
  }
  return ptr;
}

export function readCString(ptr: Deno.PointerValue): string {
  if (ptr === null) {
    throw new Error("null string pointer");
  }
  return new Deno.UnsafePointerView(ptr).getCString();
}

/** Reads a string the library returned and frees it. */
export function takeString(lib: CommonLibrary, ptr: Deno.PointerObject): string {
  const text = readCString(ptr);
  lib.symbols.loadgen_free_string(ptr);
  return text;
}

/** The library's last error message, if any (freed after reading). */
export function lastError(lib: CommonLibrary): string | null {
  const ptr = lib.symbols.loadgen_last_error();
  if (ptr === null) {
    return null;
  }
  return takeString(lib, ptr);
}
