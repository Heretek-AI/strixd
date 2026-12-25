import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import {
  createPrompt,
  deletePrompt,
  getPrompt,
  listPrompts,
  type PromptRecord,
  updatePrompt,
} from "../api";
import { promptHref } from "../app/links";
import { enqueueDeferredDelete, removeFromQueryList } from "../lib/deferredDelete";
import { errorMessage } from "../lib/errors";
import { ConfirmButton } from "../ui/ConfirmButton";
import { EmptyState } from "../ui/EmptyState";
import { Field } from "../ui/Field";
import { previewText } from "./ChatView";
import { QueryError } from "./QueryError";

function editingPromptFor(editingId: string | null, prompts: PromptRecord[]) {
  if (editingId === null) {
    return undefined;
  }
  return prompts.find((prompt) => prompt.id === editingId);
}

/// Dirty check for the prompt editor's Save gate (S-55):
/// create mode is dirty once any field carries text; edit mode
/// compares against the loaded record (null system prompt
/// reads as "").
export function promptFormDirty(input: {
  title: string;
  body: string;
  systemPrompt: string;
  editing: { title: string; body: string; system_prompt: string | null } | undefined;
}): boolean {
  if (input.editing === undefined) {
    return (
      input.title.trim().length > 0 ||
      input.body.trim().length > 0 ||
      input.systemPrompt.trim().length > 0
    );
  }
  return (
    input.title !== input.editing.title ||
    input.body !== input.editing.body ||
    input.systemPrompt !== (input.editing.system_prompt ?? "")
  );
}

/// S-22 (issue #47): "Use in Chat" is a plain hash link built by
/// links.promptHref (`#/chat?prompt=<id>`) — no lifted-state
/// callback; ChatView fetches the entry by id from the route param.
export function PromptsView() {
  const queryClient = useQueryClient();
  const promptsQuery = useQuery({ queryKey: ["prompts"], queryFn: listPrompts });
  const [editingId, setEditingId] = useState<string | null>(null);
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const [systemPrompt, setSystemPrompt] = useState("");
  const [formError, setFormError] = useState<string | null>(null);
  // Baseline record as loaded by onEdit's getPrompt (S-55 review):
  // the cached list can be staler than the fetched record, and
  // the dirty gate must compare against what the form shows.
  const [editBaseline, setEditBaseline] = useState<PromptRecord | null>(null);

  const saveMutation = useMutation({
    mutationFn: async () => {
      const input = { title: title.trim(), body: body.trim(), system_prompt: systemPrompt };
      return editingId === null ? createPrompt(input) : updatePrompt(editingId, input);
    },
    onSuccess: async () => {
      resetForm();
      await queryClient.invalidateQueries({ queryKey: ["prompts"] });
    },
  });

  // W2-10 (#166): deletes are deferred behind an Undo toast —
  // the row drops optimistically and the DELETE commits only
  // when the toast settles without Undo.
  function onDeletePrompt(prompt: PromptRecord) {
    removeFromQueryList<PromptRecord>(queryClient, ["prompts"], prompt.id);
    if (editingId === prompt.id) {
      resetForm();
    }
    enqueueDeferredDelete({
      message: `Deleted prompt "${prompt.title}"`,
      commit: async () => {
        await deletePrompt(prompt.id);
        await queryClient.invalidateQueries({ queryKey: ["prompts"] });
      },
      onRestored: async () => {
        await queryClient.invalidateQueries({ queryKey: ["prompts"] });
      },
    });
  }

  const savingPrompt = saveMutation.isPending;
  const formDirty = promptFormDirty({
    title,
    body,
    systemPrompt,
    editing: editBaseline ?? editingPromptFor(editingId, promptsQuery.data ?? []),
  });

  function resetForm() {
    setEditingId(null);
    setEditBaseline(null);
    setTitle("");
    setBody("");
    setSystemPrompt("");
    setFormError(null);
  }

  async function onEdit(id: string) {
    setFormError(null);
    try {
      const prompt = await getPrompt(id);
      setEditBaseline(prompt);
      setEditingId(prompt.id);
      setTitle(prompt.title);
      setBody(prompt.body);
      setSystemPrompt(prompt.system_prompt ?? "");
    } catch (error) {
      setFormError(errorMessage(error));
    }
  }

  function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (title.trim().length === 0) {
      setFormError("Title must not be empty.");
      return;
    }
    if (body.trim().length === 0) {
      setFormError("Body must not be empty.");
      return;
    }
    setFormError(null);
    saveMutation.mutate();
  }

  const prompts = promptsQuery.data ?? [];
  const mutationError = saveMutation.isError ? errorMessage(saveMutation.error) : null;

  return (
    <section aria-label="Prompt Library">
      <h2 className="text-xl font-semibold">Prompt Library</h2>
      <p className="mt-1 text-sm text-mute">
        Reusable templates: the body is the prompt text, and the optional system prompt is applied
        as the system message when an entry is used in Chat.
      </p>

      {promptsQuery.isPending ? <p className="mt-6 text-sm text-mute">Loading prompts…</p> : null}
      {promptsQuery.isError ? (
        <div className="mt-6">
          <QueryError error={promptsQuery.error} onRetry={() => promptsQuery.refetch()} />
        </div>
      ) : null}
      {promptsQuery.data !== undefined && prompts.length === 0 ? (
        <EmptyState title="No prompts yet." detail="Create one below." className="mt-6" />
      ) : null}

      <div className="mt-6 grid gap-4 md:grid-cols-2">
        {prompts.map((prompt) => (
          <article key={prompt.id} className="rounded-lg border border-line bg-surface p-4">
            <h3 className="font-medium text-fg">{prompt.title}</h3>
            <p className="mt-2 text-sm whitespace-pre-wrap text-fg-3">
              {previewText(prompt.body, 160)}
            </p>
            {prompt.system_prompt !== null && prompt.system_prompt.length > 0 ? (
              <p className="mt-2 text-xs whitespace-pre-wrap text-faint">
                System: {previewText(prompt.system_prompt, 120)}
              </p>
            ) : null}
            <div className="mt-3 flex flex-wrap gap-2">
              <a
                href={promptHref(prompt.id)}
                className="rounded-md bg-inverse px-3 py-1.5 text-sm font-medium text-inverse-fg"
              >
                Use in Chat
              </a>
              <button
                type="button"
                disabled={savingPrompt}
                onClick={() => onEdit(prompt.id)}
                className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover"
              >
                Edit
              </button>
              <ConfirmButton
                label="Delete"
                confirmLabel={`Delete prompt ${prompt.title}?`}
                consequence="Deletes this Prompt Library entry. Undo is available briefly afterwards."
                onConfirm={() => onDeletePrompt(prompt)}
                className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover disabled:opacity-50"
              />
            </div>
          </article>
        ))}
      </div>

      <PromptForm
        editingId={editingId}
        title={title}
        body={body}
        systemPrompt={systemPrompt}
        onTitleChange={setTitle}
        onBodyChange={setBody}
        onSystemPromptChange={setSystemPrompt}
        savingPrompt={savingPrompt}
        formError={formError}
        mutationError={mutationError}
        savePending={saveMutation.isPending}
        formDirty={formDirty}
        onSubmit={onSubmit}
        onReset={resetForm}
      />
    </section>
  );
}

