import { afterEach, describe, expect, test } from "bun:test";
import type { DoctorReport, Slot } from "../api";
import { click, mount, settle } from "../test/mount";
import { DiagnosticsButton } from "./DiagnosticsButton";

const SLOT: Slot = {
  id: "slot-1",
  recipe_id: "llama",
  engine: "llama-cpp",
  state: "running",
  pinned: false,
  estimated_ram_bytes: 1,
  last_used_at_unix_ms: 0,
};
const DOCTOR: DoctorReport = { ok: true, amd_card: "card1", checks: [] };

describe("DiagnosticsButton", () => {
  const url = globalThis.URL as unknown as {
    createObjectURL: (b: Blob) => string;
    revokeObjectURL: (u: string) => void;
  };
  const originalCreate = url.createObjectURL;
  const originalRevoke = url.revokeObjectURL;
  const originalAnchorClick = window.HTMLAnchorElement.prototype.click;

  afterEach(() => {
    url.createObjectURL = originalCreate;
    url.revokeObjectURL = originalRevoke;
    window.HTMLAnchorElement.prototype.click = originalAnchorClick;
  });

  test("note is visible before download; click downloads the 4-section bundle", async () => {
    let captured: Blob | null = null;
    url.createObjectURL = (blob: Blob) => {
      captured = blob;
      return "blob:stub";
    };
    url.revokeObjectURL = () => {};
    window.HTMLAnchorElement.prototype.click = () => {};
    const view = mount(
      <DiagnosticsButton
        doctor={DOCTOR}
        slots={[SLOT]}
        getLines={async () => ({ slotId: "slot-1", lines: ["boot ok"] })}
      />,
    );
    try {
      await settle();
      expect(view.container.textContent).toContain("May contain paths — review before sharing.");
      const button = view.container.querySelector("button") as HTMLElement;
      click(button);
      await settle();
      expect(captured).not.toBeNull();
      const parsed = JSON.parse(await (captured as unknown as Blob).text()) as Record<
        string,
        unknown
      >;
      expect(Object.keys(parsed).sort()).toEqual(["doctor", "logs", "slots", "tombstones"]);
      expect(parsed.tombstones).toEqual([]);
    } finally {
      view.unmount();
    }
  });
});
