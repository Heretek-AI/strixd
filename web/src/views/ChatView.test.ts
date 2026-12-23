import { describe, expect, test } from "bun:test";
import type { ChatRecord, PromptRecord } from "../api";
import {
  chatSendGuard,
  pickSystemPromptRecord,
  promptOptionsWithHandoff,
  routeChatSelectionDecision,
} from "./ChatView";

// S-22 review-round regressions (PR #116): the route-selection
// decision must not finalize an id from a cached list that merely
// omits it while a refresh is in flight, Send must stay held
// while route selection is unresolved, and the send's system
// prompt must come from the fetched handoff record rather than
// the independently loaded prompts list.

function chat(id: string): ChatRecord {
  return {
    id,
    title: `Chat ${id}`,
    route_alias: "smoke-route",
    recipe_id: null,
    created_at: 1,
    updated_at: 2,
  };
}

function prompt(id: string, body: string): PromptRecord {
  return { id, title: `Prompt ${id}`, body, system_prompt: null, created_at: 1, updated_at: 2 };
}

describe("routeChatSelectionDecision", () => {
  const chats = [chat("chat-a")];

  test("no route id, or an already-applied id, is none", () => {
    expect(
      routeChatSelectionDecision({
        appliedId: null,
        chats,
        chatsLoaded: true,
        chatsSettled: true,
      }),
    ).toBe("none");
    expect(
      routeChatSelectionDecision({
        routeChatId: "",
        appliedId: null,
        chats,
        chatsLoaded: true,
        chatsSettled: true,
      }),
    ).toBe("none");
    expect(
      routeChatSelectionDecision({
        routeChatId: "chat-b",
        appliedId: "chat-b",
        chats,
        chatsLoaded: true,
        chatsSettled: true,
      }),
    ).toBe("none");
  });

  test("unloaded list waits", () => {
    expect(
      routeChatSelectionDecision({
        routeChatId: "chat-b",
        appliedId: null,
        chats: [],
        chatsLoaded: false,
        chatsSettled: false,
      }),
    ).toBe("wait");
  });

  test("cached list omitting the id waits while a refresh is in flight", () => {
    // Regression: marking the id applied here stranded the view
    // on chat-a when the refresh later returned chat-b.
    expect(
      routeChatSelectionDecision({
        routeChatId: "chat-b",
        appliedId: null,
        chats,
        chatsLoaded: true,
        chatsSettled: false,
      }),
    ).toBe("wait");
  });

  test("present id selects from cached or settled lists alike", () => {
    const withB = [chat("chat-a"), chat("chat-b")];
    for (const chatsSettled of [false, true]) {
      expect(
        routeChatSelectionDecision({
          routeChatId: "chat-b",
          appliedId: null,
          chats: withB,
          chatsLoaded: true,
          chatsSettled,
        }),
      ).toBe("select");
    }
  });

  test("settled list without the id is terminal (unknown-id fallback)", () => {
    expect(
      routeChatSelectionDecision({
        routeChatId: "chat-b",
        appliedId: null,
        chats,
        chatsLoaded: true,
        chatsSettled: true,
      }),
    ).toBe("terminal");
  });
});

describe("chatSendGuard", () => {
  const ready = {
    historyReady: true,
    promptApplyPending: false,
    routeChatPending: false,
    routeAlias: "smoke-route",
  };

  test("unresolved route-chat selection blocks even when history looks ready", () => {
    // Regression: cold #/chat/<id> with a slow list left
    // selectedChatId empty, which chatHistoryReady treats as
    // ready, so Send created the wrong chat.
    expect(chatSendGuard({ ...ready, routeChatPending: true })).toContain("link");
  });

  test("history, prompt-apply, and empty-Route guards still fire", () => {
    expect(chatSendGuard({ ...ready, historyReady: false })).toContain("history");
    expect(chatSendGuard({ ...ready, promptApplyPending: true })).toContain("Prompt");
    expect(chatSendGuard({ ...ready, routeAlias: "  " })).toContain("Route");
  });

  test("all clear allows the send", () => {
    expect(chatSendGuard(ready)).toBeNull();
  });
});

describe("pickSystemPromptRecord", () => {
  const handoff = prompt("prompt-a", "Fetched handoff body.");
  const staleList = [prompt("prompt-a", "Stale list body."), prompt("prompt-b", "List B body.")];

  test("fetched handoff record wins over the prompts list", () => {
    // Regression: a cold handoff with a slow/failed/stale list
    // dropped the system message or sent older list content.
    expect(
      pickSystemPromptRecord({
        selectedPromptId: "prompt-a",
        handoffPrompt: handoff,
        prompts: staleList,
      }),
    ).toBe(handoff);
    expect(
      pickSystemPromptRecord({
        selectedPromptId: "prompt-a",
        handoffPrompt: handoff,
        prompts: [],
      }),
    ).toBe(handoff);
  });

  test("manual selection falls back to the list; no match is null", () => {
    expect(
      pickSystemPromptRecord({
        selectedPromptId: "prompt-b",
        handoffPrompt: handoff,
        prompts: staleList,
      }),
    ).toBe(staleList[1]);
    expect(
      pickSystemPromptRecord({
        selectedPromptId: "prompt-missing",
        handoffPrompt: handoff,
        prompts: staleList,
      }),
    ).toBeNull();
    expect(
      pickSystemPromptRecord({ selectedPromptId: "", handoffPrompt: handoff, prompts: staleList }),
    ).toBeNull();
  });
});

describe("promptOptionsWithHandoff", () => {
  const handoff = prompt("prompt-a", "Fetched handoff body.");
  const list = [prompt("prompt-b", "List B body.")];

  test("handoff absent from the list is appended so the selector can show it", () => {
    expect(promptOptionsWithHandoff(list, handoff)).toEqual([...list, handoff]);
    expect(promptOptionsWithHandoff([], handoff)).toEqual([handoff]);
  });

  test("present handoff or none returns the list unchanged", () => {
    const withA = [handoff, ...list];
    expect(promptOptionsWithHandoff(withA, handoff)).toBe(withA);
    expect(promptOptionsWithHandoff(list, null)).toBe(list);
  });
});
