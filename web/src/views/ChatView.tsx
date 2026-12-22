import { useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, type RefObject, useEffect, useRef, useState } from "react";
import {
  buildSystemMessage,
  type ChatMessageRecord,
  type ChatRecord,
  createChat,
  deleteChat,
  exportChatJson,
  exportChatMarkdown,
  getChat,
  getPrompt,
  getRoutes,
  listChats,
  listMessages,
  listPrompts,
  postMessage,
  streamChatCompletion,
  updateChat,
} from "../api";
import { errorMessage } from "../lib/errors";
import { QueryError } from "./QueryError";

export function downloadText(filename: string, text: string, mimeType: string): void {
  const blob = new Blob([text], { type: mimeType });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = filename;
  anchor.click();
  URL.revokeObjectURL(url);
}

export function previewText(text: string, limit: number): string {
  return text.length > limit ? `${text.slice(0, limit)}…` : text;
}

function ChatSidebar({
  chats,
  chatsPending,
  chatsErrorMessage,
  chatsLoaded,
  selectedChatId,
  confirmDeleteId,
  onNewChat,
  onSelectChat,
  onDeleteChat,
  onRetryChats,
  onConfirmDeleteChange,
}: {
  chats: ChatRecord[];
  chatsPending: boolean;
  chatsErrorMessage: string | null;
  chatsLoaded: boolean;
  selectedChatId: string;
  confirmDeleteId: string | null;
  onNewChat: () => void;
  onSelectChat: (id: string) => void;
  onDeleteChat: (id: string) => void;
  onRetryChats: () => void;
  onConfirmDeleteChange: (id: string | null) => void;
}) {
  return (
    <div className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
      <div className="flex items-center justify-between gap-2">
        <h3 className="font-medium">Chats</h3>
        <button
          type="button"
          onClick={onNewChat}
          className="rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900"
        >
          New chat
        </button>
      </div>
      {chatsPending ? <p className="mt-3 text-sm text-zinc-400">Loading chats…</p> : null}
      {chatsErrorMessage !== null ? (
        <div className="mt-3">
          <QueryError message={chatsErrorMessage} onRetry={onRetryChats} />
        </div>
      ) : null}
      {chatsLoaded && chats.length === 0 ? (
        <p className="mt-3 text-sm text-zinc-400">No chats yet. Send a message to start one.</p>
      ) : null}
      <ul className="mt-3 grid gap-2">
        {chats.map((chat) => (
          <li key={chat.id} className="rounded-md bg-zinc-950 p-3">
            <button
              type="button"
              aria-current={chat.id === selectedChatId ? "true" : undefined}
              onClick={() => onSelectChat(chat.id)}
              className="block w-full text-left"
            >
              <span className="block truncate text-sm font-medium text-zinc-100">{chat.title}</span>
              <span className="mt-1 block text-xs text-zinc-500">
                {chat.route_alias ?? "no Route"} · {new Date(chat.updated_at).toISOString()}
              </span>
            </button>
            {confirmDeleteId === chat.id ? (
              <div className="mt-2 flex flex-wrap items-center gap-2 text-sm">
                <span className="text-red-300">Delete this chat?</span>
                <button
                  type="button"
                  onClick={() => onDeleteChat(chat.id)}
                  className="rounded-md bg-red-900 px-2 py-1 text-xs font-medium text-red-100 hover:bg-red-800"
                >
                  Confirm delete
                </button>
                <button
                  type="button"
                  onClick={() => onConfirmDeleteChange(null)}
                  className="rounded-md bg-zinc-800 px-2 py-1 text-xs text-zinc-200 hover:bg-zinc-700"
                >
                  Cancel
                </button>
              </div>
            ) : (
              <button
                type="button"
                onClick={() => onConfirmDeleteChange(chat.id)}
                className="mt-2 rounded-md bg-zinc-800 px-2 py-1 text-xs text-zinc-300 hover:bg-zinc-700"
              >
                Delete
              </button>
            )}
          </li>
        ))}
      </ul>
    </div>
  );
}

