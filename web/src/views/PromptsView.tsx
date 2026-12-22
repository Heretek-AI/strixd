import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import { createPrompt, deletePrompt, getPrompt, listPrompts, updatePrompt } from "../api";
import { promptHref } from "../app/links";
import { errorMessage } from "../lib/errors";
import { previewText } from "./ChatView";
import { QueryError } from "./QueryError";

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
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);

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

  const deleteMutation = useMutation({
    mutationFn: (id: string) => deletePrompt(id),
    onSuccess: async () => {
      setConfirmDeleteId(null);
      await queryClient.invalidateQueries({ queryKey: ["prompts"] });
    },
  });

  const savingPrompt = saveMutation.isPending;

  function resetForm() {
    setEditingId(null);
    setTitle("");
    setBody("");
    setSystemPrompt("");
    setFormError(null);
  }

  async function onEdit(id: string) {
    setFormError(null);
    try {
      const prompt = await getPrompt(id);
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
  const mutationError = saveMutation.isError
    ? errorMessage(saveMutation.error)
    : deleteMutation.isError
      ? errorMessage(deleteMutation.error)
      : null;

  return (
    <section aria-label="Prompt Library">
      <h2 className="text-xl font-semibold">Prompt Library</h2>
      <p className="mt-1 text-sm text-zinc-400">
        Reusable templates: the body is the prompt text, and the optional system prompt is applied
        as the system message when an entry is used in Chat.
      </p>

      {promptsQuery.isPending ? (
        <p className="mt-6 text-sm text-zinc-400">Loading prompts…</p>
      ) : null}
      {promptsQuery.isError ? (
        <div className="mt-6">
          <QueryError
            message={errorMessage(promptsQuery.error)}
            onRetry={() => promptsQuery.refetch()}
          />
        </div>
      ) : null}
      {promptsQuery.data !== undefined && prompts.length === 0 ? (
        <p className="mt-6 text-sm text-zinc-400">No prompts yet. Create one below.</p>
      ) : null}

      <div className="mt-6 grid gap-4 md:grid-cols-2">
        {prompts.map((prompt) => (
          <article key={prompt.id} className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
            <h3 className="font-medium text-zinc-100">{prompt.title}</h3>
            <p className="mt-2 text-sm whitespace-pre-wrap text-zinc-300">
              {previewText(prompt.body, 160)}
            </p>
            {prompt.system_prompt !== null && prompt.system_prompt.length > 0 ? (
              <p className="mt-2 text-xs whitespace-pre-wrap text-zinc-500">
                System: {previewText(prompt.system_prompt, 120)}
              </p>
            ) : null}
            <div className="mt-3 flex flex-wrap gap-2">
              <a
                href={promptHref(prompt.id)}
                className="rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900"
              >
                Use in Chat
              </a>
              <button
                type="button"
                disabled={savingPrompt}
                onClick={() => onEdit(prompt.id)}
                className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
              >
                Edit
              </button>
              {confirmDeleteId === prompt.id ? (
                <>
                  <button
                    type="button"
                    disabled={deleteMutation.isPending}
                    onClick={() => deleteMutation.mutate(prompt.id)}
                    className="rounded-md bg-red-900 px-3 py-1.5 text-sm font-medium text-red-100 hover:bg-red-800 disabled:opacity-50"
                  >
                    Confirm delete
                  </button>
                  <button
                    type="button"
                    onClick={() => setConfirmDeleteId(null)}
                    className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
                  >
                    Cancel
                  </button>
                </>
              ) : (
                <button
                  type="button"
                  onClick={() => setConfirmDeleteId(prompt.id)}
                  className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
                >
                  Delete
                </button>
              )}
            </div>
          </article>
        ))}
      </div>

      <form onSubmit={onSubmit} className="mt-8 rounded-lg border border-zinc-800 bg-zinc-900 p-4">
        <h3 className="font-medium">{editingId === null ? "Create a prompt" : "Edit prompt"}</h3>
        <div className="mt-3 grid gap-3">
          <label className="block text-sm">
            <span className="text-zinc-400">Title</span>
            <input
              disabled={savingPrompt}
              value={title}
              onChange={(event) => setTitle(event.target.value)}
              placeholder="Terse answers"
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <label className="block text-sm">
            <span className="text-zinc-400">Body</span>
            <textarea
              disabled={savingPrompt}
              value={body}
              onChange={(event) => setBody(event.target.value)}
              rows={3}
              placeholder="Answer briefly and plainly."
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <label className="block text-sm">
            <span className="text-zinc-400">System prompt (optional)</span>
            <textarea
              disabled={savingPrompt}
              value={systemPrompt}
              onChange={(event) => setSystemPrompt(event.target.value)}
              rows={2}
              placeholder="You are a concise assistant."
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
        </div>
        {formError !== null ? (
          <p className="mt-3 text-sm text-red-300" role="alert">
            {formError}
          </p>
        ) : null}
        {mutationError !== null ? (
          <p className="mt-3 text-sm text-red-300" role="alert">
            {mutationError}
          </p>
        ) : null}
        <div className="mt-4 flex gap-2">
          <button
            type="submit"
            disabled={saveMutation.isPending}
            className="rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900 disabled:opacity-50"
          >
            {saveMutation.isPending
              ? "Saving…"
              : editingId === null
                ? "Create prompt"
                : "Save prompt"}
          </button>
          {editingId !== null ? (
            <button
              type="button"
              disabled={savingPrompt}
              onClick={resetForm}
              className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
            >
              Cancel edit
            </button>
          ) : null}
        </div>
      </form>
    </section>
  );
}
