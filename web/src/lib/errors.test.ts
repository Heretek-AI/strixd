import { describe, expect, test } from "bun:test";
import {
  ApiError,
  apiErrorFromEnvelope,
  errorMessage,
  isApiError,
  networkApiError,
} from "@/lib/errors";
import { getDoctor } from "../api";

describe("ApiError", () => {
  test("carries status, code, and type with unknown defaults", () => {
    const error = new ApiError("boom", { status: 503 });
    expect(error).toBeInstanceOf(Error);
    expect(error.name).toBe("ApiError");
    expect(error.message).toBe("boom");
    expect(error.status).toBe(503);
    expect(error.code).toBe("unknown");
    expect(error.type).toBe("unknown");
  });
});

describe("isApiError", () => {
  test("is true only for ApiError", () => {
    expect(isApiError(new ApiError("x", { status: 500 }))).toBe(true);
    expect(isApiError(new Error("x"))).toBe(false);
    expect(isApiError("x")).toBe(false);
    expect(isApiError(null)).toBe(false);
    expect(isApiError(undefined)).toBe(false);
    expect(isApiError({ status: 401 })).toBe(false);
  });
});

describe("errorMessage", () => {
  test("passes ApiError and Error messages through", () => {
    expect(errorMessage(new ApiError("api boom", { status: 500 }))).toBe("api boom");
    expect(errorMessage(new Error("plain boom"))).toBe("plain boom");
  });

  test("passes a non-empty string through", () => {
    expect(errorMessage("string boom")).toBe("string boom");
  });

  test("falls back for empty and non-error values", () => {
    expect(errorMessage("")).toBe("Something went wrong.");
    expect(errorMessage(new Error(""))).toBe("Something went wrong.");
    expect(errorMessage(null)).toBe("Something went wrong.");
    expect(errorMessage(undefined)).toBe("Something went wrong.");
    expect(errorMessage(42)).toBe("Something went wrong.");
    expect(errorMessage({ message: "shaped" })).toBe("Something went wrong.");
  });
});

describe("apiErrorFromEnvelope", () => {
  test("parses the mgmt envelope {error:{message,type,code}}", () => {
    const error = apiErrorFromEnvelope(503, {
      error: {
        message: "store not configured",
        type: "server_error",
        code: "store_not_configured",
      },
    });
    expect(error.message).toBe("store not configured");
    expect(error.status).toBe(503);
    expect(error.code).toBe("store_not_configured");
    expect(error.type).toBe("server_error");
  });

  test("parses the OpenAI envelope (message/type/param/code)", () => {
    const error = apiErrorFromEnvelope(404, {
      error: {
        message: 'model "fast-chat" not found',
        type: "invalid_request_error",
        param: null,
        code: "model_not_found",
      },
    });
    expect(error.message).toBe('model "fast-chat" not found');
    expect(error.status).toBe(404);
    expect(error.code).toBe("model_not_found");
    expect(error.type).toBe("invalid_request_error");
  });

  test("tolerates a null code (OpenAI shape) as unknown", () => {
    const error = apiErrorFromEnvelope(400, {
      error: { message: "bad request", type: "invalid_request_error", code: null },
    });
    expect(error.message).toBe("bad request");
    expect(error.code).toBe("unknown");
    expect(error.type).toBe("invalid_request_error");
  });

  test("non-envelope bodies keep the status with unknown code/type", () => {
    for (const body of [null, "oops", { detail: "nope" }, { error: "nope" }]) {
      const error = apiErrorFromEnvelope(500, body);
      expect(error.message).toBe("Request failed (500)");
      expect(error.status).toBe(500);
      expect(error.code).toBe("unknown");
      expect(error.type).toBe("unknown");
    }
  });
});

describe("networkApiError", () => {
  test("wraps a fetch rejection as status 0 network_error", () => {
    const error = networkApiError(new TypeError("Failed to fetch"));
    expect(error).toBeInstanceOf(ApiError);
    expect(error.status).toBe(0);
    expect(error.code).toBe("network_error");
    expect(error.type).toBe("network_error");
    expect(error.message).toBe("Failed to fetch");
  });

  test("falls back to a generic message for non-errors", () => {
    const error = networkApiError("down");
    expect(error.status).toBe(0);
    expect(error.code).toBe("network_error");
    expect(error.message).toBe("Network request failed.");
  });
});

async function captureRejection(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected the promise to reject");
}

async function withFetchStub(
  fetchImpl: (input: unknown, init?: unknown) => Promise<Response>,
  run: () => Promise<void>,
): Promise<void> {
  const globals = globalThis as { window?: unknown; fetch: unknown };
  const originalWindow = globals.window;
  const originalFetch = globals.fetch;
  globals.window = { location: { origin: "http://127.0.0.1:8080" } };
  globals.fetch = fetchImpl;
  try {
    await run();
  } finally {
    globals.window = originalWindow;
    globals.fetch = originalFetch;
  }
}

describe("gateway transport errors", () => {
  test("a 401 envelope becomes an ApiError with envelope fields", async () => {
    await withFetchStub(
      async () =>
        new Response(
          JSON.stringify({
            error: {
              message: "invalid or missing API key",
              type: "invalid_request_error",
              param: null,
              code: "invalid_api_key",
            },
          }),
          { status: 401, headers: { "content-type": "application/json" } },
        ),
      async () => {
        const error = await captureRejection(getDoctor());
        expect(isApiError(error)).toBe(true);
        if (isApiError(error)) {
          expect(error.status).toBe(401);
          expect(error.code).toBe("invalid_api_key");
          expect(error.type).toBe("invalid_request_error");
          expect(error.message).toBe("invalid or missing API key");
        }
      },
    );
  });

  test("a non-JSON 500 keeps the status with unknown code", async () => {
    await withFetchStub(
      async () => new Response("oops", { status: 500 }),
      async () => {
        const error = await captureRejection(getDoctor());
        expect(isApiError(error)).toBe(true);
        if (isApiError(error)) {
          expect(error.status).toBe(500);
          expect(error.code).toBe("unknown");
          expect(error.type).toBe("unknown");
          expect(error.message).toBe("Request failed (500)");
        }
      },
    );
  });

  test("a rejected fetch becomes status 0 network_error", async () => {
    await withFetchStub(
      async () => {
        throw new TypeError("Failed to fetch");
      },
      async () => {
        const error = await captureRejection(getDoctor());
        expect(isApiError(error)).toBe(true);
        if (isApiError(error)) {
          expect(error.status).toBe(0);
          expect(error.code).toBe("network_error");
          expect(error.message).toBe("Failed to fetch");
        }
      },
    );
  });
});
