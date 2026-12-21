import { describe, expect, test } from "bun:test";
import { formatMemoryGiB } from "./App";

describe("formatMemoryGiB", () => {
  test("formats unified memory bytes to GiB", () => {
    expect(formatMemoryGiB(110 * 1024 * 1024 * 1024)).toBe("110.0 GiB");
  });
});
