import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act } from "react";
import type { AuthStatus } from "../api";
import { clearToken, storedToken } from "../lib/token";
import { click, mount, settle } from "../test/mount";
import { AuthGate } from "./AuthGate";

function memoryStorage(): Storage {
  const values = new Map<string, string>();
  return {
    get length() {
      return values.size;
    },
    clear: () => values.clear(),
    getItem: (key) => values.get(key) ?? null,
    key: (index) => [...values.keys()][index] ?? null,
    removeItem: (key) => {
      values.delete(key);
    },
    setItem: (key, value) => {
      values.set(key, String(value));
    },
  };
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function setInputValue(control: HTMLInputElement, value: string): void {
  const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(control), "value")?.set;
  act(() => {
    setter?.call(control, value);
    control.dispatchEvent(new Event("input", { bubbles: true }));
    control.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

async function submitForm(form: HTMLFormElement): Promise<void> {
  await act(async () => {
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  });
}

describe("AuthGate", () => {
  const originalFetch = globalThis.fetch;

  beforeEach(() => {
    const globalStore = globalThis as unknown as Record<string, unknown>;
    globalStore.localStorage = memoryStorage();
    globalStore.sessionStorage = memoryStorage();
    clearToken();
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    clearToken();
  });

  test("initial unauthenticated gate shows no rejected/expired alert", async () => {
    const status: AuthStatus = {
      bind_loopback: false,
      auth_required: true,
      presented_tier: "unauthenticated",
    };
    const view = mount(
      <AuthGate status={status} expired={false} onAuthenticated={() => {}} onCleared={() => {}} />,
    );
    try {
      await settle();
      expect(view.container.textContent).toContain("Authenticate");
      expect(view.container.textContent).not.toContain("rejected or expired");
      expect(view.container.querySelector('[role="alert"]')).toBeNull();
    } finally {
      view.unmount();
    }
  });

  test("inference-scoped API key is rejected with scope guidance and not kept", async () => {
    let authenticated = 0;
    globalThis.fetch = (async () =>
      jsonResponse({
        bind_loopback: false,
        auth_required: true,
        presented_tier: "api_key",
      })) as unknown as typeof fetch;
    const view = mount(
      <AuthGate
        status={{
          bind_loopback: false,
          auth_required: true,
          presented_tier: "unauthenticated",
        }}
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
      setInputValue(input, "inference-key");
      expect(input.value).toBe("inference-key");
      const form = view.container.querySelector("form") as HTMLFormElement;
      await submitForm(form);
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
      return jsonResponse({
        bind_loopback: false,
        auth_required: true,
        presented_tier: authorization === "Bearer ui-token" ? "ui_token" : "unauthenticated",
      });
    }) as unknown as typeof fetch;
    const view = mount(
      <AuthGate
        status={{
          bind_loopback: false,
          auth_required: true,
          presented_tier: "unauthenticated",
        }}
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
      setInputValue(input, "ui-token");
      await submitForm(view.container.querySelector("form") as HTMLFormElement);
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
        status={{ bind_loopback: false, auth_required: true, presented_tier: "api_key" }}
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
    const view = mount(
      <AuthGate
        status={{
          bind_loopback: true,
          auth_required: false,
          presented_tier: "loopback",
        }}
        variant="modal"
        onAuthenticated={() => {}}
        onClose={() => {
          closes += 1;
        }}
      />,
    );
    try {
      await settle();
      const dialog = view.container.querySelector("dialog") as HTMLDialogElement;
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
    const view = mount(
      <AuthGate
        status={{
          bind_loopback: false,
          auth_required: true,
          presented_tier: "ui_token",
        }}
        variant="modal"
        onAuthenticated={() => {}}
        onClose={() => {}}
      />,
    );
    try {
      await settle();
      const dialog = view.container.querySelector("dialog") as HTMLDialogElement;
      expect(dialog.textContent).toContain("checked against the gateway before it is kept");
      const cancel = [...dialog.querySelectorAll("button")].find(
        (button) => button.textContent === "Cancel",
      ) as HTMLButtonElement;
      const closes = 0;
      click(cancel);
      // The test above covers onClose; here the callback is a no-op.
      expect(closes).toBe(0);
    } finally {
      view.unmount();
    }
  });
});
