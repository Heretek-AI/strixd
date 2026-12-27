import { beforeEach, describe, expect, test } from "bun:test";
import { clearToken, hasStoredToken, isValidToken, saveToken, storedToken } from "./token";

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

beforeEach(() => {
  const globalStore = globalThis as unknown as Record<string, unknown>;
  globalStore.localStorage = memoryStorage();
  globalStore.sessionStorage = memoryStorage();
  clearToken();
});

describe("token storage (PB-01)", () => {
  test("default save uses localStorage; sessionOnly uses sessionStorage", () => {
    expect(saveToken("persisted-token")).toBe(true);
    expect(localStorage.getItem("strixd-token")).toBe("v1:persisted-token");
    expect(sessionStorage.getItem("strixd-token")).toBeNull();
    expect(storedToken()).toBe("persisted-token");

    expect(saveToken("session-token", { sessionOnly: true })).toBe(true);
    expect(sessionStorage.getItem("strixd-token")).toBe("v1:session-token");
    expect(localStorage.getItem("strixd-token")).toBeNull();
    expect(storedToken()).toBe("session-token");
    expect(hasStoredToken()).toBe(true);

    expect(saveToken("legacy:token_1.a/b+c=d")).toBe(true);
    expect(localStorage.getItem("strixd-token")).toBe("v1:legacy%3Atoken_1.a%2Fb%2Bc%3Dd");
    expect(storedToken()).toBe("legacy:token_1.a/b+c=d");
    expect(saveToken("bad<token>")).toBe(false);
  });

  test("clearToken clears both storages and invalid tokens are rejected", () => {
    expect(saveToken("has space")).toBe(false);
    expect(saveToken("valid-token")).toBe(true);
    expect(isValidToken("valid-token")).toBe(true);
    clearToken();
    expect(localStorage.getItem("strixd-token")).toBeNull();
    expect(sessionStorage.getItem("strixd-token")).toBeNull();
    expect(storedToken()).toBeNull();
    expect(hasStoredToken()).toBe(false);
  });
});
