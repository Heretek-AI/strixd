import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  type Dispatch,
  type FormEvent,
  type RefObject,
  type SetStateAction,
  useCallback,
  useEffect,
  useRef,
  useState,
} from "react";
import {
  type ChatMessageRecord,
  type ChatRecord,
  createChat,
  deleteChat,
  getChat,
  getPrompt,
  getRoutes,
  listChats,
  listMessages,
  listPrompts,
  type PromptRecord,
  postMessage,
  streamChatCompletion,
  updateChat,
} from "../api";
import { buildSystemMessage, exportChatJson, exportChatMarkdown } from "../lib/chatStream";
import { enqueueDeferredDelete, removeFromQueryList } from "../lib/deferredDelete";
import { errorMessage } from "../lib/errors";
import { ConfirmButton } from "../ui/ConfirmButton";
import { EmptyState } from "../ui/EmptyState";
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
  newChatDisabled,
  onNewChat,
  onSelectChat,
  onDeleteChat,
  onRetryChats,
}: {
  chats: ChatRecord[];
  chatsPending: boolean;
  chatsErrorMessage: string | null;
  chatsLoaded: boolean;
  selectedChatId: string;
  newChatDisabled: boolean;
  onNewChat: () => void;
  onSelectChat: (id: string) => void;
  onDeleteChat: (id: string) => void;
  onRetryChats: () => void;
}) {
  return (
    <div className="rounded-lg border border-line bg-surface p-4">
      <div className="flex items-center justify-between gap-2">
        <h3 className="font-medium">Chats</h3>
        <button
          type="button"
          disabled={newChatDisabled}
          onClick={onNewChat}
          className="rounded-md bg-inverse px-3 py-1.5 text-sm font-medium text-inverse-fg disabled:opacity-50"
        >
          New chat
        </button>
      </div>
      {chatsPending ? <p className="mt-3 text-sm text-mute">Loading chats…</p> : null}
      {chatsErrorMessage !== null ? (
        <div className="mt-3">
          <QueryError message={chatsErrorMessage} onRetry={onRetryChats} />
        </div>
      ) : null}
      {chatsLoaded && chats.length === 0 ? (
        <EmptyState
          title="No chats yet."
          detail="Send a message below to start one."
          className="mt-3"
        />
      ) : null}
      <ul className="mt-3 grid gap-2">
        {chats.map((chat) => (
          <li key={chat.id} className="rounded-md bg-bg p-3">
            <button
              type="button"
              aria-current={chat.id === selectedChatId ? "true" : undefined}
              onClick={() => onSelectChat(chat.id)}
              className="block w-full text-left"
            >
              <span className="block truncate text-sm font-medium text-fg">{chat.title}</span>
              <span className="mt-1 block text-xs text-faint">
                {chat.route_alias ?? "no Route"} · {new Date(chat.updated_at).toISOString()}
              </span>
            </button>
            <div className="mt-2">
              <ConfirmButton
                label="Delete"
                confirmLabel={`Delete chat ${chat.title}?`}
                consequence="Deletes the chat and all its messages. Undo is available briefly afterwards."
                onConfirm={() => onDeleteChat(chat.id)}
                className="rounded-md bg-raised px-2 py-1 text-xs text-fg-3 hover:bg-hover"
                cancelClassName="rounded-md bg-raised px-2 py-1 text-xs text-fg-2 hover:bg-hover"
              />
            </div>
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
      className="mt-4 grid gap-3 rounded-lg border border-line bg-surface p-4"
      aria-label="Messages"
    >
      {selectedChatId.length === 0 ? (
        <p className="text-sm text-mute">
          Pick a chat on the left, or just send a message to start a new one.
        </p>
      ) : null}
      {messagesPending && selectedChatId.length > 0 ? (
        <p className="text-sm text-mute">Loading messages…</p>
      ) : null}
      {messagesErrorMessage !== null ? (
        <QueryError message={messagesErrorMessage} onRetry={onRetryMessages} />
      ) : null}
      {selectedChatId.length > 0 && messages.length === 0 && !sending ? (
        <EmptyState title="No messages in this chat yet." />
      ) : null}
      {messages.map((message) => (
        <article
          key={message.id}
          className={`rounded-md p-3 ${message.role === "user" ? "bg-info-subtle/60" : "bg-bg"}`}
        >
          <p className="text-xs font-medium tracking-wide text-mute uppercase">{message.role}</p>
          <p className="mt-1 text-sm whitespace-pre-wrap text-fg">{message.content}</p>
        </article>
      ))}
      {streamingText.length > 0 ? (
        <article className="rounded-md bg-bg p-3" aria-label="Assistant reply streaming">
          <p className="text-xs font-medium tracking-wide text-mute uppercase">assistant</p>
          <p className="mt-1 text-sm whitespace-pre-wrap text-fg">{streamingText}</p>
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
export function chatSendGuard(input: {
  historyReady: boolean;
  promptApplyPending: boolean;
  routeChatPending: boolean;
  routeAlias: string;
}): string | null {
  if (!input.historyReady) {
    return "Chat history is still loading — wait for it to finish before sending.";
  }
  if (input.routeChatPending) {
    return "Still selecting the chat from the link — wait for it to finish before sending.";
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

/// Ownership predicate for a creation operation: the view must
/// still be mounted AND the selection epoch must be unchanged.
/// The epoch is monotonic (sidebar selections and any route-id
/// or prompt-param change bump it), so returning to a previously
/// captured route id cannot revive a superseded operation —
/// unlike comparing route ids, which A -> B -> A defeats.
function isEpochUnchanged(input: { currentEpoch: number; capturedEpoch: number }): boolean {
  return input.currentEpoch === input.capturedEpoch;
}

/// A first-send creation that rejects before adoption has no
/// chat yet (`activeChatId` still empty); if the epoch moved on
/// meanwhile, its error belongs to the superseded view and must
/// not surface in the newer one. Post-adoption errors (chat id
/// assigned) are governed by the generation check alone — the
/// adoption's own route change bumps the epoch without
/// invalidating the generation, so gating on epoch there would
/// wrongly silence them.
function isSupersededBeforeAdoption(input: {
  activeChatId: string;
  currentEpoch: number;
  capturedEpoch: number;
}): boolean {
  return input.activeChatId.length === 0 && !isEpochUnchanged(input);
}

function isCurrentNewChatOperation(input: {
  mounted: boolean;
  currentEpoch: number;
  capturedEpoch: number;
}): boolean {
  return input.mounted && isEpochUnchanged(input);
}

/// New-chat creation (S-22 guards): held while a `?prompt=`
/// handoff is applying (consuming the route first would strip
/// the param before it is observed), and a creation completing
/// after unmount or after a newer navigation must not invoke
/// the navigation callback. Returns the error to surface, or
/// null. Extracted from `onNewChat` so the handler stays within
/// the lint budget.
async function performNewChat(params: {
  routeAlias: string;
  promptApplyPending: boolean;
  isCurrent: () => boolean;
  onCreated: (chatId: string) => void;
}): Promise<string | null> {
  if (params.promptApplyPending) {
    return null;
  }
  let created: ChatRecord;
  try {
    created = await createChat({
      title: "Untitled chat",
      ...(params.routeAlias.length > 0 ? { route_alias: params.routeAlias } : {}),
    });
  } catch (error) {
    return params.isCurrent() ? errorMessage(error) : null;
  }
  if (!params.isCurrent()) {
    return null;
  }
  params.onCreated(created.id);
  return null;
}

/// Surfaces a send failure only while its generation is still
/// current — a failure from chat A must not paint onto chat B
/// after navigation superseded the generation. Cleanup in the
/// caller's finally stays unconditional.
function surfaceChatSendError(input: {
  generationRef: RefObject<number>;
  generation: number;
  setChatError: Dispatch<SetStateAction<string | null>>;
  message: string;
}): void {
  if (input.generationRef.current === input.generation) {
    input.setChatError(input.message);
  }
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

function isChatsQuerySettled(query: { data: unknown; isFetching: boolean }): boolean {
  return query.data !== undefined && !query.isFetching;
}

function pickFirstChatId(chats: ChatRecord[]): string {
  return chats[0]?.id ?? "";
}

function pickFirstRouteAlias(routes: Array<{ alias: string }>): string {
  return routes[0]?.alias ?? "";
}

type RouteChatSelectionDecision = "none" | "wait" | "select" | "terminal";

/// Pure route-selection decision (S-22 review round): a cached
/// list that omits the requested chat is NOT terminal while a
/// refresh is still in flight (`wait`) — only a settled list may
/// declare the id unknown (`terminal`, first-chat fallback stands).
/// `select` is taken only from membership in the current list, so
/// the id is marked applied only after a successful selection.
export function routeChatSelectionDecision(input: {
  routeChatId?: string;
  appliedId: string | null;
  chats: ChatRecord[];
  chatsLoaded: boolean;
  chatsSettled: boolean;
}): RouteChatSelectionDecision {
  if (
    input.routeChatId === undefined ||
    input.routeChatId.length === 0 ||
    input.appliedId === input.routeChatId
  ) {
    return "none";
  }
  if (!input.chatsLoaded) {
    return "wait";
  }
  if (input.chats.some((chat) => chat.id === input.routeChatId)) {
    return "select";
  }
  return input.chatsSettled ? "terminal" : "wait";
}

/// S-22 deep-link: `#/chat/<id>` selects that chat once the list
/// has loaded (once per id value; an unknown id leaves the
/// first-chat fallback selection untouched). Other views parse
/// the id segment but ignore it. Returns whether selection from
/// the route is still unresolved, so Send can be held meanwhile
/// (a send inside that window would create the wrong chat), plus
/// a way to mark a just-created chat applied directly (its
/// adoption must not wait on the chats list, which may have
/// failed to load at all). Leaving the id route (`#/chat`)
/// clears the applied id, so navigating back to it re-selects it
/// instead of leaving a manual sidebar selection in place.
function useRouteChatSelection(input: {
  routeChatId?: string;
  chats: ChatRecord[];
  chatsLoaded: boolean;
  chatsSettled: boolean;
  onSelect: (chatId: string) => void;
}): { pending: boolean; markApplied: (chatId: string) => void } {
  const { routeChatId, chats, chatsLoaded, chatsSettled, onSelect } = input;
  const [appliedId, setAppliedId] = useState<string | null>(null);
  const decision = routeChatSelectionDecision({
    routeChatId,
    appliedId,
    chats,
    chatsLoaded,
    chatsSettled,
  });
  useEffect(() => {
    if (routeChatId === undefined || routeChatId.length === 0) {
      if (appliedId !== null) {
        setAppliedId(null);
      }
      return;
    }
    if (decision === "select") {
      onSelect(routeChatId);
      setAppliedId(routeChatId);
    } else if (decision === "terminal") {
      setAppliedId(routeChatId);
    }
  }, [decision, routeChatId, appliedId, onSelect]);
  const markApplied = useCallback((chatId: string) => {
    setAppliedId(chatId);
  }, []);
  return {
    pending: routeChatId !== undefined && routeChatId.length > 0 && appliedId !== routeChatId,
    markApplied,
  };
}

/// Route adoption of the chat the current generation just
/// created (already selected) keeps that generation alive;
/// selecting any other chat invalidates it.
function routeSelectInvalidatesGeneration(currentChatId: string, nextChatId: string): boolean {
  return currentChatId !== nextChatId;
}

/// Options for the System prompt select: the prompts list, plus
/// the retained handoff record when the list does not contain it
/// yet — otherwise the select displays "No system prompt" while
/// a send uses the retained record, disagreeing with itself.
export function promptOptionsWithHandoff(
  prompts: PromptRecord[],
  handoffPrompt: PromptRecord | null,
): PromptRecord[] {
  if (handoffPrompt === null || prompts.some((prompt) => prompt.id === handoffPrompt.id)) {
    return prompts;
  }
  return [...prompts, handoffPrompt];
}

/// Manual prompt selection: keep the retained handoff record in
/// sync with the selection, and mark the `?prompt=` param applied
/// so an in-flight handoff fetch cannot overwrite this choice.
function applyManualPromptChange(params: {
  nextId: string;
  promptParamId?: string;
  appliedRef: RefObject<string | null>;
  setPromptId: Dispatch<SetStateAction<string>>;
  setHandoffPrompt: Dispatch<SetStateAction<PromptRecord | null>>;
}): void {
  params.setPromptId(params.nextId);
  params.setHandoffPrompt((previous) =>
    previous !== null && previous.id === params.nextId ? previous : null,
  );
  if (params.promptParamId !== undefined && params.promptParamId.length > 0) {
    params.appliedRef.current = params.promptParamId;
  }
}

/// Preview text for one starter card: prompt body truncated to a
/// short, deterministic excerpt (never HTML).
function starterPreview(body: string): string {
  const compact = body.replace(/\s+/g, " ").trim();
  return compact.length > 140 ? `${compact.slice(0, 140)}…` : compact;
}

/// S-72: chat starter cards sourced from the Prompt Library. Picking a
/// card fills the composer with the prompt body and focuses the
/// textarea; it NEVER sends. Hidden when the library is empty or the
/// current chat already has history.
function ChatStarters({
  prompts,
  onPick,
}: {
  prompts: PromptRecord[];
  onPick: (prompt: PromptRecord) => void;
}) {
  if (prompts.length === 0) {
    return null;
  }
  return (
    <section aria-label="Chat starters" className="mt-4">
      <h3 className="text-sm font-medium text-fg-2">Starters from the Prompt Library</h3>
      <p className="mt-1 text-xs text-faint">
        Picking a starter fills the composer without sending; review or edit it before you send.
      </p>
      <ul className="mt-2 grid gap-2 sm:grid-cols-2">
        {prompts.map((prompt) => (
          <li key={prompt.id}>
            <button
              type="button"
              onClick={() => onPick(prompt)}
              className="block h-full w-full rounded-lg border border-line bg-surface p-3 text-left hover:border-line-strong hover:bg-raised"
            >
              <span className="block text-sm font-medium text-fg">{prompt.title}</span>
              <span className="mt-1 block text-xs text-mute">{starterPreview(prompt.body)}</span>
            </button>
          </li>
        ))}
      </ul>
    </section>
  );
}

/// Wrapper deciding whether the empty-chat starter cards are shown
/// (messages settled with none, not sending, prompt library loaded).
function ChatStartersPane({
  messagesPending,
  sending,
  hasMessages,
  prompts,
  onPickBody,
}: {
  messagesPending: boolean;
  sending: boolean;
  hasMessages: boolean;
  prompts: PromptRecord[];
  onPickBody: (body: string) => void;
}) {
  if (messagesPending || sending || hasMessages || prompts.length === 0) {
    return null;
  }
  return (
    <ChatStarters
      prompts={prompts}
      onPick={(prompt) => {
        onPickBody(prompt.body);
      }}
    />
  );
}

/// System-prompt record for a send: the fetched handoff record
/// wins over the independently loaded prompts list while it is
/// the selected prompt (the list may be pending, failed, or
/// stale); a manual selection falls back to the list. The caller
/// clears the retained record when the selection changes away
/// from it, so the two never disagree.
export function pickSystemPromptRecord(input: {
  selectedPromptId: string;
  handoffPrompt: PromptRecord | null;
  prompts: PromptRecord[];
}): PromptRecord | null {
  if (input.handoffPrompt !== null && input.handoffPrompt.id === input.selectedPromptId) {
    return input.handoffPrompt;
  }
  return input.prompts.find((prompt) => prompt.id === input.selectedPromptId) ?? null;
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
/// The fetched record itself is handed to `onApply` (the caller
/// retains it for the send, independent of the prompts list),
/// and a manual selection change during the fetch marks the
/// param applied at the caller, invalidating auto-apply.
///
/// Returns whether a handoff fetch is currently pending, so the
/// caller can hold Send until the prompt has been applied (an
/// instant send inside the fetch window would silently omit
/// the system prompt from the request).
function usePromptParamApply(input: {
  promptParamId?: string;
  appliedRef: RefObject<string | null>;
  onApply: (record: PromptRecord) => void;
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
    // The second condition is the manual-override guard: the
    // caller marks the param applied on a manual prompt change,
    // so a late fetch completion never overwrites that choice.
    if (
      promptParamQuery.data !== undefined &&
      appliedRef.current !== promptParamQuery.data.id &&
      appliedRef.current !== promptParamId
    ) {
      appliedRef.current = promptParamQuery.data.id;
      onApply(promptParamQuery.data);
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
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const [sending, setSending] = useState(false);
  const [streamingText, setStreamingText] = useState("");
  const [chatError, setChatError] = useState<string | null>(null);
  const [handoffPrompt, setHandoffPrompt] = useState<PromptRecord | null>(null);
  const abortRef = useRef<AbortController | null>(null);
  const generationRef = useRef(0);
  const appliedPromptRef = useRef<string | null>(null);
  const mountedRef = useRef(false);
  const selectionEpochRef = useRef(0);
  const selectedChatIdRef = useRef("");
  // Navigating away mid-generation aborts the stream and
  // invalidates the generation, so no further saves/setState or
  // route callbacks land from this unmounted view (a createChat
  // started before unmount must not consume the prompt route).
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      generationRef.current += 1;
      abortRef.current?.abort();
    };
  }, []);

  // Selection epoch: bumped by any route-id or prompt-param
  // change (including prompt-only navigation, where the route
  // chat id is unchanged). Sidebar selections bump it in their
  // handler. In-flight creations capture it at start and are
  // superseded by any later bump, even if the route id later
  // returns to the captured value.
  const seenRouteRef = useRef({ routeChatId, promptParamId });
  useEffect(() => {
    const seen = seenRouteRef.current;
    if (seen.routeChatId !== routeChatId || seen.promptParamId !== promptParamId) {
      seenRouteRef.current = { routeChatId, promptParamId };
      selectionEpochRef.current += 1;
    }
  }, [routeChatId, promptParamId]);

  // Route navigation to a DIFFERENT chat gets the same generation
  // invalidation + display cleanup as sidebar selection; adopting
  // the chat this generation just created (selectedChatIdRef
  // already equals it) must not invalidate the live generation.
  const selectChatFromRoute = useCallback((chatId: string) => {
    if (routeSelectInvalidatesGeneration(selectedChatIdRef.current, chatId)) {
      generationRef.current += 1;
      setStreamingText("");
      setChatError(null);
    }
    selectedChatIdRef.current = chatId;
    setSelectedChatId(chatId);
  }, []);

  const applyHandoffPrompt = useCallback((record: PromptRecord) => {
    setHandoffPrompt(record);
    setPromptId(record.id);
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

  // Ref mirror for the route-selection callback; declared before
  // useRouteChatSelection so its effects see the current chat.
  useEffect(() => {
    selectedChatIdRef.current = selectedChatId;
  }, [selectedChatId]);

  const { pending: routeChatPending, markApplied: markRouteChatApplied } = useRouteChatSelection({
    routeChatId,
    chats,
    chatsLoaded: chatsQuery.data !== undefined,
    chatsSettled: isChatsQuerySettled(chatsQuery),
    onSelect: selectChatFromRoute,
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
    onApply: applyHandoffPrompt,
    onError: setChatError,
  });

  function onPromptSelectChange(nextId: string) {
    applyManualPromptChange({
      nextId,
      promptParamId,
      appliedRef: appliedPromptRef,
      setPromptId,
      setHandoffPrompt,
    });
  }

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
    const capturedEpoch = selectionEpochRef.current;
    const error = await performNewChat({
      routeAlias,
      promptApplyPending,
      isCurrent: () =>
        isCurrentNewChatOperation({
          mounted: mountedRef.current,
          currentEpoch: selectionEpochRef.current,
          capturedEpoch,
        }),
      onCreated: (chatId) => {
        selectedChatIdRef.current = chatId;
        setSelectedChatId(chatId);
        // The adopted chat is already selected here: mark it
        // applied so Send does not wait on the chats list (which
        // may have failed to load), then consume the route.
        markRouteChatApplied(chatId);
        // S-22: deep-link the new chat (`#/chat/<id>`, replace),
        // which also strips any `?prompt=` handoff now consumed.
        onConsumePrompt(chatId);
      },
    });
    if (error !== null) {
      setChatError(error);
      return;
    }
    await queryClient.invalidateQueries({ queryKey: ["chats"] });
  }

  // W2-10 (#166): deletes are deferred behind an Undo toast —
  // the row drops optimistically (clearing the selection when
  // the deleted chat was open) and the DELETE commits only
  // when the toast settles without Undo. Undo (or a failed
  // commit) restores the row and, when it was selected, the
  // selection.
  function onDeleteChat(id: string) {
    setChatError(null);
    const chat = (chatsQuery.data ?? []).find((candidate) => candidate.id === id);
    const wasSelected = id === selectedChatId;
    removeFromQueryList<ChatRecord>(queryClient, ["chats"], id);
    if (wasSelected) {
      setSelectedChatId("");
    }
    enqueueDeferredDelete({
      message: `Deleted chat "${chat?.title ?? id}"`,
      commit: async () => {
        await deleteChat(id);
        await queryClient.invalidateQueries({ queryKey: ["chats"] });
      },
      onRestored: async () => {
        if (wasSelected) {
          setSelectedChatId(id);
        }
        await queryClient.invalidateQueries({ queryKey: ["chats"] });
      },
    });
  }

  async function onSend(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const content = draft.trim();
    if (content.length === 0 || sending) {
      return;
    }
    const guardError = chatSendGuard({
      historyReady,
      promptApplyPending,
      routeChatPending,
      routeAlias,
    });
    if (guardError !== null) {
      setChatError(guardError);
      return;
    }
    const generation = ++generationRef.current;
    const creationEpoch = selectionEpochRef.current;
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
        system: buildSystemMessage(
          pickSystemPromptRecord({ selectedPromptId: promptId, handoffPrompt, prompts }),
        ),
        historyMessages: messages,
        signal: controller.signal,
        onChatCreated: (chatId) => {
          activeChatId = chatId;
          // Scoped: only adopt the new chat if this generation is
          // still the selected one (no stale switch mid-send) and
          // no newer selection/navigation intervened (the epoch
          // is bumped by route changes even while list selection
          // is still waiting, unlike the generation). Unmount
          // bumps the generation, so a late createChat completion
          // after unmount is rejected by the same check. Our own
          // adoption below changes the route afterwards, which
          // preserves the live generation via selectedChatIdRef.
          if (
            generationRef.current === generation &&
            isEpochUnchanged({
              currentEpoch: selectionEpochRef.current,
              capturedEpoch: creationEpoch,
            })
          ) {
            selectedChatIdRef.current = chatId;
            setSelectedChatId(chatId);
            markRouteChatApplied(chatId);
            // S-22: the chat now exists server-side, so consume the
            // `?prompt=` handoff by replacing the route with
            // `#/chat/<chatId>` (no extra history entry; refresh
            // lands on this chat). App's boundary key is the view
            // only, so this mid-send replace does not remount us.
            onConsumePrompt(chatId);
          } else if (generationRef.current === generation) {
            // Adoption rejected by the epoch check above: revoke
            // this send's view ownership so its deltas and errors
            // cannot paint into the newer selection. The created
            // chat's history sync (postMessage, finish save,
            // invalidation) is unaffected.
            generationRef.current += 1;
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
        surfaceChatSendError({ generationRef, generation, setChatError, message: finishError });
        return;
      }
      // Clear only the submitted revision: text typed during the
      // generation (a newer draft) survives.
      setDraft((current) => (current === submittedDraft ? "" : current));
      setStreamingText("");
    } catch (error) {
      if (
        !isSupersededBeforeAdoption({
          activeChatId,
          currentEpoch: selectionEpochRef.current,
          capturedEpoch: creationEpoch,
        })
      ) {
        surfaceChatSendError({
          generationRef,
          generation,
          setChatError,
          message: chatSendError(error, controller.signal.aborted),
        });
      }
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
      <p className="mt-1 text-sm text-mute">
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
          newChatDisabled={promptApplyPending}
          onNewChat={onNewChat}
          onSelectChat={(id) => {
            generationRef.current += 1;
            selectionEpochRef.current += 1;
            selectedChatIdRef.current = id;
            setSelectedChatId(id);
            setStreamingText("");
            setChatError(null);
          }}
          onDeleteChat={onDeleteChat}
          onRetryChats={() => chatsQuery.refetch()}
        />
        <div>
          <div className="flex flex-wrap items-end gap-4">
            <label className="block text-sm">
              <span className="text-mute">Route</span>
              <select
                aria-label="Route"
                value={routeAlias}
                onChange={(event) => void onRouteChange(event.target.value)}
                className="mt-1 block rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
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
              <span className="text-mute">System prompt (Prompt Library)</span>
              <select
                aria-label="System prompt"
                value={promptId}
                onChange={(event) => onPromptSelectChange(event.target.value)}
                className="mt-1 block rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
              >
                <option value="">No system prompt</option>
                {promptOptionsWithHandoff(prompts, handoffPrompt).map((prompt) => (
                  <option key={prompt.id} value={prompt.id}>
                    {prompt.title}
                  </option>
                ))}
              </select>
              <span className="mt-1 block text-xs text-faint">
                Applies to new messages; sent chats are unchanged.
              </span>
            </label>
            <div className="flex gap-2">
              <button
                type="button"
                disabled={currentChat === null || !historyReady}
                onClick={onExportMarkdown}
                className="rounded-md bg-raised px-3 py-2 text-sm text-fg-2 hover:bg-hover disabled:opacity-50"
              >
                Export Markdown
              </button>
              <button
                type="button"
                disabled={currentChat === null || !historyReady}
                onClick={onExportJson}
                className="rounded-md bg-raised px-3 py-2 text-sm text-fg-2 hover:bg-hover disabled:opacity-50"
              >
                Export JSON
              </button>
            </div>
          </div>
          {routesQuery.isError ? (
            <div className="mt-3">
              <QueryError error={routesQuery.error} onRetry={() => routesQuery.refetch()} />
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

          <ChatStartersPane
            messagesPending={messagesQuery.isPending}
            sending={sending}
            hasMessages={messages.length > 0}
            prompts={prompts}
            onPickBody={(body) => {
              setDraft(body);
              textareaRef.current?.focus();
            }}
          />

          {chatError !== null ? (
            <p className="mt-3 text-sm text-err" role="alert">
              {chatError}
            </p>
          ) : null}

          <form onSubmit={onSend} className="mt-4">
            <label className="block text-sm">
              <span className="text-mute">Message</span>
              <textarea
                ref={textareaRef}
                disabled={sending}
                value={draft}
                onChange={(event) => setDraft(event.target.value)}
                rows={3}
                placeholder="Message via the selected Route…"
                className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
              />
            </label>
            <div className="mt-3 flex gap-2">
              <button
                type="submit"
                disabled={
                  sending ||
                  draft.trim().length === 0 ||
                  chatSendGuard({
                    historyReady,
                    promptApplyPending,
                    routeChatPending,
                    routeAlias,
                  }) !== null
                }
                className="rounded-md bg-inverse px-4 py-2 text-sm font-medium text-inverse-fg disabled:opacity-50"
              >
                {sending ? "Sending…" : "Send"}
              </button>
              {sending ? (
                <button
                  type="button"
                  onClick={() => abortRef.current?.abort()}
                  className="rounded-md bg-err-deep px-4 py-2 text-sm font-medium text-err-3 hover:bg-err-hover"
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