function ChatThread({
  selectedChatId,
  messagesPending,
  messagesErrorMessage,
  messages,
  streamingText,
  sending,
  onRetryMessages,
}: {
  selectedChatId: string;
  messagesPending: boolean;
  messagesErrorMessage: string | null;
  messages: ChatMessageRecord[];
  streamingText: string;
  sending: boolean;
  onRetryMessages: () => void;
}) {
  return (
    <section
      className="mt-4 grid gap-3 rounded-lg border border-zinc-800 bg-zinc-900 p-4"
      aria-label="Messages"
    >
      {selectedChatId.length === 0 ? (
        <p className="text-sm text-zinc-400">
          Pick a chat on the left, or just send a message to start a new one.
        </p>
      ) : null}
      {messagesPending && selectedChatId.length > 0 ? (
        <p className="text-sm text-zinc-400">Loading messages…</p>
      ) : null}
      {messagesErrorMessage !== null ? (
        <QueryError message={messagesErrorMessage} onRetry={onRetryMessages} />
      ) : null}
      {selectedChatId.length > 0 && messages.length === 0 && !sending ? (
        <p className="text-sm text-zinc-400">No messages in this chat yet.</p>
      ) : null}
      {messages.map((message) => (
        <article
          key={message.id}
          className={`rounded-md p-3 ${message.role === "user" ? "bg-sky-950/60" : "bg-zinc-950"}`}
        >
          <p className="text-xs font-medium tracking-wide text-zinc-400 uppercase">
            {message.role}
          </p>
          <p className="mt-1 text-sm whitespace-pre-wrap text-zinc-100">{message.content}</p>
        </article>
      ))}
      {streamingText.length > 0 ? (
        <article className="rounded-md bg-zinc-950 p-3" aria-label="Assistant reply streaming">
          <p className="text-xs font-medium tracking-wide text-zinc-400 uppercase">assistant</p>
          <p className="mt-1 text-sm whitespace-pre-wrap text-zinc-100">{streamingText}</p>
        </article>
      ) : null}
    </section>
  );
}

async function performChatSend(params: {
  chatId: string;
  routeAlias: string;
  content: string;
  system: { role: string; content: string } | null;
  historyMessages: ChatMessageRecord[];
  signal: AbortSignal;
  onChatCreated: (chatId: string) => void;
  onDelta: (delta: string) => void;
}): Promise<string> {
  let chatId = params.chatId;
  if (chatId.length === 0) {
    const created = await createChat({
      title: params.content.slice(0, 60),
      route_alias: params.routeAlias,
    });
    chatId = created.id;
    params.onChatCreated(chatId);
  }
  // Retry dedupe: if the previous send already persisted this exact
  // user text as the last stored message (engine errored after the
  // save, draft retained), reuse that row instead of persisting a
  // second copy and re-sending it twice in history.
  const lastStored = params.historyMessages[params.historyMessages.length - 1];
  const alreadyPersisted =
    lastStored !== undefined && lastStored.role === "user" && lastStored.content === params.content;
  const historyMessages = alreadyPersisted
    ? params.historyMessages
    : [...params.historyMessages, { role: "user", content: params.content } as ChatMessageRecord];
  const history = [
    ...(params.system !== null ? [params.system] : []),
    ...historyMessages.map((message) => ({ role: message.role, content: message.content })),
  ];
  if (!alreadyPersisted) {
    await postMessage(chatId, "user", params.content);
  }
  return streamChatCompletion(
    { model: params.routeAlias, messages: history },
    { signal: params.signal, onDelta: params.onDelta },
  );
}

/// Pre-send guards (S-22 handoff included): returns the error
/// to surface, or `null` when the send may proceed. Extracted
/// from `onSend` so the handler body stays within the lint
/// complexity budget.
function chatSendGuard(input: {
  historyReady: boolean;
  promptApplyPending: boolean;
  routeAlias: string;
}): string | null {
  if (!input.historyReady) {
    return "Chat history is still loading — wait for it to finish before sending.";
  }
  if (input.promptApplyPending) {
    return "Applying the linked Prompt — wait for it to finish before sending.";
  }
  if (input.routeAlias.trim().length === 0) {
    return "Select a Route before sending.";
  }
  return null;
}

function chatSendError(error: unknown, aborted: boolean): string {
  return aborted ? "Generation stopped. The partial reply was not saved." : errorMessage(error);
}

async function finishChatSend(params: {
  chatId: string;
  reply: string;
  signal: AbortSignal;
}): Promise<string | null> {
  if (params.signal.aborted) {
    return "Generation stopped. The partial reply was not saved.";
  }
  if (params.reply.trim().length === 0) {
    return "The Engine returned an empty response; nothing was saved as an assistant message.";
  }
  await postMessage(params.chatId, "assistant", params.reply);
  return null;
}

