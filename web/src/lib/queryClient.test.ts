import { describe, expect, test } from "bun:test";
import { ApiError } from "@/lib/errors";
import { queryClient, shouldRetry } from "@/lib/queryClient";

describe("shouldRetry", () => {
  test("never retries a 401 ApiError", () => {
    expect(shouldRetry(0, new ApiError("unauthorized", { status: 401 }))).toBe(false);
    expect(shouldRetry(1, new ApiError("unauthorized", { status: 401 }))).toBe(false);
  });

  test("retries a 500 once: first failure yes, second failure no", () => {
    // TanStack v5 passes failures-so-far (0 on the first failure),
    // so `< 1` allows exactly one retry (two attempts total).
    expect(shouldRetry(0, new ApiError("boom", { status: 500 }))).toBe(true);
    expect(shouldRetry(1, new ApiError("boom", { status: 500 }))).toBe(false);
    expect(shouldRetry(2, new ApiError("boom", { status: 500 }))).toBe(false);
  });

  test("retries a network ApiError (status 0) once", () => {
    const network = new ApiError("Failed to fetch", {
      status: 0,
      code: "network_error",
      type: "network_error",
    });
    expect(shouldRetry(0, network)).toBe(true);
    expect(shouldRetry(1, network)).toBe(false);
  });

  test("retries plain errors once, like the default-except-401 policy", () => {
    expect(shouldRetry(0, new Error("boom"))).toBe(true);
    expect(shouldRetry(1, new Error("boom"))).toBe(false);
    expect(shouldRetry(0, "boom")).toBe(true);
  });
});

describe("queryClient defaults", () => {
  test("queries: stale 30s, gc 5m, no focus refetch, shouldRetry", () => {
    const queries = queryClient.getDefaultOptions().queries;
    expect(queries?.staleTime).toBe(30_000);
    expect(queries?.gcTime).toBe(5 * 60_000);
    expect(queries?.refetchOnWindowFocus).toBe(false);
    expect(queries?.retry).toBe(shouldRetry);
  });

  test("mutations never retry", () => {
    expect(queryClient.getDefaultOptions().mutations?.retry).toBe(0);
  });
});
