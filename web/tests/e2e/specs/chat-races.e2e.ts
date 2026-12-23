import type { Page, Route } from "@playwright/test";
import type { MockApiHandle } from "../fixtures/mockApi";
import { expect, test } from "../fixtures/test";

// Round-2 races (CodeRabbit re-review of the round-1 fix):
// same-view navigation superseding a New chat creation, a
// created chat adopted while the chats list has failed, the
// applied route id going stale across `#/chat`, send errors
// leaking across chats, and the handoff prompt missing from
// the selector options while the list is held.

function twoChatRecords(): Array<Record<string, unknown>> {
  return [chatRecord("chat-smoke-1", "Smoke chat"), chatRecord("chat-second", "Second chat")];
}

async function fulfillTwoChats(page: Page): Promise<void> {
  await page.route("**/api/v1/chats", async (route) => {
    if (route.request().method() === "GET") {
      await fulfillJson(route, twoChatRecords());
      return;
    }
    await route.fallback();
  });
}

/// GET answers `chatsResponse`; POST creations are held for release.
async function holdChatCreates(
  page: Page,
  heldCreates: Route[],
  chatsResponse: unknown,
): Promise<void> {
  await page.route("**/api/v1/chats", async (route) => {
    const method = route.request().method();
    if (method === "GET") {
      await fulfillJson(route, chatsResponse);
      return;
    }
    if (method === "POST") {
      heldCreates.push(route);
      return;
    }
    await route.fallback();
  });
}

/// Chats list fails with a registered 500; creations are held
/// when `heldCreates` is given, otherwise fall through to the mock.
async function routeFailedChatsList(
  page: Page,
  mockApi: MockApiHandle,
  heldCreates: Route[] | null,
): Promise<void> {
  mockApi.injectedFailurePatterns.push("**/api/v1/chats");
  await page.route("**/api/v1/chats", async (route) => {
    const method = route.request().method();
    if (method === "GET") {
      await route.fulfill({
        status: 500,
        contentType: "application/json",
        body: JSON.stringify({
          error: { message: "chats list unavailable", type: "smoke_mock", code: "smoke_injected" },
        }),
      });
      return;
    }
    if (method === "POST" && heldCreates !== null) {
      heldCreates.push(route);
      return;
    }
    await route.fallback();
  });
}

/// First completions POST is held; the client's pre-content
/// fallback (stream:false) answers immediately with an empty completion.
async function holdCompletionsErrorThenEmptyFallback(page: Page): Promise<Route[]> {
  const held: Route[] = [];
  let seen = 0;
  await page.route("**/v1/chat/completions", async (route) => {
    seen += 1;
    if (seen === 1) {
      held.push(route);
      return;
    }
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ choices: [{ message: { content: "" } }] }),
    });
  });
  return held;
}

/// Reject the held creation with a registered 500 envelope.
async function rejectHeldCreation(heldCreates: Route[]): Promise<void> {
  await expect.poll(() => heldCreates.length).toBeGreaterThan(0);
  const held = heldCreates.shift();
  if (held === undefined) {
    throw new Error("held creation vanished before release");
  }
  await held.fulfill({
    status: 500,
    contentType: "application/json",
    body: JSON.stringify({
      error: { message: "creation exploded", type: "smoke_mock", code: "smoke_injected" },
    }),
  });
}

