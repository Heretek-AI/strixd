import { describe, expect, test } from "bun:test";
import { act } from "react";
import type { AuthStatus } from "../api";
import { storedToken } from "../lib/token";
import { authStatus, jsonResponse } from "../test/fixtures";
import {
  expectCleanAuthenticateGate,
  isolateTestStorageAndFetch,
  setControlValue,
  submitFormElement,
} from "../test/helpers";
import { click, mount, settle } from "../test/mount";
import { AuthGate } from "./AuthGate";

async function openAuthModal(options: { status: AuthStatus; onClose?: () => void }) {
  const view = mount(
    <AuthGate
      status={options.status}
      variant="modal"
      onAuthenticated={() => {}}
      onClose={options.onClose ?? (() => {})}
    />,
  );
  await settle();
  const dialog = view.container.querySelector("dialog") as HTMLDialogElement;
  return { view, dialog };
}

describe("AuthGate", () => {
  isolateTestStorageAndFetch();

  test("initial unauthenticated gate shows no rejected/expired alert", async () => {
    const view = mount(
      <AuthGate
        status={authStatus()}
        expired={false}
        onAuthenticated={() => {}}
        onCleared={() => {}}
      />,
    );
    try {
      await settle();
      expectCleanAuthenticateGate(view.container);
    } finally {
      view.unmount();
    }
  });

  test("inference-scoped API key is rejected with scope guidance and not kept", async () => {
    let authenticated = 0;
    globalThis.fetch = (async () =>
      jsonResponse(authStatus({ presented_tier: "api_key" }))) as unknown as typeof fetch;
    const view = mount(
      <AuthGate
        status={authStatus()}
        onAuthenticated={() => {
          authenticated += 1;
        }}
        onCleared={() => {}}
      />,
    );
    try {
      await settle();
      const input = view.container.querySelector(
        'input[aria-label="Bearer token"]',
      ) as HTMLInputElement;
      setControlValue(input, "inference-key");
      expect(input.value).toBe("inference-key");
      const form = view.container.querySelector("form") as HTMLFormElement;
      await submitFormElement(form);
      await settle();
      expect(authenticated).toBe(0);
      expect(view.container.textContent).toContain("Authenticate");
      expect(view.container.querySelector('[role="alert"]')?.textContent).toContain(
        "inference-scoped API key",
      );
      expect(storedToken()).toBeNull();
    } finally {
      view.unmount();
    }
  });

  test("valid UI token is verified before onAuthenticated runs", async () => {
    let authenticated = 0;
    const headers: string[] = [];
    globalThis.fetch = (async (_input: unknown, init?: RequestInit) => {
      const authorization = new Headers(init?.headers).get("authorization") ?? "";
      headers.push(authorization);
      return jsonResponse(
        authStatus({
          presented_tier: authorization === "Bearer ui-token" ? "ui_token" : "unauthenticated",
        }),
      );
    }) as unknown as typeof fetch;
    const view = mount(
      <AuthGate
        status={authStatus()}
        onAuthenticated={() => {
          authenticated += 1;
        }}
        onCleared={() => {}}
      />,
    );
    try {
      await settle();
      const input = view.container.querySelector(
        'input[aria-label="Bearer token"]',
      ) as HTMLInputElement;
      setControlValue(input, "ui-token");
      await submitFormElement(view.container.querySelector("form") as HTMLFormElement);
      await settle();
      expect(headers).toEqual(["Bearer ui-token"]);
      expect(authenticated).toBe(1);
      expect(storedToken()).toBe("ui-token");
    } finally {
      view.unmount();
    }
  });

  test("stored inference key status renders scope guidance on the gate", async () => {
    const view = mount(
      <AuthGate
        status={authStatus({ presented_tier: "api_key" })}
        onAuthenticated={() => {}}
        onCleared={() => {}}
      />,
    );
    try {
      await settle();
      expect(view.container.querySelector('[role="alert"]')?.textContent).toContain(
        "inference-scoped API key",
      );
    } finally {
      view.unmount();
    }
  });

  test("modal uses aria-modal dialog, Escape cancels, and loopback copy is honest", async () => {
    let closes = 0;
    const { view, dialog } = await openAuthModal({
      status: authStatus({
        bind_loopback: true,
        auth_required: false,
        presented_tier: "loopback",
      }),
      onClose: () => {
        closes += 1;
      },
    });
    try {
      expect(dialog).not.toBeNull();
      expect(dialog.open).toBe(true);
      expect(dialog.getAttribute("aria-modal")).toBe("true");
      expect(dialog.textContent).toContain("does not verify tokens");
      expect(dialog.textContent).not.toContain("checked against the gateway");
      act(() => {
        dialog.dispatchEvent(new window.Event("cancel", { bubbles: true, cancelable: true }));
      });
      await settle();
      expect(closes).toBe(1);
    } finally {
      view.unmount();
    }
  });

  test("modal copy on non-loopback says the token is checked before it is kept", async () => {
    const { view, dialog } = await openAuthModal({
      status: authStatus({ presented_tier: "ui_token" }),
    });
    try {
      expect(dialog.textContent).toContain("checked against the gateway before it is kept");
      const cancel = [...dialog.querySelectorAll("button")].find(
        (button) => button.textContent === "Cancel",
      ) as HTMLButtonElement;
      click(cancel);
    } finally {
      view.unmount();
    }
  });
});