/// Existing chats may only send/export once BOTH detail and history
/// loaded successfully — unresolved history is never an empty thread.
function chatHistoryReady(input: {
  selected: boolean;
  messagesPresent: boolean;
  messagesPending: boolean;
  messagesFailed: boolean;
  detailPresent: boolean;
  detailPending: boolean;
  detailFailed: boolean;
}): boolean {
  return (
    !input.selected ||
    (input.messagesPresent &&
      !input.messagesPending &&
      !input.messagesFailed &&
      input.detailPresent &&
      !input.detailPending &&
      !input.detailFailed)
  );
}

function pickFirstChatId(chats: ChatRecord[]): string {
  return chats[0]?.id ?? "";
}

function pickFirstRouteAlias(routes: Array<{ alias: string }>): string {
  return routes[0]?.alias ?? "";
}

/// S-22 deep-link: `#/chat/<id>` selects that chat once the list
/// has loaded (once per id value; an unknown id leaves the
/// first-chat fallback selection untouched). Other views parse
/// the id segment but ignore it.
function useRouteChatSelection(input: {
  routeChatId?: string;
  chats: ChatRecord[];
  chatsLoaded: boolean;
  appliedRef: RefObject<string | null>;
  onSelect: (chatId: string) => void;
}): void {
  const { routeChatId, chats, chatsLoaded, appliedRef, onSelect } = input;
  useEffect(() => {
    if (
      routeChatId === undefined ||
      routeChatId.length === 0 ||
      appliedRef.current === routeChatId ||
      !chatsLoaded
    ) {
      return;
    }
    appliedRef.current = routeChatId;
    if (chats.some((chat) => chat.id === routeChatId)) {
      onSelect(routeChatId);
    }
  }, [routeChatId, chats, chatsLoaded, appliedRef, onSelect]);
}

/// S-22 handoff: fetch the `?prompt=` Prompt Library entry by id
/// and apply it as the selected prompt exactly once per param
/// value per mount. The param stays in the URL (a refresh
/// pre-send remounts and re-applies; returning to the same URL
/// while still mounted does NOT re-apply — the applied ref
/// guards it, so a manual prompt change is never fought) and
/// is consumed only when a new chat is created — see
/// onConsumePrompt call sites. A failed fetch surfaces inline
/// and is marked applied so it cannot loop.
///
/// Returns whether a handoff fetch is currently pending, so the
/// caller can hold Send until the prompt has been applied (an
/// instant send inside the fetch window would silently omit
/// the system prompt from the request).
function usePromptParamApply(input: {
  promptParamId?: string;
  appliedRef: RefObject<string | null>;
  onApply: (promptId: string) => void;
  onError: (message: string) => void;
}): boolean {
  const { promptParamId, appliedRef, onApply, onError } = input;
  const promptParamQuery = useQuery({
    queryKey: ["prompt", promptParamId ?? ""],
    queryFn: () => getPrompt(promptParamId ?? ""),
    enabled:
      promptParamId !== undefined &&
      promptParamId.length > 0 &&
      appliedRef.current !== promptParamId,
  });
  const pending =
    promptParamId !== undefined &&
    promptParamId.length > 0 &&
    appliedRef.current !== promptParamId &&
    promptParamQuery.data === undefined &&
    !promptParamQuery.isError;
  useEffect(() => {
    if (promptParamQuery.data !== undefined && appliedRef.current !== promptParamQuery.data.id) {
      appliedRef.current = promptParamQuery.data.id;
      onApply(promptParamQuery.data.id);
    } else if (
      promptParamQuery.isError &&
      promptParamId !== undefined &&
      promptParamId.length > 0 &&
      appliedRef.current !== promptParamId
    ) {
      appliedRef.current = promptParamId;
      onError(errorMessage(promptParamQuery.error));
    }
  }, [
    promptParamQuery.data,
    promptParamQuery.error,
    promptParamQuery.isError,
    promptParamId,
    appliedRef,
    onApply,
    onError,
  ]);
  return pending;
}