/// Hash-switch to the second chat and wait until it is selected.
async function switchToSecondChat(page: Page): Promise<void> {
  await page.evaluate(() => {
    window.location.hash = "#/chat/chat-second";
  });
  await expect(page.getByRole("button", { name: /Second chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );
}

/// Navigate to an unresolved route chat carrying a held prompt
/// param; the disabled New chat button proves the new props
/// rendered, and the double-rAF settles passive effects.
async function navigateToSecondWithHeldPrompt(page: Page): Promise<void> {
  await page.evaluate(() => {
    window.location.hash = "#/chat/chat-second?prompt=prompt-smoke-1";
  });
  await expect(page.getByRole("button", { name: "New chat", exact: true })).toBeDisabled();
  await page.evaluate(
    () =>
      new Promise<void>((resolve) => {
        requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
      }),
  );
}

/// Navigate away to Logs (unmounting ChatView) and wait for it.
async function navigateToLogs(page: Page): Promise<void> {
  await page.getByRole("link", { name: "Logs", exact: true }).filter({ visible: true }).click();
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
}

/// Release a held creation started before navigating to Logs and
/// assert the shell stayed on Logs.
async function releaseCreatedChatOnLogs(
  page: Page,
  heldCreates: Route[],
  created: Record<string, unknown>,
): Promise<void> {
  await releaseHeld(heldCreates, created);
  await page.waitForLoadState("networkidle");
  await expect(page).toHaveURL(/#\/logs$/);
  await expect(page.getByRole("heading", { name: "Logs", exact: true })).toBeVisible();
}

// S-22 review-round regressions (PR #116): deterministic
// deferred-route races for ChatView — route selection, prompt
// handoff, generation invalidation, and unmount ownership. Each
// test holds a gateway response at the network layer (recorded
// in `held`, released explicitly by the test) instead of relying
// on timing sleeps; last-registered handlers win over the
// fixture mock (see fixtures/mockApi.ts failRoute).

const FIXED_TS = 1_767_225_600_000;

function chatRecord(id: string, title: string): Record<string, unknown> {
  return {
    id,
    title,
    route_alias: "smoke-route",
    recipe_id: null,
    created_at: FIXED_TS,
    updated_at: FIXED_TS,
  };
}

function promptRecord(id: string, body: string): Record<string, unknown> {
  return {
    id,
    title: `Prompt ${id}`,
    body,
    system_prompt: null,
    created_at: FIXED_TS,
    updated_at: FIXED_TS,
  };
}

function sseBody(text: string): string {
  const frame = `data: ${JSON.stringify({ choices: [{ delta: { content: text } }] })}\n\n`;
  return `${frame}data: [DONE]\n\n`;
}

/// Records every request matching `method` on `pattern` without
/// fulfilling it; other methods fall through to the fixture mock.
async function holdMatching(
  page: Page,
  pattern: string,
  held: Route[],
  method: string,
): Promise<void> {
  await page.route(pattern, async (route) => {
    if (route.request().method() === method) {
      held.push(route);
      return;
    }
    await route.fallback();
  });
}

async function releaseHeld(
  held: Route[],
  body: unknown,
  contentType = "application/json",
): Promise<void> {
  await expect.poll(() => held.length).toBeGreaterThan(0);
  const route = held.shift();
  if (route === undefined) {
    throw new Error("held route vanished before release");
  }
  await route.fulfill({
    status: 200,
    contentType,
    body: typeof body === "string" ? body : JSON.stringify(body),
  });
}

async function fulfillJson(route: Route, body: unknown): Promise<void> {
  await route.fulfill({
    status: 200,
    contentType: "application/json",
    body: JSON.stringify(body),
  });
}

test("slow chats list holds Send, then the route chat selects when it lands", async ({ page }) => {
  const held: Route[] = [];
  await holdMatching(page, "**/api/v1/chats", held, "GET");

  await page.goto("/#/chat/chat-second");
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("Hold send text");
  // Route selection unresolved: history looks "ready" (nothing
  // selected) but Send must stay held so it cannot create the
  // wrong chat and replace this URL.
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();

  await releaseHeld(held, [
    chatRecord("chat-smoke-1", "Smoke chat"),
    chatRecord("chat-second", "Second chat"),
  ]);

  await expect(page.getByRole("button", { name: /Second chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );
  await expect(page.getByText("No messages in this chat yet.")).toBeVisible();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
});

test("handoff sends the fetched prompt record while the prompts list is still held", async ({
  page,
}) => {
  const heldPrompts: Route[] = [];
  await holdMatching(page, "**/api/v1/prompts", heldPrompts, "GET");

  interface CompletionBody {
    messages?: Array<{ role: string; content: string }>;
  }
  const captured: CompletionBody[] = [];
  await page.route("**/v1/chat/completions", async (route) => {
    captured.push(route.request().postDataJSON() as CompletionBody);
    await route.fulfill({
      status: 200,
      contentType: "text/event-stream",
      body: sseBody("Handoff reply."),
    });
  });

  await page.goto("/#/chat?prompt=prompt-smoke-1");
  await expect(page.getByText("Smoke chat")).toBeVisible();
  await expect(page.getByText("No messages in this chat yet.")).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("Use the handoff");
  // Send enables once the detail fetch applies, even though the
  // prompts list has not answered yet.
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  await page.getByRole("button", { name: "Send", exact: true }).click();

  await expect.poll(() => captured.length).toBe(1);
  const system = captured[0]?.messages?.find((message) => message.role === "system");
  expect(system).toEqual({ role: "system", content: "Answer briefly." });
  await expect(page.getByText("Handoff reply.")).toBeVisible();

  await releaseHeld(heldPrompts, [promptRecord("prompt-smoke-1", "Answer briefly.")]);
  await expect(page.getByLabel("System prompt")).toHaveValue("prompt-smoke-1");
});

test("manual prompt change during the handoff fetch is not overwritten", async ({ page }) => {
  const promptA = promptRecord("prompt-smoke-1", "Handoff body.");
  const promptB = promptRecord("prompt-other", "Manual body.");
  await page.route("**/api/v1/prompts", async (route) => {
    if (route.request().method() === "GET") {
      await fulfillJson(route, [promptA, promptB]);
      return;
    }
    await route.fallback();
  });
  const heldDetail: Route[] = [];
  await holdMatching(page, "**/api/v1/prompts/prompt-smoke-1", heldDetail, "GET");

  await page.goto("/#/chat?prompt=prompt-smoke-1");
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
  await expect(page.getByLabel("System prompt").locator("option")).toHaveCount(3);
  // The handoff fetch is genuinely in flight before the manual change.
  await expect.poll(() => heldDetail.length).toBe(1);

  await page.getByLabel("System prompt").selectOption("prompt-other");
  await releaseHeld(heldDetail, promptA);
  // Settle window: the fetch response is processed (and would
  // overwrite the selection under the old behavior) in this tick.
  await page.waitForLoadState("networkidle");

  await expect(page.getByLabel("System prompt")).toHaveValue("prompt-other");
});

test("hash-change to another chat mid-stream never paints the old deltas into it", async ({
  page,
}) => {
  await fulfillTwoChats(page);
  const heldCompletions: Route[] = [];
  await holdMatching(page, "**/v1/chat/completions", heldCompletions, "POST");

  await page.goto("/#/chat/chat-smoke-1");
  await expect(page.getByRole("button", { name: /Second chat/ })).toBeVisible();

  // Record every transient paint of the streaming bubble: the
  // post-completion end state is identical either way, so only a
  // mutation observer can catch deltas leaking across the switch.
  await page.evaluate(() => {
    const target = window as unknown as { __streamSeen: string[] };
    target.__streamSeen = [];
    const observer = new MutationObserver(() => {
      const text =
        document.querySelector('[aria-label="Assistant reply streaming"]')?.textContent ?? "";
      if (text.length > 0 && !target.__streamSeen.includes(text)) {
        target.__streamSeen.push(text);
      }
    });
    observer.observe(document.body, { childList: true, subtree: true, characterData: true });
  });

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("stream for a");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(() => heldCompletions.length).toBe(1);

  await switchToSecondChat(page);

  await releaseHeld(heldCompletions, sseBody("streamed-for-a"), "text/event-stream");
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);

  const seen = await page.evaluate(
    () => (window as unknown as { __streamSeen: string[] }).__streamSeen,
  );
  expect(seen.some((text) => text.includes("streamed-for-a"))).toBe(false);
  await expect(page.getByText("streamed-for-a")).toHaveCount(0);
});

test("New chat is held while the linked prompt is applying", async ({ page }) => {
  const heldDetail: Route[] = [];
  await holdMatching(page, "**/api/v1/prompts/prompt-smoke-1", heldDetail, "GET");

  await page.goto("/#/chat?prompt=prompt-smoke-1");
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
  await expect.poll(() => heldDetail.length).toBe(1);

  await expect(page.getByRole("button", { name: "New chat", exact: true })).toBeDisabled();

  await releaseHeld(heldDetail, promptRecord("prompt-smoke-1", "Answer briefly."));
  await expect(page.getByRole("button", { name: "New chat", exact: true })).toBeEnabled();
});

test("New chat creation completing after unmount does not navigate back to Chat", async ({
  page,
}) => {
  const heldCreates: Route[] = [];
  await holdMatching(page, "**/api/v1/chats", heldCreates, "POST");

  await page.goto("/#/chat");
  await expect(page.getByText("Smoke chat")).toBeVisible();
  await page.getByRole("button", { name: "New chat", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  await navigateToLogs(page);
  await releaseCreatedChatOnLogs(page, heldCreates, chatRecord("chat-created-1", "Untitled chat"));
});

test("first-send creation completing after unmount does not navigate back to Chat", async ({
  page,
}) => {
  const heldCreates: Route[] = [];
  await holdChatCreates(page, heldCreates, []);

  await page.goto("/#/chat");
  await expect(page.getByText("No chats yet. Send a message to start one.")).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("create on send");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  await navigateToLogs(page);
  await releaseCreatedChatOnLogs(page, heldCreates, chatRecord("chat-created-1", "create on send"));
});

test("New chat creation superseded by same-view navigation keeps the newer chat", async ({
  page,
}) => {
  const heldCreates: Route[] = [];
  await holdChatCreates(page, heldCreates, twoChatRecords());

  await page.goto("/#/chat");
  await expect(page.getByText("Smoke chat")).toBeVisible();
  await page.getByRole("button", { name: "New chat", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  // Same view, ChatView stays mounted: the newer navigation owns
  // the selection, so the delayed creation must not replace it.
  await switchToSecondChat(page);

  await releaseHeld(heldCreates, chatRecord("chat-created-1", "Untitled chat"));
  await page.waitForLoadState("networkidle");

  await expect(page).toHaveURL(/#\/chat\/chat-second$/);
  await expect(page.getByRole("button", { name: /Second chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );
});

test("New chat adopted while the chats list failed still allows Send", async ({
  page,
  mockApi,
}) => {
  await routeFailedChatsList(page, mockApi, null);

  await page.goto("/#/chat");
  await expect(page.getByRole("heading", { name: "Chat", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Retry", exact: true }).first()).toBeVisible();

  await page.getByRole("button", { name: "New chat", exact: true }).click();
  await expect(page).toHaveURL(/#\/chat\/chat-created-1$/);
  await expect(page.getByText("No messages in this chat yet.")).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("after failed list");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
});

test("leaving the chat id route clears it so Back re-selects it", async ({ page }) => {
  await fulfillTwoChats(page);

  await page.goto("/#/chat/chat-smoke-1");
  await expect(page.getByRole("button", { name: /Smoke chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );

  await page.getByRole("link", { name: "Chat", exact: true }).filter({ visible: true }).click();
  await expect(page).toHaveURL(/#\/chat$/);

  await page.getByRole("button", { name: /Second chat/ }).click();
  await expect(page.getByRole("button", { name: /Second chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );

  await page.goBack();
  await expect(page).toHaveURL(/#\/chat\/chat-smoke-1$/);
  await expect(page.getByRole("button", { name: /Smoke chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );
});

test("send failure after switching chats does not paint the error onto the new chat", async ({
  page,
}) => {
  await fulfillTwoChats(page);
  const heldCompletions = await holdCompletionsErrorThenEmptyFallback(page);

  await page.goto("/#/chat/chat-smoke-1");
  await expect(page.getByRole("button", { name: /Second chat/ })).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("fail for a");
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(() => heldCompletions.length).toBe(1);

  await switchToSecondChat(page);

  await releaseHeld(
    heldCompletions,
    'data: {"error":{"message":"route exploded"}}\n\n',
    "text/event-stream",
  );
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);

  await expect(page.getByText(/Engine returned an empty response/)).toHaveCount(0);
});

test("handoff prompt appears in the selector while the prompts list is held", async ({ page }) => {
  const heldPrompts: Route[] = [];
  await holdMatching(page, "**/api/v1/prompts", heldPrompts, "GET");

  await page.goto("/#/chat?prompt=prompt-smoke-1");
  await expect(page.getByText("Smoke chat")).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("show the handoff");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  // Applied, but no list option exists yet: the selector must
  // still show the handoff instead of "No system prompt".
  await expect(page.getByLabel("System prompt")).toHaveValue("prompt-smoke-1");

  await releaseHeld(heldPrompts, [promptRecord("prompt-smoke-1", "Answer briefly.")]);
  await expect(page.getByLabel("System prompt")).toHaveValue("prompt-smoke-1");
});

test("sidebar selection supersedes a held New chat creation", async ({ page }) => {
  const heldCreates: Route[] = [];
  await holdChatCreates(page, heldCreates, twoChatRecords());

  await page.goto("/#/chat");
  await expect(page.getByText("Smoke chat")).toBeVisible();
  await page.getByRole("button", { name: "New chat", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  // Route id unchanged (still #/chat): only the selection moved.
  await page.getByRole("button", { name: /Second chat/ }).click();
  await expect(page.getByRole("button", { name: /Second chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );

  await releaseHeld(heldCreates, chatRecord("chat-created-1", "Untitled chat"));
  await page.waitForLoadState("networkidle");

  await expect(page).toHaveURL(/#\/chat$/);
  await expect(page.getByRole("button", { name: /Second chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );
});

test("navigating A to B and back to A still supersedes a held New chat creation", async ({
  page,
}) => {
  const heldCreates: Route[] = [];
  await holdChatCreates(page, heldCreates, twoChatRecords());

  await page.goto("/#/chat/chat-smoke-1");
  await expect(page.getByRole("button", { name: /Smoke chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );
  await page.getByRole("button", { name: "New chat", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  await switchToSecondChat(page);
  await page.evaluate(() => {
    window.location.hash = "#/chat/chat-smoke-1";
  });
  await expect(page.getByRole("button", { name: /Smoke chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );

  await releaseHeld(heldCreates, chatRecord("chat-created-1", "Untitled chat"));
  await page.waitForLoadState("networkidle");

  await expect(page).toHaveURL(/#\/chat\/chat-smoke-1$/);
  await expect(page.getByRole("button", { name: /Smoke chat/ })).toHaveAttribute(
    "aria-current",
    "true",
  );
});

test("prompt-only navigation supersedes a held New chat creation", async ({ page }) => {
  const heldCreates: Route[] = [];
  await holdChatCreates(page, heldCreates, twoChatRecords());

  await page.goto("/#/chat");
  await expect(page.getByText("Smoke chat")).toBeVisible();
  await page.getByRole("button", { name: "New chat", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  // Route chat id stays undefined; only the prompt param arrives.
  await page.evaluate(() => {
    window.location.hash = "#/chat?prompt=prompt-smoke-1";
  });
  await expect(page.getByLabel("System prompt")).toHaveValue("prompt-smoke-1");

  await releaseHeld(heldCreates, chatRecord("chat-created-1", "Untitled chat"));
  await page.waitForLoadState("networkidle");

  await expect(page).toHaveURL(/#\/chat\?prompt=prompt-smoke-1$/);
  await expect(page.getByLabel("System prompt")).toHaveValue("prompt-smoke-1");
});

test("first-send creation superseded by navigation to an unresolved route chat", async ({
  page,
  mockApi,
}) => {
  const heldCreates: Route[] = [];
  await routeFailedChatsList(page, mockApi, heldCreates);
  const heldDetail: Route[] = [];
  await holdMatching(page, "**/api/v1/prompts/prompt-smoke-1", heldDetail, "GET");

  await page.goto("/#/chat");
  await expect(page.getByRole("button", { name: "Retry", exact: true }).first()).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("create then navigate");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  // Newer navigation: route selection stays unresolved (the list
  // failed), so no selection callback bumps the generation.
  await navigateToSecondWithHeldPrompt(page);

  await releaseHeld(heldCreates, chatRecord("chat-created-1", "create then navigate"));
  await page.waitForLoadState("networkidle");

  await expect(page).toHaveURL(/#\/chat\/chat-second\?prompt=prompt-smoke-1$/);

  await releaseHeld(heldDetail, promptRecord("prompt-smoke-1", "Answer briefly."));
});

test("epoch-rejected first send does not paint its failure onto the newer route", async ({
  page,
  mockApi,
}) => {
  const heldCreates: Route[] = [];
  await routeFailedChatsList(page, mockApi, heldCreates);
  const heldCompletions = await holdCompletionsErrorThenEmptyFallback(page);
  const heldDetail: Route[] = [];
  await holdMatching(page, "**/api/v1/prompts/prompt-smoke-1", heldDetail, "GET");

  await page.goto("/#/chat");
  await expect(page.getByRole("button", { name: "Retry", exact: true }).first()).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("create then fail");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  await navigateToSecondWithHeldPrompt(page);

  // Creation completes superseded (epoch changed): the send's
  // generation is revoked, so its empty-reply failure (stream
  // error -> empty fallback) must not surface on the new route.
  await releaseHeld(heldCreates, chatRecord("chat-created-1", "create then fail"));
  await releaseHeld(
    heldCompletions,
    'data: {"error":{"message":"route exploded"}}\n\n',
    "text/event-stream",
  );
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);

  await expect(page).toHaveURL(/#\/chat\/chat-second\?prompt=prompt-smoke-1$/);
  await expect(page.getByText(/Engine returned an empty response/)).toHaveCount(0);

  await releaseHeld(heldDetail, promptRecord("prompt-smoke-1", "Answer briefly."));
});

test("creation failure superseded before adoption does not surface on the newer route", async ({
  page,
  mockApi,
}) => {
  const heldCreates: Route[] = [];
  await routeFailedChatsList(page, mockApi, heldCreates);
  const heldDetail: Route[] = [];
  await holdMatching(page, "**/api/v1/prompts/prompt-smoke-1", heldDetail, "GET");

  await page.goto("/#/chat");
  await expect(page.getByRole("button", { name: "Retry", exact: true }).first()).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("create then reject");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  await navigateToSecondWithHeldPrompt(page);

  // The creation itself rejects: onChatCreated never runs, so
  // the catch must recognize the pre-adoption supersession and
  // stay silent on the newer route.
  await rejectHeldCreation(heldCreates);
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);

  await expect(page).toHaveURL(/#\/chat\/chat-second\?prompt=prompt-smoke-1$/);
  await expect(page.getByText(/creation exploded/)).toHaveCount(0);

  await releaseHeld(heldDetail, promptRecord("prompt-smoke-1", "Answer briefly."));
});

test("creation failure without supersession still surfaces", async ({ page, mockApi }) => {
  const heldCreates: Route[] = [];
  await routeFailedChatsList(page, mockApi, heldCreates);

  await page.goto("/#/chat");
  await expect(page.getByRole("button", { name: "Retry", exact: true }).first()).toBeVisible();

  const box = page.getByPlaceholder("Message via the selected Route…");
  await box.fill("create then reject");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(() => heldCreates.length).toBe(1);

  await rejectHeldCreation(heldCreates);
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);

  await expect(page.getByText(/creation exploded/)).toBeVisible();
});
