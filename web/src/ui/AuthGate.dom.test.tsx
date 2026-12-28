import { describe, expect, test } from "bun:test";
import { act } from "react";
import type { AuthStatus } from "../api";
import { subscribeTokenChange } from "../lib/authEvents";
import { saveToken, storedToken } from "../lib/token";
import { authStatus, jsonResponse } from "../test/fixtures";
import {
  expectCleanAuthenticateGate,
  isolateTestStorageAndFetch,
  setControlValue,
  submitFormElement,
} from "../test/helpers";
import { click, mount, settle } from "../test/mount";
import { AuthGate } from "./AuthGate";

async function openAuthModal(options: {
  status: AuthStatus;
  onClose?: () => void;
  onAuthenticated?: () => void;
  verifyTimeoutMs?: number;
}) {
  const view = mount(
    <AuthGate
      status={options.status}
      variant="modal"
      onAuthenticated={options.onAuthenticated ?? (() => {})}
      onClose={options.onClose ?? (() => {})}
      verifyTimeoutMs={options.verifyTimeoutMs}
    />,
  );
  await settle();
  const dialog = view.container.querySelector("dialog") as HTMLDialogElement;
  return { view, dialog };
}

async function submitToken(container: HTMLElement, token: string): Promise<void> {
  const input = container.querySelector('input[aria-label="Bearer token"]') as HTMLInputElement;
  setControlValue(input, token);
  const form = container.querySelector("form") as HTMLFormElement;
  await submitFormElement(form);
}

function buttonByText(container: HTMLElement, text: string): HTMLButtonElement {
  const button = [...container.querySelectorAll("button")].find(
    (candidate) => candidate.textContent?.trim() === text,
  ) as HTMLButtonElement | undefined;
  if (button === undefined) {
    throw new Error(`button not found: ${text}`);
  }
  return button;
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
      await submitToken(view.container, "inference-key");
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
      await submitToken(view.container, "ui-token");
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
      click(buttonByText(dialog, "Cancel"));
    } finally {
      view.unmount();
    }
  });

  test("rejected candidate verifies request-locally and leaves session-only token untouched", async () => {
    saveToken("session-ui-token", { sessionOnly: true });
    let tokenChanges = 0;
    const unsubscribe = subscribeTokenChange(() => {
      tokenChanges += 1;
    });
    const headers: string[] = [];
    globalThis.fetch = (async (_input: unknown, init?: RequestInit) => {
      headers.push(new Headers(init?.headers).get("authorization") ?? "");
      return jsonResponse(authStatus({ presented_tier: "api_key" }));
    }) as unknown as typeof fetch;
    const { view } = await openAuthModal({
      status: authStatus({ presented_tier: "ui_token" }),
    });
    try {
      await submitToken(view.container, "inference-key");
      await settle();
      expect(headers).toEqual(["Bearer inference-key"]);
      expect(tokenChanges).toBe(0);
      expect(sessionStorage.getItem("strixd-token")).toBe("v1:session-ui-token");
      expect(localStorage.getItem("strixd-token")).toBeNull();
      expect(storedToken()).toBe("session-ui-token");
      expect(view.container.querySelector('[role="alert"]')?.textContent).toContain(
        "inference-scoped API key",
      );
    } finally {
      unsubscribe();
      view.unmount();
    }
  });

  test("modal Cancel and Escape abort pending verification without admission", async () => {
    let closes = 0;
    let authenticated = 0;
    saveToken("session-ui-token", { sessionOnly: true });
    globalThis.fetch = ((_input: unknown, init?: RequestInit) =>
      new Promise<Response>((resolve) => {
        init?.signal?.addEventListener("abort", () => {
          resolve(jsonResponse(authStatus({ presented_tier: "ui_token" })));
        });
      })) as unknown as typeof fetch;
    const { view, dialog } = await openAuthModal({
      status: authStatus({ presented_tier: "ui_token" }),
      onClose: () => {
        closes += 1;
      },
      onAuthenticated: () => {
        authenticated += 1;
      },
    });
    try {
      await submitToken(view.container, "candidate");
      await settle();
      expect(buttonByText(view.container, "Cancel").disabled).toBe(false);
      click(buttonByText(view.container, "Cancel"));
      await settle();
      expect(closes).toBe(1);
      expect(sessionStorage.getItem("strixd-token")).toBe("v1:session-ui-token");
      expect(localStorage.getItem("strixd-token")).toBeNull();
      expect(storedToken()).toBe("session-ui-token");

      await submitToken(view.container, "candidate");
      await settle();
      act(() => {
        dialog.dispatchEvent(new window.Event("cancel", { bubbles: true, cancelable: true }));
      });
      await settle();
      expect(closes).toBe(2);
      expect(authenticated).toBe(0);
      expect(storedToken()).toBe("session-ui-token");
    } finally {
      view.unmount();
    }
  });

  test("pending verification times out and clears busy without storing the candidate", async () => {
    globalThis.fetch = ((_input: unknown, init?: RequestInit) =>
      new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => reject(new Error("aborted")));
      })) as unknown as typeof fetch;
    const view = mount(
      <AuthGate
        status={authStatus()}
        verifyTimeoutMs={1}
        onAuthenticated={() => {}}
        onCleared={() => {}}
      />,
    );
    try {
      await settle();
      await submitToken(view.container, "candidate");
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 15));
      });
      await settle();
      expect(view.container.querySelector('[role="alert"]')?.textContent).toContain("timed out");
      expect(storedToken()).toBeNull();
      const submit = view.container.querySelector('button[type="submit"]') as HTMLButtonElement;
      expect(submit.textContent).toBe("Sign in");
      expect(submit.disabled).toBe(false);
    } finally {
      view.unmount();
    }
  });
});
