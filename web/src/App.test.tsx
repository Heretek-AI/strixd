import { describe, expect, test } from "bun:test";
import {
  assertSameOriginPath,
  type ChatMessageRecord,
  type ChatRecord,
  type DoctorReport,
  type DownloadRecord,
  type PromptRecord,
  type RunnerEntry,
  type Slot,
  unpackRecipes,
} from "./api";
import { summarizeBenchmark, validateGateReportPayload } from "./lib/benchmark";
import { buildSystemMessage, exportChatJson, exportChatMarkdown } from "./lib/chatStream";
import {
  doctorSeverity,
  failingChecks,
  filterRunnersByChannel,
  formatBytes,
  formatTemp,
  hasActiveDownloads,
  parseRecipeIds,
  percentUsed,
  shortDigest,
  totalEstimatedBytes,
} from "./lib/format";
import { SseDeltaParser } from "./lib/sse";
import { estimateTokens, isValidToken } from "./lib/token";
import { formatMemoryGiB } from "./views/DashboardView";

describe("unpackRecipes (S-60 kits envelope)", () => {
  const recipe = {
    schema: "strixd.recipe.v2",
    id: "llama-cpp/x",
    name: "X",
    engine: "llama-cpp",
    memory: { estimated_ram_gib: 1, min_host_ram_gib: 32 },
    artifacts: [],
  } as never;

  test("bare array (pre-kits gateway) yields empty kits", () => {
    expect(unpackRecipes([recipe])).toEqual({ recipes: [recipe], kits: [] });
  });

  test("envelope yields recipes and kits", () => {
    const kits = [{ min_ram_gb: 32, recipes: ["llama-cpp/x"], eligible: ["llama-cpp/x"] }];
    expect(unpackRecipes({ recipes: [recipe], kits })).toEqual({
      recipes: [recipe],
      kits,
    });
  });
});

describe("isValidToken", () => {
  test("accepts printable ASCII tokens, rejects whitespace/control/oversize", () => {
    expect(isValidToken("secret-key_1.abc")).toBe(true);
    expect(isValidToken("  padded-token  ")).toBe(true);
    expect(isValidToken("")).toBe(false);
    expect(isValidToken("has space")).toBe(false);
    expect(isValidToken("tab\ttoken")).toBe(false);
    expect(isValidToken("café-token")).toBe(false);
    expect(isValidToken("x".repeat(4097))).toBe(false);
  });
});

describe("assertSameOriginPath", () => {
  test("allows gateway-relative paths, rejects absolute/protocol-relative/backslash", () => {
    expect(() => assertSameOriginPath("/api/v1/slots")).not.toThrow();
    expect(() => assertSameOriginPath("/v1/chat/completions")).not.toThrow();
    expect(() => assertSameOriginPath("/api/v1")).not.toThrow();
    expect(() => assertSameOriginPath("https://evil.example/api/v1/slots")).toThrow();
    expect(() => assertSameOriginPath("//evil.example/api/v1/slots")).toThrow();
    expect(() => assertSameOriginPath("/api/v1\\@evil.example/x")).toThrow();
    expect(() => assertSameOriginPath("/other/path")).toThrow();
    expect(() => assertSameOriginPath("api/v1/slots")).toThrow();
  });
});

describe("formatMemoryGiB", () => {
  test("formats unified memory bytes to GiB", () => {
    expect(formatMemoryGiB(110 * 1024 * 1024 * 1024)).toBe("110.0 GiB");
  });
});

describe("formatBytes", () => {
  test("formats byte edges", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(1024)).toBe("1.0 KiB");
    expect(formatBytes(1.5 * 1024 * 1024)).toBe("1.5 MiB");
    expect(formatBytes(2 * 1024 ** 3)).toBe("2.0 GiB");
    expect(formatBytes(3 * 1024 ** 4)).toBe("3.0 TiB");
    expect(formatBytes(-5)).toBe("0 B");
  });
});

describe("percentUsed", () => {
  test("computes and clamps percentages, null when unknown", () => {
    expect(percentUsed(50, 100)).toBe(50);
    expect(percentUsed(1, 3)).toBe(33.3);
    expect(percentUsed(null, 100)).toBeNull();
    expect(percentUsed(5, null)).toBeNull();
    expect(percentUsed(5, 0)).toBeNull();
    expect(percentUsed(200, 100)).toBe(100);
    expect(percentUsed(0, 100)).toBe(0);
  });
});

