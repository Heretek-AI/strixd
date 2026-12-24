import { describe, expect, test } from "bun:test";
import { promptFormDirty } from "./PromptsView";

describe("promptFormDirty", () => {
  test("create mode: empty is clean, any text is dirty", () => {
    expect(promptFormDirty({ title: "", body: "", systemPrompt: "", editing: undefined })).toBe(
      false,
    );
    expect(promptFormDirty({ title: "t", body: "", systemPrompt: "", editing: undefined })).toBe(
      true,
    );
    expect(promptFormDirty({ title: "", body: "b", systemPrompt: "", editing: undefined })).toBe(
      true,
    );
  });

  test("edit mode: identical fields clean, any change dirty", () => {
    const editing = { title: "T", body: "B", system_prompt: null };
    expect(promptFormDirty({ title: "T", body: "B", systemPrompt: "", editing })).toBe(false);
    expect(promptFormDirty({ title: "T2", body: "B", systemPrompt: "", editing })).toBe(true);
    expect(promptFormDirty({ title: "T", body: "B", systemPrompt: "sys", editing })).toBe(true);
    expect(
      promptFormDirty({
        title: "T",
        body: "B",
        systemPrompt: "sys",
        editing: { title: "T", body: "B", system_prompt: "sys" },
      }),
    ).toBe(false);
  });
});
