// The slice of `@rakazo/core` the vendored operations import,
// re-exported from the copied primitive files. The full core
// barrel pulls the database client and run engine, which the
// helper must not load. Values are the TS ones.

export { withAbort } from "./core-src/primitives/async.js";
export { argumentGiven } from "./core-src/primitives/given-arguments.js";
export {
  ResponseTooLargeError,
  readBoundedResponseBytes,
} from "./core-src/primitives/response-bytes.js";
export { parseRetryAfter } from "./core-src/primitives/retry-policy.js";
export { sliceWellFormed } from "./core-src/primitives/slice-well-formed.js";

/** TS `APPROVED_ACTION_NOT_RUN_ERROR` (`core/src/runs/run-error.ts`). */
export const APPROVED_ACTION_NOT_RUN_ERROR =
  "The model did not run the approved action. Try again.";