describe("doctorSeverity and failingChecks", () => {
  function report(checks: DoctorReport["checks"], ok: boolean): DoctorReport {
    return { checks, ok, amd_card: "card1" };
  }

  // S-18: fixtures carry the full diagnosis shape; the
  // severity/confidence derivation under test here still keys
  // off the legacy status + ok fields.
  function check(
    name: string,
    status: "pass" | "warn" | "fail",
    detail: string,
  ): DoctorReport["checks"][number] {
    return {
      name,
      id: name,
      status,
      severity: status === "pass" ? "ok" : status,
      confidence: "high",
      detail,
      evidence: [detail],
      next_steps: [],
      fixable: false,
    };
  }

  test("pass-only report is ok", () => {
    const value = report([check("dev_kfd", "pass", "ok")], true);
    expect(doctorSeverity(value)).toBe("ok");
    expect(failingChecks(value)).toEqual([]);
  });

  test("warn-only report is warn when ok", () => {
    const value = report([check("user_groups", "warn", "check")], true);
    expect(doctorSeverity(value)).toBe("warn");
  });

  test("fail dominates warn and a not-ok report", () => {
    const value = report(
      [check("user_groups", "warn", "check"), check("dev_kfd", "fail", "missing")],
      false,
    );
    expect(doctorSeverity(value)).toBe("fail");
    expect(failingChecks(value)).toEqual(["dev_kfd"]);
    expect(doctorSeverity(report([check("user_groups", "warn", "check")], false))).toBe("fail");
  });
});

describe("filterRunnersByChannel", () => {
  test("keeps only entries with a release on the selected Channel", () => {
    const release = { version: "1.0", url: "https://example.com/a.deb", sha256: "a".repeat(64) };
    const entries: RunnerEntry[] = [
      {
        id: "nightly-only",
        engine: "gufo",
        upstream_repo: "gufo-org/gufo",
        configuration: "rocm-gfx1151",
        recipe_dir: "runners/gufo",
        channels: { nightly: release, verified: null },
      },
      {
        id: "verified-only",
        engine: "llama-cpp",
        upstream_repo: "ggml-org/llama.cpp",
        configuration: "rocm-gfx1151",
        recipe_dir: "runners/llama-cpp",
        channels: { nightly: null, verified: release },
      },
      {
        id: "unpublished",
        engine: "libosmos",
        upstream_repo: "mrsirg97-rgb/libosmos",
        configuration: "rocm-gfx1151",
        recipe_dir: "runners/libosmos",
        channels: { nightly: null, verified: null },
      },
    ];
    expect(filterRunnersByChannel(entries, "nightly").map((entry) => entry.id)).toEqual([
      "nightly-only",
    ]);
    expect(filterRunnersByChannel(entries, "verified").map((entry) => entry.id)).toEqual([
      "verified-only",
    ]);
  });
});

describe("parseRecipeIds", () => {
  test("trims, drops empties, and dedupes preserving order", () => {
    expect(parseRecipeIds(" recipe-a, recipe-b ,recipe-a,, ")).toEqual(["recipe-a", "recipe-b"]);
    expect(parseRecipeIds("")).toEqual([]);
    expect(parseRecipeIds(" , ,")).toEqual([]);
  });
});

describe("slot and download helpers", () => {
  function slot(estimatedRamBytes: number): Slot {
    return {
      id: "slot-1",
      recipe_id: "recipe-a",
      engine: "gufo",
      state: "running",
      pinned: false,
      estimated_ram_bytes: estimatedRamBytes,
      last_used_at_unix_ms: 0,
    };
  }

  test("totalEstimatedBytes sums Slot estimates", () => {
    expect(totalEstimatedBytes([slot(10), slot(32)])).toBe(42);
    expect(totalEstimatedBytes([])).toBe(0);
  });

  test("hasActiveDownloads follows pending/downloading states", () => {
    function download(state: string): DownloadRecord {
      return {
        id: "dl-1",
        recipe_id: null,
        source: "https://example.com/model.gguf",
        dest_path: "/data/models/model.gguf",
        total_bytes: 100,
        downloaded_bytes: 0,
        sha256: null,
        state,
        created_at: 0,
        updated_at: 0,
      };
    }
    expect(hasActiveDownloads([download("downloading")])).toBe(true);
    expect(hasActiveDownloads([download("pending")])).toBe(true);
    expect(hasActiveDownloads([download("complete"), download("failed")])).toBe(false);
    expect(hasActiveDownloads([])).toBe(false);
  });
});

