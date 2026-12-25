import { describe, expect, test } from "bun:test";
import type { DoctorReport, Slot, SlotTombstone } from "../api";
import { buildDiagnosticsBundle, redactBundleLine } from "./diagnostics";

const DOCTOR: DoctorReport = { ok: true, amd_card: "card1", checks: [] };
const SLOT: Slot = {
  id: "slot-1",
  recipe_id: "llama",
  engine: "llama-cpp",
  state: "running",
  pinned: false,
  estimated_ram_bytes: 1,
  last_used_at_unix_ms: 0,
};

const TOMBSTONE: SlotTombstone = {
  slot_id: "slot-dead",
  recipe_id: "llama",
  last_error: "child exited: exit status: 1",
  died_at_ms: 1_700_000_500_000,
  flap_count: 2,
};

describe("buildDiagnosticsBundle", () => {
  test("contains exactly the doctor, slots, tombstones, and logs sections", () => {
    const bundle = buildDiagnosticsBundle({
      doctor: DOCTOR,
      slots: [SLOT],
      tombstones: [TOMBSTONE],
      logsSlotId: "slot-1",
      logsLines: ["boot ok"],
    });
    expect(Object.keys(bundle).sort()).toEqual(["doctor", "logs", "slots", "tombstones"]);
    expect(bundle.doctor).toBe(DOCTOR);
    expect(bundle.slots).toEqual([SLOT]);
    expect(bundle.tombstones).toEqual([TOMBSTONE]);
    expect(bundle.logs).toEqual({ slot_id: "slot-1", lines: ["boot ok"] });
  });

  test("tombstones default to an empty section when omitted (S-77)", () => {
    const bundle = buildDiagnosticsBundle({
      doctor: null,
      slots: [],
      logsSlotId: "",
      logsLines: [],
    });
    expect(bundle.tombstones).toEqual([]);
  });

  test("fixture secret shapes are absent after redaction", () => {
    const secret = "s3cr3t-value-123";
    const bundle = buildDiagnosticsBundle({
      doctor: null,
      slots: [],
      logsSlotId: "slot-1",
      logsLines: [
        `Authorization: Bearer ${secret}`,
        `api_key=${secret} loaded`,
        `jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.${secret}`,
      ],
    });
    const text = JSON.stringify(bundle);
    expect(text).not.toContain(secret);
    expect(text).toContain("Bearer ***REDACTED***");
  });
});

describe("redactBundleLine", () => {
  test("leaves ordinary lines untouched", () => {
    expect(redactBundleLine("engine started on gfx1151")).toBe("engine started on gfx1151");
  });
});
