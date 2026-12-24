import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { COPY } from "../copy";
import { ApiError } from "../lib/errors";
import { QueryError } from "./QueryError";

describe("QueryError", () => {
  test("store_not_configured renders the store copy", () => {
    const error = new ApiError("no data directory", {
      status: 503,
      code: "store_not_configured",
    });
    const html = renderToStaticMarkup(<QueryError error={error} onRetry={() => {}} />);
    expect(html).toContain(COPY.states.storeNotConfigured);
    expect(html).toContain(COPY.actions.retry);
    expect(html).toContain('role="alert"');
  });

  test("401 renders token-required copy", () => {
    const html = renderToStaticMarkup(
      <QueryError error={new ApiError("nope", { status: 401 })} onRetry={() => {}} />,
    );
    expect(html).toContain(COPY.states.tokenRequired);
  });

  test("pre-derived message still renders verbatim", () => {
    const html = renderToStaticMarkup(<QueryError message="custom failure" onRetry={() => {}} />);
    expect(html).toContain("custom failure");
  });
});
