import * as logger from "./_ConsoleWrapper.ts";
import inspect from "object-inspect";

function StringifyParams(params: any[]): string {
  return params.reduce((acc: string, current: unknown) => {
    if (typeof current === "string") {
      return acc + " " + current;
    }

    if (typeof current === "object") {
      let stringObj = inspect(current, { indent: 2, quoteStyle: "double" });
      return acc + " " + stringObj;
    }

    return acc + " " + `${current}`;
  }, "");
}

const FILTERED = ["[Ant Design CSS-in-JS]", "locize.com"];

const originalConsole = {
  trace: console.trace.bind(console),
  debug: console.debug.bind(console),
  info: console.info.bind(console),
  warn: console.warn.bind(console),
  error: console.error.bind(console),
} as const;

function forwardConsole(
  fnName: "trace" | "debug" | "info" | "warn" | "error",
  logger: (message: string) => Promise<void>,
) {
  console[fnName] = (...params: any[]) => {
    originalConsole[fnName](...params);

    let message = StringifyParams(params);

    if (FILTERED.some((filter) => message.includes(filter))) {
      return;
    }

    logger(message);
  };
}

forwardConsole("trace", logger.trace);
forwardConsole("debug", logger.debug);
forwardConsole("info", logger.info);
forwardConsole("warn", logger.warn);
forwardConsole("error", logger.error);

globalThis.addEventListener("unhandledrejection", (event) => {
  const reason = event.reason;
  const message = typeof reason === "string" ? reason : String(reason?.message ?? reason);

  if (isDuplicateFlood(message)) {
    event.preventDefault();
    return;
  }

  console.error("Unhandled Rejection", reason);
});

globalThis.addEventListener(
  "error",
  (event) => {
    // could be undefined on fetch errors
    if (event.error || event.message) {
      const message = String(event.error?.message ?? event.message);
      if (isDuplicateFlood(message)) {
        event.preventDefault();
        return;
      }
      console.error("Uncaught Error:", event.error || event.message);
    }
  },
  true,
);

/// Rejections/errors that repeat many times a second (widget not deployed yet,
/// IPC hiccup during a rebuild) only flood the log; report each distinct
/// message at most once per cooldown instead of on every occurrence.
const FLOOD_COOLDOWN_MS = 10_000;
const FLOOD_MAP_LIMIT = 256;

function isDuplicateFlood(message: string): boolean {
  const lastSeen = ((globalThis as any).__dockbarFloodLog ??= new Map<string, number>());
  const now = Date.now();
  if (now - (lastSeen.get(message) ?? 0) < FLOOD_COOLDOWN_MS) {
    return true;
  }
  // Bound the map so pathological (e.g. ever-changing) messages can't grow it
  // forever; on overflow start over — the next occurrence gets logged anyway.
  if (lastSeen.size >= FLOOD_MAP_LIMIT) {
    lastSeen.clear();
  }
  lastSeen.set(message, now);
  return false;
}
