import { describe, expect, test } from "bun:test";
import { AREAS } from "./app/areas";
import { COPY } from "./copy";

describe("copy seam", () => {
  test("every nav area resolves its label in COPY.nav", () => {
    for (const area of AREAS) {
      expect(area.name in COPY.nav).toBe(true);
      expect(area.label).toBe(COPY.nav[area.name]);
    }
  });

  test("COPY.nav covers exactly the registered areas", () => {
    expect(Object.keys(COPY.nav).sort()).toEqual(AREAS.map((a) => a.name).sort());
  });
});
