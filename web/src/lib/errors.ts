// Structured gateway error carried from the `{error:{message,type,code}}`
// envelope (mgmt `api_error` and OpenAI `openai_error` share the shape).

export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly type: string;

  constructor(message: string, init: { status: number; code?: string; type?: string }) {
    super(message);
    this.name = "ApiError";
    this.status = init.status;
    this.code = init.code ?? "unknown";
    this.type = init.type ?? "unknown";
  }
}

export function isApiError(error: unknown): error is ApiError {
  return error instanceof ApiError;
}

export function errorMessage(error: unknown): string {
  if (error instanceof Error) {
    return error.message.length > 0 ? error.message : "Something went wrong.";
  }
  if (typeof error === "string" && error.length > 0) {
    return error;
  }
  return "Something went wrong.";
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function nonEmptyString(value: unknown): string | null {
  return typeof value === "string" && value.length > 0 ? value : null;
}

/// Lift a gateway error envelope off an already-parsed body. A
/// non-JSON or non-envelope body (passed as `null` by the caller)
/// keeps the HTTP status with `unknown` code/type.
export function apiErrorFromEnvelope(
  status: number,
  body: unknown,
  fallbackMessage: string = `Request failed (${status})`,
): ApiError {
  if (isRecord(body) && isRecord(body.error)) {
    return new ApiError(nonEmptyString(body.error.message) ?? fallbackMessage, {
      status,
      code: nonEmptyString(body.error.code) ?? "unknown",
      type: nonEmptyString(body.error.type) ?? "unknown",
    });
  }
  return new ApiError(fallbackMessage, { status, code: "unknown", type: "unknown" });
}

/// A rejected `fetch` (network failure, no HTTP response): status 0
/// keeps `isApiError` uniform for query/mutation errors, and the
/// retry predicate treats status 0 as retryable.
export function networkApiError(error: unknown): ApiError {
  const message =
    error instanceof Error && error.message.length > 0 ? error.message : "Network request failed.";
  return new ApiError(message, { status: 0, code: "network_error", type: "network_error" });
}
