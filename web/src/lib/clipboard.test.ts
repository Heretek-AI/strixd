import { afterEach, describe, expect, test } from "bun:test";
import "../test/mount";
import { copyText } from "./clipboard";

describe("copyText (MB-06)", () => {
  const originalClipboard = Object.getOwnPropertyDescriptor(globalThis.navigator, "clipboard");
  const originalExec = document.execCommand?.bind(document);

  afterEach(() => {
    if (originalClipboard === undefined) {
      delete (globalThis.navigator as { clipboard?: unknown }).clipboard;
    } else {
      Object.defineProperty(globalThis.navigator, "clipboard", originalClipboard);
    }
    if (originalExec !== undefined) {
      document.execCommand = originalExec;
    }
  });

  test("uses the async clipboard API when available", async () => {
    const copied: string[] = [];
    Object.defineProperty(globalThis.navigator, "clipboard", {
      value: { writeText: async (text: string) => copied.push(text) },
      configurable: true,
    });
    expect(await copyText("hello")).toBe(true);
    expect(copied).toEqual(["hello"]);
  });

  test("falls back to execCommand when clipboard API rejects", async () => {
    Object.defineProperty(globalThis.navigator, "clipboard", {
      value: { writeText: async () => Promise.reject(new Error("denied")) },
      configurable: true,
    });
    let used = false;
    document.execCommand = ((command: string) => {
      used = command === "copy";
      return true;
    }) as typeof document.execCommand;
    expect(await copyText("fallback")).toBe(true);
    expect(used).toBe(true);
    expect(document.querySelector("textarea")).toBeNull();
  });

  test("returns false when both paths fail", async () => {
    Object.defineProperty(globalThis.navigator, "clipboard", {
      value: { writeText: async () => Promise.reject(new Error("denied")) },
      configurable: true,
    });
    document.execCommand = (() => false) as typeof document.execCommand;
    expect(await copyText("nope")).toBe(false);
  });
});
