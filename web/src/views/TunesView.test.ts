import { describe, expect, test } from "bun:test";
import type { TuneDocument } from "../api";
import { documentFromDraft, draftFromDocument, parseExtraArgs, tuneDraftDirty } from "./TunesView";

const baseline: TuneDocument = {
  schema: "strixd.tune.v1",
  id: "test-tune",
  name: "Test Tune",
  engine: null,
  context_length: 32768,
  launch: { extra_args: ["--flash-attn", "on"], sentinel: false },
  vision: false,
  speculation: false,
  enable_thinking: false,
};

describe("tune draft helpers", () => {
  test("draftFromDocument round-trips the baseline unchanged", () => {
    const draft = draftFromDocument(baseline);
    expect(documentFromDraft(baseline, draft)).toEqual(baseline);
    expect(tuneDraftDirty(draft, baseline)).toBe(false);
  });

  test("parseExtraArgs trims lines and drops blanks", () => {
    expect(parseExtraArgs("  --a b \n\n--c\n")).toEqual(["--a b", "--c"]);
    expect(parseExtraArgs("")).toEqual([]);
  });

  test("every field flip dirties the draft", () => {
    const draft = draftFromDocument(baseline);
    expect(tuneDraftDirty({ ...draft, contextLength: "8192" }, baseline)).toBe(true);
    expect(tuneDraftDirty({ ...draft, extraArgsText: "" }, baseline)).toBe(true);
    expect(tuneDraftDirty({ ...draft, sentinel: true }, baseline)).toBe(true);
    expect(tuneDraftDirty({ ...draft, vision: true }, baseline)).toBe(true);
    expect(tuneDraftDirty({ ...draft, speculation: true }, baseline)).toBe(true);
    expect(tuneDraftDirty({ ...draft, enableThinking: true }, baseline)).toBe(true);
  });

  test("documentFromDraft preserves identity fields from the baseline", () => {
    const draft = { ...draftFromDocument(baseline), contextLength: "8192" };
    const next = documentFromDraft(baseline, draft);
    expect(next.id).toBe(baseline.id);
    expect(next.schema).toBe(baseline.schema);
    expect(next.name).toBe(baseline.name);
    expect(next.engine).toBe(baseline.engine);
    expect(next.context_length).toBe(8192);
  });
});
