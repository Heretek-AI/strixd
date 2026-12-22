import { describe, expect, test } from "bun:test";
import { promptHref, viewHref } from "./links";

// S-22 (issue #47): links.ts is the sole internal cross-link
// builder; these pin its output shapes (route.ts owns encoding).

describe("viewHref", () => {
  test("builds view, view/id, and view?params hrefs", () => {
    expect(viewHref("logs")).toBe("#/logs");
    expect(viewHref("chat", "chat-1")).toBe("#/chat/chat-1");
    expect(viewHref("chat", undefined, { prompt: "p1" })).toBe("#/chat?prompt=p1");
    expect(viewHref("chat", "chat-1", { prompt: "p1" })).toBe("#/chat/chat-1?prompt=p1");
  });
});

describe("promptHref", () => {
  test("carries the Prompt Library entry id into Chat", () => {
    expect(promptHref("prompt-smoke-1")).toBe("#/chat?prompt=prompt-smoke-1");
    expect(promptHref("a b")).toBe("#/chat?prompt=a+b");
  });
});
