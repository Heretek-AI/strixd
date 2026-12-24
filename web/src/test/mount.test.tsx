import { describe, expect, test } from "bun:test";
import { QueryError } from "../views/QueryError";
import { click, mount, settle } from "./mount";

describe("DOM harness spike (S-49)", () => {
  test("QueryError retry click fires onRetry", async () => {
    let retries = 0;
    const view = mount(<QueryError message="boom" onRetry={() => retries++} />);
    try {
      const button = view.container.querySelector("button");
      expect(button).not.toBeNull();
      click(button as Element);
      await settle();
      expect(retries).toBe(1);
      expect(view.container.textContent).toContain("boom");
      expect(view.container.textContent).toContain("Retry");
    } finally {
      view.unmount();
    }
  });
});
