import { ApiFailure } from "./api-error.ts";

export function retryableFailure(error: unknown) {
  return !(error instanceof ApiFailure) || retryableCode(error.code);
}

export function retryableCode(code: string) {
  return [
    "unavailable",
    "capacity_exceeded",
    "restart_read",
    "timed_out",
  ].includes(code);
}
export function strategyRetryDelay(error: {
  code: string;
  retry_after_ms?: number | null;
}) {
  if (error.retry_after_ms != null) return error.retry_after_ms;
  return error.code === "unavailable" || error.code === "timed_out"
    ? 0
    : undefined;
}
/** Bounded exponential retry with jitter; never used for successful catalog reads. */
export function retryDelay(
  attempt: number,
  random = Math.random,
  retryAfterMs = 0,
) {
  const backoff = 1000 * 2 ** Math.min(attempt, 4) * (0.8 + random() * 0.4);
  return Math.min(2147483647, Math.max(retryAfterMs, Math.min(15000, backoff)));
}

export function failureDelay(
  error: unknown,
  attempt: number,
  random = Math.random,
) {
  return retryDelay(
    attempt,
    random,
    error instanceof ApiFailure ? error.retryAfterMs : undefined,
  );
}
