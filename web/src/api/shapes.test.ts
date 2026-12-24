import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const ROOT = join(import.meta.dir, "../../..");
const shapes = JSON.parse(readFileSync(join(import.meta.dir, "shapes.json"), "utf8")) as Record<
  string,
  unknown
>;

type ShapeNode = unknown;

function leafClass(value: ShapeNode): string {
  if (value === null) {
    return "null";
  }
  if (Array.isArray(value)) {
    return "array";
  }
  return typeof value;
}

/// Recursive keys-only shape diff (S-50): reports every path where
/// `actual` drifts from the expected shape — missing/extra keys,
/// wrapped-vs-bare array mismatches, and leaf class changes.

function objectDrifts(
  expected: Record<string, ShapeNode>,
  actual: Record<string, ShapeNode>,
  path: string,
): string[] {
  const drifts: string[] = [];
  const expectedKeys = Object.keys(expected).sort();
  const actualKeys = Object.keys(actual).sort();
  for (const key of expectedKeys) {
    if (!actualKeys.includes(key)) {
      drifts.push(`${path}.${key}: missing key`);
    }
  }
  for (const key of actualKeys) {
    if (!expectedKeys.includes(key)) {
      drifts.push(`${path}.${key}: unexpected key`);
    }
  }
  for (const key of expectedKeys) {
    if (actualKeys.includes(key)) {
      drifts.push(...diffShape(expected[key], actual[key], `${path}.${key}`));
    }
  }
  return drifts;
}

export function diffShape(expected: ShapeNode, actual: ShapeNode, path = ""): string[] {
  const drifts: string[] = [];
  if (Array.isArray(expected)) {
    if (!Array.isArray(actual)) {
      drifts.push(`${path || "$"}: expected array, got ${leafClass(actual)}`);
      return drifts;
    }
    if (expected.length > 0 && actual.length > 0) {
      drifts.push(...diffShape(expected[0], actual[0], `${path}[0]`));
    }
    return drifts;
  }
  if (expected !== null && typeof expected === "object") {
    if (actual === null || typeof actual !== "object" || Array.isArray(actual)) {
      drifts.push(`${path || "$"}: expected object, got ${leafClass(actual)}`);
      return drifts;
    }
    return objectDrifts(
      expected as Record<string, ShapeNode>,
      actual as Record<string, ShapeNode>,
      path,
    );
  }
  if (leafClass(expected) !== leafClass(actual)) {
    drifts.push(`${path || "$"}: expected ${leafClass(expected)}, got ${leafClass(actual)}`);
  }
  return drifts;
}

describe("shapes.json", () => {
  test("committed shapes are self-consistent", () => {
    expect(diffShape(shapes, structuredClone(shapes))).toEqual([]);
  });

  test("planted wrapped-vs-bare drift fails the diff", () => {
    const drifted = structuredClone(shapes) as typeof shapes;
    // SlotsListResponse unwrapped to its bare slots array.
    drifted.SlotsListResponse = (shapes.SlotsListResponse as { slots: unknown }).slots;
    const drifts = diffShape(shapes, drifted);
    expect(drifts.length).toBeGreaterThan(0);
    expect(drifts.join("\n")).toContain("SlotsListResponse");
  });

  test("planted missing nested key fails the diff", () => {
    const drifted = structuredClone(shapes) as Record<string, never>;
    const checks = (drifted.DoctorReport as { checks: Array<Record<string, unknown>> }).checks;
    delete checks[0].evidence;
    const drifts = diffShape(shapes, drifted);
    expect(drifts.join("\n")).toContain("DoctorReport.checks[0].evidence");
  });

  test("top-level keys match the TS interfaces in api.ts", () => {
    const apiText = readFileSync(join(ROOT, "web/src/api.ts"), "utf8");
    const interfaces = new Map<string, string[]>();
    for (const match of apiText.matchAll(/(?:export\s+)?interface\s+(\w+)\s*\{([\s\S]*?)\n\}/g)) {
      const fields = [...match[2].matchAll(/^\s+(\w+)\??:/gm)].map((f) => f[1]);
      interfaces.set(match[1], fields);
    }
    for (const [root, shape] of Object.entries(shapes)) {
      if (root === "ErrorEnvelope") {
        continue;
      }
      const iface = interfaces.get(root);
      expect(iface, `interface ${root} exists in api.ts`).toBeDefined();
      expect(Object.keys(shape as object).sort()).toEqual([...(iface ?? [])].sort());
    }
  });
});

describe("CONTRACTS.md audit", () => {
  const contracts = readFileSync(join(ROOT, "web/CONTRACTS.md"), "utf8");

  function documentedPaths(): Set<string> {
    const paths = new Set<string>();
    for (const match of contracts.matchAll(/^\| (?:GET|POST|PUT|DELETE)[^|]*\| (`[^`]+`) \|/gm)) {
      paths.add(match[1].replaceAll("`", ""));
    }
    return paths;
  }

  function routerPaths(): Set<string> {
    const paths = new Set<string>();
    for (const file of ["crates/strixd-gateway/src/api.rs", "crates/strixd-gateway/src/lib.rs"]) {
      const text = readFileSync(join(ROOT, file), "utf8");
      for (const match of text.matchAll(/\.route\(\s*"([^"]+)"/g)) {
        paths.add(match[1]);
      }
    }
    return paths;
  }

  test("documented routes == gateway router routes", () => {
    expect([...documentedPaths()].sort()).toEqual([...routerPaths()].sort());
  });

  test("every documented client fn exists in api.ts", () => {
    const apiText = readFileSync(join(ROOT, "web/src/api.ts"), "utf8");
    // Only route rows (path cell starts with `/`); other tables
    // (503 conditions) carry prose in the last cell.
    for (const match of contracts.matchAll(/^\|.*\| `\/[^`]+` \| ([^|]+) \|$/gm)) {
      const cell = match[1].trim();
      if (cell.startsWith("—")) {
        continue;
      }
      for (const fn of cell.split(",").map((s) => s.trim().replaceAll("`", ""))) {
        expect(apiText, `client fn ${fn}`).toMatch(
          new RegExp(`export (?:async )?function ${fn}\\(`),
        );
      }
    }
  });
});