describe("formatTemp and shortDigest", () => {
  test("render unknown values as an em dash", () => {
    expect(formatTemp(null)).toBe("—");
    expect(formatTemp(55_000)).toBe("55.0 °C");
    expect(formatTemp(-5_000)).toBe("-5.0 °C");
    expect(shortDigest(null)).toBe("—");
    expect(shortDigest(undefined)).toBe("—");
    expect(shortDigest("abc")).toBe("abc");
    expect(shortDigest("a".repeat(64))).toBe(`${"a".repeat(12)}…`);
  });
});

function sampleChat(): ChatRecord {
  return {
    id: "chat-1",
    title: "Hello bench",
    route_alias: "fast-chat",
    recipe_id: null,
    created_at: 1000,
    updated_at: 2000,
  };
}

function sampleMessages(): ChatMessageRecord[] {
  return [
    { id: "m1", chat_id: "chat-1", role: "user", content: "Hi", created_at: 1100 },
    { id: "m2", chat_id: "chat-1", role: "assistant", content: "Hello!", created_at: 1200 },
  ];
}

describe("exportChatMarkdown", () => {
  test("renders the exact heading, metadata, and role sections", () => {
    expect(exportChatMarkdown(sampleChat(), sampleMessages())).toBe(
      [
        "# Hello bench",
        "",
        "- Chat: chat-1",
        "- Route: fast-chat",
        "- Recipe: —",
        "- Created: 1000",
        "- Updated: 2000",
        "",
        "## user",
        "",
        "Hi",
        "",
        "## assistant",
        "",
        "Hello!",
        "",
      ].join("\n"),
    );
  });

  test("an empty thread is just the header plus a newline", () => {
    const text = exportChatMarkdown(sampleChat(), []);
    expect(text.endsWith("- Updated: 2000\n")).toBe(true);
    expect(text.includes("##")).toBe(false);
  });
});

describe("exportChatJson", () => {
  test("serializes the {chat, messages} shape", () => {
    const parsed = JSON.parse(exportChatJson(sampleChat(), sampleMessages())) as unknown;
    expect(parsed).toEqual({ chat: sampleChat(), messages: sampleMessages() });
  });
});

describe("estimateTokens", () => {
  test("uses the chars/4 ceil heuristic over code points", () => {
    expect(estimateTokens("")).toBe(0);
    expect(estimateTokens("abcd")).toBe(1);
    expect(estimateTokens("abcde")).toBe(2);
    expect(estimateTokens("hello world")).toBe(3);
    expect(estimateTokens("héllo")).toBe(2);
  });
});

describe("summarizeBenchmark", () => {
  test("partitions TTFT and decode windows at fixed timestamps", () => {
    const summary = summarizeBenchmark({
      startedAtMs: 1000,
      firstTokenAtMs: 1500,
      endedAtMs: 3500,
      outputText: "x".repeat(40),
    });
    expect(summary).toEqual({
      ttftMs: 500,
      totalMs: 2500,
      decodeMs: 2000,
      estTokens: 10,
      decodeTokS: 5,
    });
  });

  test("no first token means TTFT is the whole run and decode is null", () => {
    const summary = summarizeBenchmark({
      startedAtMs: 100,
      firstTokenAtMs: null,
      endedAtMs: 600,
      outputText: "abcd",
    });
    expect(summary.ttftMs).toBe(500);
    expect(summary.totalMs).toBe(500);
    expect(summary.decodeMs).toBe(0);
    expect(summary.decodeTokS).toBeNull();
  });

  test("a first token at the end leaves no decode window", () => {
    const summary = summarizeBenchmark({
      startedAtMs: 0,
      firstTokenAtMs: 900,
      endedAtMs: 900,
      outputText: "abcdefgh",
    });
    expect(summary.decodeTokS).toBeNull();
    expect(summary.estTokens).toBe(2);
  });
});

