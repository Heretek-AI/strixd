import { describe, expect, test } from "bun:test";
import { formatMemoryGiB } from "./App";
import {
  assertSameOriginPath,
  type DoctorReport,
  type DownloadRecord,
  doctorSeverity,
  failingChecks,
  filterRunnersByChannel,
  formatBytes,
  formatTemp,
  hasActiveDownloads,
  isValidToken,
  parseRecipeIds,
  percentUsed,
  type RunnerEntry,
  type Slot,
  shortDigest,
  totalEstimatedBytes,
} from "./api";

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

  test("pass-only report is ok", () => {
    const value = report([{ name: "dev_kfd", status: "pass", detail: "ok" }], true);
    expect(doctorSeverity(value)).toBe("ok");
    expect(failingChecks(value)).toEqual([]);
  });

  test("warn-only report is warn when ok", () => {
    const value = report([{ name: "user_groups", status: "warn", detail: "check" }], true);
    expect(doctorSeverity(value)).toBe("warn");
  });

  test("fail dominates warn and a not-ok report", () => {
    const value = report(
      [
        { name: "user_groups", status: "warn", detail: "check" },
        { name: "dev_kfd", status: "fail", detail: "missing" },
      ],
      false,
    );
    expect(doctorSeverity(value)).toBe("fail");
    expect(failingChecks(value)).toEqual(["dev_kfd"]);
    expect(
      doctorSeverity(report([{ name: "user_groups", status: "warn", detail: "check" }], false)),
    ).toBe("fail");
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
