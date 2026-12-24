import { describe, expect, test } from "bun:test";
import { COPY } from "../copy";
import { ApiError } from "./errors";
import { reasonFor } from "./query";

describe("reasonFor", () => {
  test("store_not_configured maps to the store copy", () => {
    const error = new ApiError("no data directory", {
      status: 503,
      code: "store_not_configured",
      type: "store_error",
    });
    expect(reasonFor(error)).toBe(COPY.states.storeNotConfigured);
  });

  test("401 maps to token-required copy", () => {
    expect(reasonFor(new ApiError("unauthorized", { status: 401 }))).toBe(
      COPY.states.tokenRequired,
    );
  });

  test("404 maps to not-available copy", () => {
    expect(reasonFor(new ApiError("missing", { status: 404 }))).toBe(COPY.states.notAvailable);
  });

  test("other API errors keep their gateway message", () => {
    expect(reasonFor(new ApiError("slot exploded", { status: 500 }))).toBe("slot exploded");
  });

  test("non-API errors fall back to errorMessage", () => {
    expect(reasonFor(new Error("boom"))).toBe("boom");
    expect(reasonFor(undefined)).toBe("Something went wrong.");
  });
});