/// S-22 route props (issue #47): the Prompts -> Chat handoff rides
/// in the URL, not lifted state. `promptId` is the `?prompt=` param
/// value (Prompt Library entry id); `routeChatId` is the
/// `#/chat/<id>` segment. `onConsumePrompt(chatId)` is called when
/// a NEW chat is created (first send or New chat): App replaces the
/// route with `#/chat/<chatId>`, stripping `?prompt=` and deep-
/// linking the created chat. The param is deliberately NOT stripped
/// on apply, so a refresh before sending re-applies the prompt.
export function ChatView({
  promptId: promptParamId,
  routeChatId,
  onConsumePrompt,
}: {
  promptId?: string;
  routeChatId?: string;
  onConsumePrompt: (chatId: string) => void;
}) {
  const queryClient = useQueryClient();
  const chatsQuery = useQuery({ queryKey: ["chats"], queryFn: listChats });
  const routesQuery = useQuery({ queryKey: ["routes"], queryFn: getRoutes });
  const promptsQuery = useQuery({ queryKey: ["prompts"], queryFn: listPrompts });
  const [selectedChatId, setSelectedChatId] = useState("");
  const [routeAlias, setRouteAlias] = useState("");
  const [promptId, setPromptId] = useState("");
  const [draft, setDraft] = useState("");
  const [sending, setSending] = useState(false);
  const [streamingText, setStreamingText] = useState("");
  const [chatError, setChatError] = useState<string | null>(null);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const abortRef = useRef<AbortController | null>(null);
  const generationRef = useRef(0);
  const appliedPromptRef = useRef<string | null>(null);
  const appliedRouteChatRef = useRef<string | null>(null);
  // Navigating away mid-generation aborts the stream so no further
  // saves/setState land on this unmounted view.
  useEffect(() => {
    return () => abortRef.current?.abort();
  }, []);

  const chats = chatsQuery.data ?? [];
  const firstChatId = pickFirstChatId(chats);
  const routes = routesQuery.data ?? [];
  const firstRouteAlias = pickFirstRouteAlias(routes);
  const chatDetailQuery = useQuery({
    queryKey: ["chat", selectedChatId],
    queryFn: () => getChat(selectedChatId),
    enabled: selectedChatId.length > 0,
  });
  const detailRouteAlias = chatDetailQuery.data?.route_alias;
  const messagesQuery = useQuery({
    queryKey: ["chat-messages", selectedChatId],
    queryFn: () => listMessages(selectedChatId),
    enabled: selectedChatId.length > 0,
  });

  useEffect(() => {
    if (selectedChatId.length === 0 && firstChatId.length > 0) {
      setSelectedChatId(firstChatId);
    }
  }, [selectedChatId, firstChatId]);

  useRouteChatSelection({
    routeChatId,
    chats,
    chatsLoaded: chatsQuery.data !== undefined,
    appliedRef: appliedRouteChatRef,
    onSelect: setSelectedChatId,
  });

  useEffect(() => {
    if (routeAlias.length === 0 && firstRouteAlias.length > 0) {
      setRouteAlias(firstRouteAlias);
    }
  }, [routeAlias, firstRouteAlias]);

  useEffect(() => {
    if (detailRouteAlias !== null && detailRouteAlias !== undefined) {
      setRouteAlias(detailRouteAlias);
    }
  }, [detailRouteAlias]);

  async function onRouteChange(nextAlias: string) {
    const previousAlias = routeAlias;
    setRouteAlias(nextAlias);
    if (selectedChatId.length > 0 && nextAlias.length > 0) {
      try {
        await updateChat(selectedChatId, { route_alias: nextAlias });
        await queryClient.invalidateQueries({ queryKey: ["chat", selectedChatId] });
        await queryClient.invalidateQueries({ queryKey: ["chats"] });
      } catch (error) {
        setRouteAlias(previousAlias);
        setChatError(errorMessage(error));
      }
    }
  }

  const promptApplyPending = usePromptParamApply({
    promptParamId,
    appliedRef: appliedPromptRef,
    onApply: setPromptId,
    onError: setChatError,
  });

  const currentChat: ChatRecord | null =
    chatDetailQuery.data ?? chats.find((chat) => chat.id === selectedChatId) ?? null;
  const messages: ChatMessageRecord[] = messagesQuery.data ?? [];
  const prompts = promptsQuery.data ?? [];
  const historyReady = chatHistoryReady({
    selected: selectedChatId.length > 0,
    messagesPresent: messagesQuery.data !== undefined,
    messagesPending: messagesQuery.isPending,
    messagesFailed: messagesQuery.isError,
    detailPresent: chatDetailQuery.data !== undefined,
    detailPending: chatDetailQuery.isPending,
    detailFailed: chatDetailQuery.isError,
  });

  async function invalidateChat(chatId: string) {
    await queryClient.invalidateQueries({ queryKey: ["chat-messages", chatId] });
    await queryClient.invalidateQueries({ queryKey: ["chats"] });
    await queryClient.invalidateQueries({ queryKey: ["chat", chatId] });
  }

  async function onNewChat() {
    setChatError(null);
    try {
      const created = await createChat({
        title: "Untitled chat",
        ...(routeAlias.length > 0 ? { route_alias: routeAlias } : {}),
      });
      setSelectedChatId(created.id);
      // S-22: deep-link the new chat (`#/chat/<id>`, replace), which
      // also strips any `?prompt=` handoff param now consumed.
      onConsumePrompt(created.id);
      await queryClient.invalidateQueries({ queryKey: ["chats"] });
    } catch (error) {
      setChatError(errorMessage(error));
    }
  }

  async function onDeleteChat(id: string) {
    setChatError(null);
    try {
      await deleteChat(id);
      setConfirmDeleteId(null);
      if (id === selectedChatId) {
        setSelectedChatId("");
      }
      await queryClient.invalidateQueries({ queryKey: ["chats"] });
    } catch (error) {
      setChatError(errorMessage(error));
    }
  }

  async function onSend(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const content = draft.trim();
    if (content.length === 0 || sending) {
      return;
    }
    const guardError = chatSendGuard({ historyReady, promptApplyPending, routeAlias });
    if (guardError !== null) {
      setChatError(guardError);
      return;
    }
    const generation = ++generationRef.current;
    const submittedDraft = draft;
    setChatError(null);
    setSending(true);
    setStreamingText("");
    const controller = new AbortController();
    abortRef.current = controller;
    let activeChatId = selectedChatId;
    try {
      const reply = await performChatSend({
        chatId: activeChatId,
        routeAlias,
        content,
        system: buildSystemMessage(prompts.find((prompt) => prompt.id === promptId) ?? null),
        historyMessages: messages,
        signal: controller.signal,
        onChatCreated: (chatId) => {
          activeChatId = chatId;
          // Scoped: only adopt the new chat if this generation is
          // still the selected one (no stale switch mid-send).
          if (generationRef.current === generation) {
            setSelectedChatId(chatId);
            // S-22: the chat now exists server-side, so consume the
            // `?prompt=` handoff by replacing the route with
            // `#/chat/<chatId>` (no extra history entry; refresh
            // lands on this chat). App's boundary key is the view
            // only, so this mid-send replace does not remount us.
            onConsumePrompt(chatId);
          }
        },
        onDelta: (delta) => {
          // Scoped: deltas from a superseded generation (user
          // switched chats mid-stream) never paint into this thread.
          if (generationRef.current === generation) {
            setStreamingText((previous) => previous + delta);
          }
        },
      });
      const finishError = await finishChatSend({
        chatId: activeChatId,
        reply,
        signal: controller.signal,
      });
      if (finishError !== null) {
        setChatError(finishError);
        return;
      }
      // Clear only the submitted revision: text typed during the
      // generation (a newer draft) survives.
      setDraft((current) => (current === submittedDraft ? "" : current));
      setStreamingText("");
    } catch (error) {
      setChatError(chatSendError(error, controller.signal.aborted));
    } finally {
      // Send lock releases ONLY after history sync completes, so a
      // retry can never race stale cache into a duplicate POST.
      if (activeChatId.length > 0) {
        await invalidateChat(activeChatId);
      }
      setSending(false);
      abortRef.current = null;
    }
  }

  function onExportMarkdown() {
    if (currentChat !== null) {
      downloadText(
        `chat-${currentChat.id}.md`,
        exportChatMarkdown(currentChat, messages),
        "text/markdown",
      );
    }
  }

  function onExportJson() {
    if (currentChat !== null) {
      downloadText(
        `chat-${currentChat.id}.json`,
        exportChatJson(currentChat, messages),
        "application/json",
      );
    }
  }

  return (
    <section aria-label="Chat">
      <h2 className="text-xl font-semibold">Chat</h2>
      <p className="mt-1 text-sm text-zinc-400">
        Multi-turn conversations persisted in SQLite, answered through the selected Route. The user
        message is saved before the Engine runs; an assistant reply is saved only on completion, so
        errors and stopped runs never appear as assistant messages.
      </p>

      <div className="mt-6 grid gap-6 lg:grid-cols-[16rem_1fr]">
        <ChatSidebar
          chats={chats}
          chatsPending={chatsQuery.isPending}
          chatsErrorMessage={chatsQuery.isError ? errorMessage(chatsQuery.error) : null}
          chatsLoaded={chatsQuery.data !== undefined}
          selectedChatId={selectedChatId}
          confirmDeleteId={confirmDeleteId}
          onNewChat={onNewChat}
          onSelectChat={(id) => {
            generationRef.current += 1;
            setSelectedChatId(id);
            setStreamingText("");
            setChatError(null);
          }}
          onDeleteChat={onDeleteChat}
          onRetryChats={() => chatsQuery.refetch()}
          onConfirmDeleteChange={setConfirmDeleteId}
        />
        <div>
          <div className="flex flex-wrap items-end gap-4">
            <label className="block text-sm">
              <span className="text-zinc-400">Route</span>
              <select
                aria-label="Route"
                value={routeAlias}
                onChange={(event) => void onRouteChange(event.target.value)}
                className="mt-1 block rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
              >
                {routes.length === 0 ? <option value="">No Routes available</option> : null}
                {routes.map((route) => (
                  <option key={route.alias} value={route.alias}>
                    {route.alias}
                  </option>
                ))}
              </select>
            </label>
            <label className="block text-sm">
              <span className="text-zinc-400">System prompt (Prompt Library)</span>
              <select
                aria-label="System prompt"
                value={promptId}
                onChange={(event) => setPromptId(event.target.value)}
                className="mt-1 block rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
              >
                <option value="">No system prompt</option>
                {prompts.map((prompt) => (
                  <option key={prompt.id} value={prompt.id}>
                    {prompt.title}
                  </option>
                ))}
              </select>
            </label>
            <div className="flex gap-2">
              <button
                type="button"
                disabled={currentChat === null || !historyReady}
                onClick={onExportMarkdown}
                className="rounded-md bg-zinc-800 px-3 py-2 text-sm text-zinc-200 hover:bg-zinc-700 disabled:opacity-50"
              >
                Export Markdown
              </button>
              <button
                type="button"
                disabled={currentChat === null || !historyReady}
                onClick={onExportJson}
                className="rounded-md bg-zinc-800 px-3 py-2 text-sm text-zinc-200 hover:bg-zinc-700 disabled:opacity-50"
              >
                Export JSON
              </button>
            </div>
          </div>
          {routesQuery.isError ? (
            <div className="mt-3">
              <QueryError
                message={errorMessage(routesQuery.error)}
                onRetry={() => routesQuery.refetch()}
              />
            </div>
          ) : null}

          <ChatThread
            selectedChatId={selectedChatId}
            messagesPending={messagesQuery.isPending}
            messagesErrorMessage={messagesQuery.isError ? errorMessage(messagesQuery.error) : null}
            messages={messages}
            streamingText={streamingText}
            sending={sending}
            onRetryMessages={() => messagesQuery.refetch()}
          />

          {chatError !== null ? (
            <p className="mt-3 text-sm text-red-300" role="alert">
              {chatError}
            </p>
          ) : null}

          <form onSubmit={onSend} className="mt-4">
            <label className="block text-sm">
              <span className="text-zinc-400">Message</span>
              <textarea
                disabled={sending}
                value={draft}
                onChange={(event) => setDraft(event.target.value)}
                rows={3}
                placeholder="Message via the selected Route…"
                className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
              />
            </label>
            <div className="mt-3 flex gap-2">
              <button
                type="submit"
                disabled={
                  sending || draft.trim().length === 0 || !historyReady || promptApplyPending
                }
                className="rounded-md bg-zinc-100 px-4 py-2 text-sm font-medium text-zinc-900 disabled:opacity-50"
              >
                {sending ? "Sending…" : "Send"}
              </button>
              {sending ? (
                <button
                  type="button"
                  onClick={() => abortRef.current?.abort()}
                  className="rounded-md bg-red-900 px-4 py-2 text-sm font-medium text-red-100 hover:bg-red-800"
                >
                  Stop
                </button>
              ) : null}
            </div>
          </form>
        </div>
      </div>
    </section>
  );
}
