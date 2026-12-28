import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const ROOT = join(import.meta.dir, "../../..");
const shapes = JSON.parse(readFileSync(join(import.meta.dir, "shapes.json"), "utf8")) as Record<
  string,
  unknown
>;
const realBodies = JSON.parse(
  readFileSync(join(import.meta.dir, "real-bodies.json"), "utf8"),
) as Record<string, unknown>;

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

function topLevelInterfaceFields(body: string): string[] {
  const fields: string[] = [];
  let depth = 0;
  for (const line of body.split("\n")) {
    if (depth === 0) {
      const field = /^\s+(\w+)\??:/.exec(line);
      if (field !== null) {
        fields.push(field[1]);
      }
    }
    for (const char of line) {
      if (char === "{") {
        depth += 1;
      } else if (char === "}") {
        depth -= 1;
      }
    }
  }
  return fields;
}

describe("shapes.json", () => {
  test("committed shapes match the real-body contract fixtures at every nested path", () => {
    expect(Object.keys(realBodies).sort()).toEqual(Object.keys(shapes).sort());
    for (const [root, body] of Object.entries(realBodies)) {
      expect(diffShape(shapes[root], body), `root ${root}`).toEqual([]);
    }
  });

  test("planted nested leaf drift fails against the real fixture", () => {
    const drifted = structuredClone(shapes) as typeof shapes;
    const slots = (drifted.SlotsListResponse as { slots: Array<Record<string, unknown>> }).slots;
    slots[0].pinned = "yes";
    const drifts = diffShape(drifted.SlotsListResponse, realBodies.SlotsListResponse);
    expect(drifts.join("\n")).toContain(".slots[0].pinned");
  });

  test("nested contract fields are present with the live wire types", () => {
    const recipe = shapes.Recipe as Record<string, unknown>;
    expect(typeof recipe.task).toBe("string");
    const supports = (
      shapes.RunnerEntry as { supports?: { accel?: unknown; draft_kinds?: unknown } }
    ).supports;
    expect(supports).toBeDefined();
    expect(typeof supports?.accel).toBe("string");
    expect(Array.isArray(supports?.draft_kinds)).toBe(true);
    const tune = shapes.TuneDocument as Record<string, unknown>;
    expect(typeof tune.speculation_mode).toBe("string");
    expect(typeof tune.kv_cache_quant).toBe("string");
    const memory = shapes.MemoryStatus as { host_guard?: unknown };
    expect(memory.host_guard).toBeDefined();
    const fit = shapes.RecipeFit as { session_fit?: unknown };
    expect(fit.session_fit).toBeDefined();
    const benchmark = shapes.BenchmarkRecord as Record<string, unknown>;
    expect(typeof benchmark.outcome).toBe("string");
    expect(typeof benchmark.heuristic).toBe("boolean");
    const gate = shapes.GateReport as { correctness?: unknown; runner_image_digest?: unknown };
    expect(gate.correctness).toBeDefined();
    expect(typeof gate.runner_image_digest).toBe("string");
  });

  test("Tune, Slot, and Connect fixtures match live wire representations", () => {
    const tune = realBodies.TuneDocument as Record<string, unknown>;
    expect(tune.engine).toBe("llama-cpp");
    const snapshot = realBodies.TuneSnapshot as {
      active: Record<string, unknown>;
      default: Record<string, unknown>;
    };
    expect(snapshot.active.engine).toBe("llama-cpp");
    expect(snapshot.default.engine).toBe("llama-cpp");

    const slot = (realBodies.SlotsListResponse as { slots: Array<Record<string, unknown>> })
      .slots[0];
    expect(typeof slot.last_ttft_ms).toBe("number");
    expect(
      (shapes.SlotsListResponse as { slots: Array<Record<string, unknown>> }).slots[0].last_ttft_ms,
    ).toBe(42.5);
    const omitted = { ...slot };
    delete omitted.last_ttft_ms;
    expect(JSON.stringify(omitted)).not.toContain("last_ttft_ms");

    const expectedPaths: Record<string, string> = {
      models: "/v1/models",
      chat_completions: "/v1/chat/completions",
      responses: "/v1/responses",
      messages: "/v1/messages",
      embeddings: "/v1/embeddings",
      rerank: "/v1/rerank",
      audio_speech: "/v1/audio/speech",
      audio_transcriptions: "/v1/audio/transcriptions",
      audio_translations: "/v1/audio/translations",
      images_generations: "/v1/images/generations",
      images_edits: "/v1/images/edits",
      systemone: "/v1/systemone",
      classify: "/v1/classify",
    };
    const connect = realBodies.ConnectResponse as {
      endpoints: Record<string, string>;
      routes: Array<{ endpoints: Record<string, string> }>;
    };
    expect(connect.endpoints).toEqual(expectedPaths);
    expect(connect.routes[0]?.endpoints).toEqual(expectedPaths);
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

  test("top-level keys match the TS interfaces in api.ts and shared contract types", () => {
    const apiText = [
      readFileSync(join(ROOT, "web/src/api.ts"), "utf8"),
      readFileSync(join(ROOT, "web/src/lib/benchmark.ts"), "utf8"),
    ].join("\n");
    const interfaces = new Map<string, { extends: string[]; fields: string[] }>();
    for (const match of apiText.matchAll(
      /(?:export\s+)?interface\s+(\w+)(?:\s+extends\s+([\w,\s]+))?\s*\{([\s\S]*?)\n\}/g,
    )) {
      interfaces.set(match[1], {
        extends: (match[2] ?? "")
          .split(",")
          .map((name) => name.trim())
          .filter((name) => name.length > 0),
        fields: topLevelInterfaceFields(match[3]),
      });
    }
    function fieldsFor(name: string, seen: Set<string> = new Set()): string[] {
      const iface = interfaces.get(name);
      if (iface === undefined || seen.has(name)) {
        return [];
      }
      seen.add(name);
      return [...iface.extends.flatMap((base) => fieldsFor(base, seen)), ...iface.fields];
    }
    for (const [root, shape] of Object.entries(shapes)) {
      if (root === "ErrorEnvelope") {
        continue;
      }
      expect(interfaces.has(root), `interface ${root} exists in api.ts`).toBe(true);
      expect(Object.keys(shape as object).sort()).toEqual([...fieldsFor(root)].sort());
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
