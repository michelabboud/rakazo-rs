// The slice of `@rakazo/db` the vendored operations import.
// The helper never fetches and never writes run state, so the
// security-event recorder is a no-op here (the Rust SSRF layer
// owns that record); the expired-approval text is TS's verbatim.

/** TS `APPROVAL_EXPIRED_RESULT` (`db/src/threads/thread-ask.ts`). */
export const APPROVAL_EXPIRED_RESULT = {
  error:
    "Nobody answered the approval request in time, so this was not done. Don't retry in this run; mention it in your reply.",
  expired: true,
} as const;

/** TS `recordSecurityEvent` signature, no-op in the helper. */
export function recordSecurityEvent(_event: unknown): Promise<void> {
  return Promise.resolve();
}
