import { afterEach, beforeEach, expect } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactElement } from "react";
import { act } from "react";
import { clearToken } from "../lib/token";
import { installMemoryStorage } from "./fixtures";

export function isolateTestStorageAndFetch(): void {
  const originalFetch = globalThis.fetch;
  beforeEach(() => {
    installMemoryStorage();
  });
  afterEach(() => {
    globalThis.fetch = originalFetch;
    clearToken();
  });
}

export function withClient(element: ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

export function fieldByLabel(
  container: HTMLElement,
  label: string,
): HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement {
  const aria = container.querySelector(`[aria-label="${label}"]`);
  if (aria !== null) {
    return aria as HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement;
  }
  const labels = [...container.querySelectorAll("label")];
  const wrap = labels.find((candidate) => candidate.textContent?.includes(label));
  const control = wrap?.querySelector("input, textarea, select") as
    | HTMLInputElement
    | HTMLTextAreaElement
    | HTMLSelectElement
    | undefined;
  if (control === undefined) {
    throw new Error(`field not found: ${label}`);
  }
  return control;
}

export function setControlValue(
  control: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement,
  value: string,
): void {
  const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(control), "value")?.set;
  act(() => {
    setter?.call(control, value);
    control.dispatchEvent(new Event("input", { bubbles: true }));
    control.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

export async function submitFormElement(form: HTMLFormElement): Promise<void> {
  await act(async () => {
    form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  });
}

export function expectCleanAuthenticateGate(container: HTMLElement): void {
  expect(container.textContent).toContain("Authenticate");
  expect(container.textContent).not.toContain("rejected or expired");
  expect(container.querySelector('[role="alert"]')).toBeNull();
}

export function stubObjectUrl(createValue = "blob:stub"): () => void {
  const urlApi = globalThis.URL as unknown as {
    createObjectURL: (blob: Blob) => string;
    revokeObjectURL: (url: string) => void;
  };
  const originalCreate = urlApi.createObjectURL;
  const originalRevoke = urlApi.revokeObjectURL;
  const originalAnchorClick = window.HTMLAnchorElement.prototype.click;
  urlApi.createObjectURL = () => createValue;
  urlApi.revokeObjectURL = () => {};
  window.HTMLAnchorElement.prototype.click = () => {};
  return () => {
    urlApi.createObjectURL = originalCreate;
    urlApi.revokeObjectURL = originalRevoke;
    window.HTMLAnchorElement.prototype.click = originalAnchorClick;
  };
}