function PromptForm({
  editingId,
  title,
  body,
  systemPrompt,
  onTitleChange,
  onBodyChange,
  onSystemPromptChange,
  savingPrompt,
  formError,
  mutationError,
  savePending,
  formDirty,
  onSubmit,
  onReset,
}: {
  editingId: string | null;
  title: string;
  body: string;
  systemPrompt: string;
  onTitleChange: (value: string) => void;
  onBodyChange: (value: string) => void;
  onSystemPromptChange: (value: string) => void;
  savingPrompt: boolean;
  formError: string | null;
  mutationError: string | null;
  savePending: boolean;
  formDirty: boolean;
  onSubmit: (event: FormEvent<HTMLFormElement>) => void;
  onReset: () => void;
}) {
  return (
    <form onSubmit={onSubmit} className="mt-8 rounded-lg border border-line bg-surface p-4">
      <h3 className="font-medium">{editingId === null ? "Create a prompt" : "Edit prompt"}</h3>
      <div className="mt-3 grid gap-3">
        <Field label="Title">
          <input
            disabled={savingPrompt}
            value={title}
            onChange={(event) => onTitleChange(event.target.value)}
            placeholder="Terse answers"
            className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
          />
        </Field>
        <Field label="Body">
          <textarea
            disabled={savingPrompt}
            value={body}
            onChange={(event) => onBodyChange(event.target.value)}
            rows={3}
            placeholder="Answer briefly and plainly."
            className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
          />
        </Field>
        <Field label="System prompt (optional)">
          <textarea
            disabled={savingPrompt}
            value={systemPrompt}
            onChange={(event) => onSystemPromptChange(event.target.value)}
            rows={2}
            placeholder="You are a concise assistant."
            className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
          />
        </Field>
      </div>
      {formError !== null ? (
        <p className="mt-3 text-sm text-err" role="alert">
          {formError}
        </p>
      ) : null}
      {mutationError !== null ? (
        <p className="mt-3 text-sm text-err" role="alert">
          {mutationError}
        </p>
      ) : null}
      <div className="mt-4 flex gap-2">
        <button
          type="submit"
          disabled={savePending || !formDirty}
          className="rounded-md bg-inverse px-3 py-1.5 text-sm font-medium text-inverse-fg disabled:opacity-50"
        >
          {savePending ? "Saving…" : editingId === null ? "Create prompt" : "Save prompt"}
        </button>
        {editingId !== null ? (
          <button
            type="button"
            disabled={savingPrompt}
            onClick={onReset}
            className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover"
          >
            Cancel edit
          </button>
        ) : null}
      </div>
      <p className="mt-2 text-xs text-faint">
        Changes apply to new messages; sent chats are unchanged.
      </p>
    </form>
  );
}
