import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export async function onPipelineEvent(
  cb: (type: string, payload: Record<string, unknown>) => void
): Promise<UnlistenFn> {
  const events: [string, string][] = [
    ["pipeline:ingest-start", "ingest-start"],
    ["pipeline:ingest-done", "ingest-done"],
    ["pipeline:graph-built", "graph-built"],
    ["pipeline:layout-hash", "layout-hash"],
    ["pipeline:classify-done", "classify-done"],
    ["pipeline:ocr-needed", "ocr-needed"],
    ["pipeline:compiling", "compiling"],
    ["pipeline:compiled", "compiled"],
    ["pipeline:extracting", "extracting"],
    ["pipeline:extracted", "extracted"],
    ["pipeline:done", "done"],
    ["cache:cleared", "cache-cleared"],
    ["pipeline:compile-attempt", "compile-attempt"],
    ["pipeline:schema-inferred", "schema-inferred"],
    ["pipeline:code-generated", "code-generated"],
    ["pipeline:llm-fix", "llm-fix"],
    ["cache:entry-deleted", "cache-entry-deleted"],
    ["llm:call", "llm-call"],
    ["batch:start", "batch-start"],
    ["batch:file-start", "batch-file-start"],
    ["batch:file-done", "batch-file-done"],
    ["batch:done", "batch-done"],
  ];

  function parsePayload(raw: unknown): Record<string, unknown> {
    if (typeof raw === "string") {
      try {
        const parsed = JSON.parse(raw);
        return parsed && typeof parsed === "object" && !Array.isArray(parsed)
          ? (parsed as Record<string, unknown>)
          : { value: parsed };
      } catch {
        return { value: raw };
      }
    }
    if (raw && typeof raw === "object" && !Array.isArray(raw)) {
      return raw as Record<string, unknown>;
    }
    return { value: raw };
  }

  const listeners: Promise<UnlistenFn>[] = events.map(([eventName, eventType]) =>
    listen<unknown>(eventName, (e) => cb(eventType, parsePayload(e.payload)))
  );

  // Promise.all would reject on the first failure and leave every listener that
  // did register alive forever (the caller only receives a rejection). Settle
  // everything, then either hand back a complete cleanup function or tear down
  // the partial registration before surfacing the error.
  const settled = await Promise.allSettled(listeners);
  const unlisteners: UnlistenFn[] = [];
  let failure: unknown = null;
  for (const result of settled) {
    if (result.status === "fulfilled") unlisteners.push(result.value);
    else failure ??= result.reason;
  }
  if (failure) {
    unlisteners.forEach((u) => u());
    throw failure;
  }
  return () => unlisteners.forEach((u) => u());
}