describe("validateGateReportPayload", () => {
  const valid = {
    runner_id: "gufo-rocm-gfx1151",
    version: "1.2.3",
    sha256: "a".repeat(64),
    url: "https://example.com/gufo.deb",
    result: "pass",
  };

  test("accepts a canonical payload", () => {
    expect(validateGateReportPayload(valid)).toEqual([]);
    expect(validateGateReportPayload({ ...valid, url: undefined })).toEqual([]);
    expect(validateGateReportPayload({ ...valid, result: "fail" })).toEqual([]);
  });

  test("rejects uppercase or short sha256 digests", () => {
    expect(validateGateReportPayload({ ...valid, sha256: "A".repeat(64) }).length).toBe(1);
    expect(validateGateReportPayload({ ...valid, sha256: "abc" }).length).toBe(1);
    expect(validateGateReportPayload({ ...valid, sha256: "g".repeat(64) }).length).toBe(1);
  });

  test("rejects bad urls, results, and whitespace ids", () => {
    expect(validateGateReportPayload({ ...valid, url: "http://example.com/x.deb" }).length).toBe(1);
    expect(validateGateReportPayload({ ...valid, url: "https:///x.deb" }).length).toBe(1);
    expect(validateGateReportPayload({ ...valid, url: "https://exa mple.com/x" }).length).toBe(1);
    expect(validateGateReportPayload({ ...valid, result: "passed" }).length).toBe(1);
    expect(validateGateReportPayload({ ...valid, runner_id: "has space" }).length).toBe(1);
    expect(validateGateReportPayload({ ...valid, runner_id: "" }).length).toBe(1);
    expect(validateGateReportPayload({ ...valid, version: "1 2" }).length).toBe(1);
  });
});

describe("SseDeltaParser", () => {
  test("accumulates deltas across chunk boundaries split mid-line", () => {
    const parser = new SseDeltaParser();
    expect(parser.push('data: {"choices":[{"delta":{"content":"hel')).toBe("");
    expect(parser.push('lo"}}]}\n\n')).toBe("hello");
    expect(parser.push('data: {"choices":[{"delta":{"content":" world"}}]}\n')).toBe(" world");
    expect(parser.push("data: [DONE]\n\n")).toBe("");
  });

  test("ignores non-data lines and malformed JSON, flush drains the tail", () => {
    const parser = new SseDeltaParser();
    expect(parser.push(": ping\n")).toBe("");
    expect(parser.push("data: not-json\n")).toBe("");
    expect(parser.push('data: {"choices":[{"delta":{"content":"tail"}}]}')).toBe("");
    expect(parser.flush()).toBe("tail");
    expect(parser.flush()).toBe("");
  });

  test("throws on explicit error payload after content", () => {
    const parser = new SseDeltaParser();
    expect(parser.push('data: {"choices":[{"delta":{"content":"hi"}}]}\n')).toBe("hi");
    expect(() => parser.push('data: {"error":{"message":"boom"}}\n')).toThrow("boom");
  });

  test("handles CRLF line endings", () => {
    const parser = new SseDeltaParser();
    expect(parser.push('data: {"choices":[{"delta":{"content":"x"}}]}\r\n')).toBe("x");
  });
});

describe("buildSystemMessage", () => {
  function prompt(systemPrompt: string | null, body: string): PromptRecord {
    return {
      id: "p1",
      title: "Terse",
      body,
      system_prompt: systemPrompt,
      created_at: 1,
      updated_at: 2,
    };
  }

  test("prefers system_prompt, falls back to body, null when empty", () => {
    expect(buildSystemMessage(prompt("Be terse.", "Answer briefly."))).toEqual({
      role: "system",
      content: "Be terse.",
    });
    expect(buildSystemMessage(prompt(null, "Answer briefly."))).toEqual({
      role: "system",
      content: "Answer briefly.",
    });
    expect(buildSystemMessage(prompt("  ", "Body text."))).toEqual({
      role: "system",
      content: "Body text.",
    });
    expect(buildSystemMessage(prompt(null, "  "))).toBeNull();
    expect(buildSystemMessage(null)).toBeNull();
    expect(buildSystemMessage(undefined)).toBeNull();
  });
});
