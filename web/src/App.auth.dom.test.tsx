import { beforeEach, describe, expect, test } from "bun:test";
import { App } from "./App";
import { authStatus, doctorCheck, doctorReport, jsonResponse } from "./test/fixtures";
import {
  expectCleanAuthenticateGate,
  isolateTestStorageAndFetch,
  withClient,
} from "./test/helpers";
import { mount, settle } from "./test/mount";

const DOCTOR = doctorReport("card0", [
  doctorCheck("AMD card", "amd_gpu_card", "found AMD card card0 (vendor 0x1002, gfx1151)", {
    evidence: ["gfx target = gfx1151"],
  }),
]);

function requestPath(input: unknown): string {
  return new URL(String(input), "http://localhost").pathname;
}

async function mountApp() {
  const view = mount(withClient(<App />));
  await settle();
  return view;
}

describe("App auth gate DOM behavior (#254)", () => {
  isolateTestStorageAndFetch();

  beforeEach(() => {
    window.location.hash = "";
  });

  test("first LAN load with no token shows a clean gate and never queries doctor", async () => {
    const requests: string[] = [];
    globalThis.fetch = (async (input: unknown) => {
      const path = requestPath(input);
      requests.push(path);
      if (path === "/api/v1/auth/status") {
        return jsonResponse(authStatus());
      }
      if (path === "/api/v1/doctor") {
        return jsonResponse(
          { error: { message: "token required", type: "auth", code: "unauthorized" } },
          401,
        );
      }
      return jsonResponse([], 200);
    }) as unknown as typeof fetch;

    const view = await mountApp();
    try {
      expectCleanAuthenticateGate(view.container);
      expect(requests).not.toContain("/api/v1/doctor");
      expect(requests.filter((path) => path !== "/api/v1/auth/status")).toEqual([]);
    } finally {
      view.unmount();
    }
  });

  test("an inference-scoped API key status cannot unlock the management shell", async () => {
    const requests: string[] = [];
    globalThis.fetch = (async (input: unknown) => {
      const path = requestPath(input);
      requests.push(path);
      if (path === "/api/v1/auth/status") {
        return jsonResponse(authStatus({ presented_tier: "api_key" }));
      }
      return jsonResponse(
        {
          error: {
            message: "credential scope does not admit this route class",
            type: "auth",
            code: "forbidden",
          },
        },
        403,
      );
    }) as unknown as typeof fetch;

    const view = await mountApp();
    try {
      expect(view.container.textContent).toContain("Authenticate");
      expect(view.container.textContent).toContain("inference-scoped API key");
      expect(view.container.textContent).not.toContain("Dashboard");
      expect(requests).not.toContain("/api/v1/doctor");
    } finally {
      view.unmount();
    }
  });

  test("a live 401 after auth status opens the single expired-token gate", async () => {
    globalThis.fetch = (async (input: unknown) => {
      const path = requestPath(input);
      if (path === "/api/v1/auth/status") {
        return jsonResponse(authStatus({ presented_tier: "ui_token" }));
      }
      if (path === "/api/v1/doctor") {
        return jsonResponse(DOCTOR);
      }
      if (path.startsWith("/api/v1/")) {
        return jsonResponse(
          { error: { message: "token expired", type: "auth", code: "unauthorized" } },
          401,
        );
      }
      return jsonResponse([], 200);
    }) as unknown as typeof fetch;

    const view = await mountApp();
    try {
      expect(view.container.textContent).toContain("Authenticate");
      expect(view.container.textContent).toContain("rejected or expired");
    } finally {
      view.unmount();
    }
  });
});
