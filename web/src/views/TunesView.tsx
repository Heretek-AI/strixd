import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useEffect, useState } from "react";
import { getTunes, restoreTune, type TuneDocument, type TuneSnapshot, updateTune } from "../api";
import { errorMessage } from "../lib/errors";
import { Banner } from "../ui/Banner";
import { Button } from "../ui/Button";
import { ConfirmButton } from "../ui/ConfirmButton";
import { EmptyState } from "../ui/EmptyState";
import { Field } from "../ui/Field";
import { QueryError } from "./QueryError";

/// Local edit-form state for one tune (W2-09). `extraArgsText`
/// is the raw text the operator typed (one arg per line); it is
/// parsed only at save/dirty time so half-typed flags never
/// mutate the baseline.
interface TuneDraft {
  contextLength: string;
  extraArgsText: string;
  sentinel: boolean;
  vision: boolean;
  speculation: boolean;
  enableThinking: boolean;
}

export function draftFromDocument(document: TuneDocument): TuneDraft {
  return {
    contextLength: String(document.context_length),
    extraArgsText: document.launch.extra_args.join("\n"),
    sentinel: document.launch.sentinel,
    vision: document.vision,
    speculation: document.speculation,
    enableThinking: document.enable_thinking,
  };
}

export function parseExtraArgs(text: string): string[] {
  return text
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

/// Builds the full replacement document from the draft, keeping
/// identity fields (`schema`/`id`/`name`/`engine`) from the
/// loaded baseline — edits never rename.
export function documentFromDraft(baseline: TuneDocument, draft: TuneDraft): TuneDocument {
  return {
    ...baseline,
    context_length: Number(draft.contextLength),
    launch: {
      extra_args: parseExtraArgs(draft.extraArgsText),
      sentinel: draft.sentinel,
    },
    vision: draft.vision,
    speculation: draft.speculation,
    enable_thinking: draft.enableThinking,
  };
}

/// Dirty check for the tune editor's Save gate (S-55 pattern,
/// Hal0 3962b63 carryover lesson): compares the draft against
/// the loaded baseline document field-by-field. Switching tunes
/// always re-seeds the draft (see `TunesView`), so a staged
/// edit can never leak into the next tune's form.
export function tuneDraftDirty(draft: TuneDraft, baseline: TuneDocument): boolean {
  const next = documentFromDraft(baseline, draft);
  return (
    next.context_length !== baseline.context_length ||
    !sameStrings(next.launch.extra_args, baseline.launch.extra_args) ||
    next.launch.sentinel !== baseline.launch.sentinel ||
    next.vision !== baseline.vision ||
    next.speculation !== baseline.speculation ||
    next.enable_thinking !== baseline.enable_thinking
  );
}

function sameStrings(a: string[], b: string[]): boolean {
  return a.length === b.length && a.every((value, index) => value === b[index]);
}

const INPUT_CLASS = "mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg";

export function TunesView() {
  const queryClient = useQueryClient();
  const tunesQuery = useQuery({ queryKey: ["tunes"], queryFn: getTunes });
  const snapshots = tunesQuery.data ?? [];

  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [draft, setDraft] = useState<TuneDraft | null>(null);
  const [baseline, setBaseline] = useState<TuneDocument | null>(null);
  const [formError, setFormError] = useState<string | null>(null);

  const selected = snapshots.find((snapshot) => snapshot.id === selectedId) ?? null;

  // Keyed reset (Hal0 3962b63): the draft re-seeds ONLY when the
  // selection changes to a different tune (or clears) — never on
  // refetch, so staged edits survive background refetches but
  // can never leak into the next tune's form. The baseline is
  // the document as loaded at seed time (PromptsView pattern).
  const [seededForId, setSeededForId] = useState<string | null>(null);
  useEffect(() => {
    if (selected === null) {
      setDraft(null);
      setBaseline(null);
      setSeededForId(null);
      return;
    }
    if (seededForId !== selected.id) {
      setSeededForId(selected.id);
      setBaseline(selected.active);
      setDraft(draftFromDocument(selected.active));
    }
  }, [selected, seededForId]);

  const saveMutation = useMutation({
    mutationFn: async () => {
      if (baseline === null || draft === null || selected === null) {
        throw new Error("No tune selected.");
      }
      return updateTune(selected.id, documentFromDraft(baseline, draft));
    },
    onSuccess: async (snapshot) => {
      setFormError(null);
      setBaseline(snapshot.active);
      setDraft(draftFromDocument(snapshot.active));
      await queryClient.invalidateQueries({ queryKey: ["tunes"] });
    },
    onError: (error) => {
      setFormError(errorMessage(error));
    },
  });

  const restoreMutation = useMutation({
    mutationFn: (id: string) => restoreTune(id),
    onSuccess: async (snapshot) => {
      setFormError(null);
      setBaseline(snapshot.active);
      setDraft(draftFromDocument(snapshot.active));
      await queryClient.invalidateQueries({ queryKey: ["tunes"] });
    },
    onError: (error) => {
      setFormError(errorMessage(error));
    },
  });

  function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (draft === null || baseline === null) {
      return;
    }
    const contextLength = Number(draft.contextLength);
    if (!Number.isInteger(contextLength) || contextLength <= 0) {
      setFormError("Context length must be a positive whole number.");
      return;
    }
    setFormError(null);
    saveMutation.mutate();
  }

  const dirty = draft !== null && baseline !== null ? tuneDraftDirty(draft, baseline) : false;
  const mutationError =
    saveMutation.isError || restoreMutation.isError
      ? errorMessage(saveMutation.error ?? restoreMutation.error)
      : null;

  return (
    <section aria-label="Tunes">
      <h2 className="text-xl font-semibold">Tunes</h2>
      <p className="mt-1 text-sm text-mute">
        Shipped launch configurations. Editing a built-in Tune stores your values beside the shipped
        default — the shipped values are never overwritten, and Restore brings them back.
      </p>

      {tunesQuery.isPending ? <p className="mt-6 text-sm text-mute">Loading Tunes…</p> : null}
      {tunesQuery.isError ? (
        <div className="mt-6">
          <QueryError error={tunesQuery.error} onRetry={() => tunesQuery.refetch()} />
        </div>
      ) : null}
      {tunesQuery.data !== undefined && snapshots.length === 0 ? (
        <EmptyState
          title="No Tunes in the catalog yet."
          detail="Tunes ship with the recipe catalog; a catalog with none loaded shows here as empty."
          className="mt-6"
        />
      ) : null}

      {snapshots.map((snapshot) => (
        <TuneCard
          key={snapshot.id}
          snapshot={snapshot}
          selected={selectedId === snapshot.id}
          draft={selectedId === snapshot.id ? draft : null}
          baseline={selectedId === snapshot.id ? baseline : null}
          dirty={dirty}
          saving={saveMutation.isPending}
          restoring={restoreMutation.isPending}
          formError={formError}
          mutationError={mutationError}
          onSelect={() => {
            setFormError(null);
            setSelectedId(snapshot.id);
          }}
          onRestore={() => restoreMutation.mutate(snapshot.id)}
          onDraftChange={setDraft}
          onSubmit={onSubmit}
          onCancel={() => {
            setSelectedId(null);
            setSeededForId(null);
            setDraft(null);
            setBaseline(null);
            setFormError(null);
          }}
        />
      ))}
    </section>
  );
}

function TuneCard({
  snapshot,
  selected,
  draft,
  baseline,
  dirty,
  saving,
  restoring,
  formError,
  mutationError,
  onSelect,
  onRestore,
  onDraftChange,
  onSubmit,
  onCancel,
}: {
  snapshot: TuneSnapshot;
  selected: boolean;
  draft: TuneDraft | null;
  baseline: TuneDocument | null;
  dirty: boolean;
  saving: boolean;
  restoring: boolean;
  formError: string | null;
  mutationError: string | null;
  onSelect: () => void;
  onRestore: () => void;
  onDraftChange: (draft: TuneDraft) => void;
  onSubmit: (event: FormEvent<HTMLFormElement>) => void;
  onCancel: () => void;
}) {
  const flagCount = snapshot.active.launch.extra_args.length;
  return (
    <article
      className="mt-4 rounded-lg border border-line bg-surface p-4"
      aria-label={`Tune ${snapshot.id}`}
    >
      <div className="flex flex-wrap items-baseline gap-2">
        <h3 className="font-medium text-fg">{snapshot.id}</h3>
        {snapshot.edited ? (
          <span className="rounded bg-info-subtle px-1.5 py-0.5 text-xs text-info-fg">Edited</span>
        ) : null}
        {snapshot.default_updated ? (
          <span className="rounded bg-warn-subtle px-1.5 py-0.5 text-xs text-warn-fg">
            Default updated
          </span>
        ) : null}
        {snapshot.quarantined !== null ? (
          <span className="rounded bg-err-subtle px-1.5 py-0.5 text-xs text-err-fg">
            Quarantined
          </span>
        ) : null}
      </div>
      <p className="mt-1 text-xs text-faint">
        Seed stamp {snapshot.seed_stamp.slice(0, 12)}
        {snapshot.edited ? " (at edit time)" : " (shipped)"}
      </p>
      {snapshot.quarantined !== null ? (
        <p className="mt-2 text-sm text-err" role="alert">
          Edit refused at load: {snapshot.quarantined}. The shipped values are active.
        </p>
      ) : null}
      <p className="mt-2 text-sm text-fg-3">
        Context {snapshot.active.context_length} · {flagCount} launch flag
        {flagCount === 1 ? "" : "s"}
        {snapshot.active.vision ? " · vision" : ""}
        {snapshot.active.speculation ? " · speculation" : ""}
        {snapshot.active.enable_thinking ? " · thinking" : ""}
      </p>
      <div className="mt-3 flex flex-wrap gap-2">
        <Button variant={selected ? "primary" : "ghost"} onClick={onSelect} aria-pressed={selected}>
          {selected ? "Editing" : "Edit"}
        </Button>
        {snapshot.edited ? (
          <ConfirmButton
            label="Restore shipped"
            confirmLabel={`Restore ${snapshot.id} to the shipped values?`}
            consequence="Removes your edit; the shipped Tune values become active again."
            disabled={restoring}
            onConfirm={onRestore}
            className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover disabled:opacity-50"
          />
        ) : null}
      </div>

      {selected && draft !== null && baseline !== null ? (
        <TuneEditForm
          snapshot={snapshot}
          draft={draft}
          onDraftChange={onDraftChange}
          dirty={dirty}
          saving={saving}
          restoring={restoring}
          formError={formError}
          mutationError={mutationError}
          onSubmit={onSubmit}
          onCancel={onCancel}
        />
      ) : null}
    </article>
  );
}

function TuneEditForm({
  snapshot,
  draft,
  onDraftChange,
  dirty,
  saving,
  restoring,
  formError,
  mutationError,
  onSubmit,
  onCancel,
}: {
  snapshot: TuneSnapshot;
  draft: TuneDraft;
  onDraftChange: (draft: TuneDraft) => void;
  dirty: boolean;
  saving: boolean;
  restoring: boolean;
  formError: string | null;
  mutationError: string | null;
  onSubmit: (event: FormEvent<HTMLFormElement>) => void;
  onCancel: () => void;
}) {
  const pending = saving || restoring;
  return (
    <form onSubmit={onSubmit} className="mt-4 border-t border-line pt-4">
      <h4 className="font-medium">Edit {snapshot.id}</h4>
      {snapshot.default_updated ? (
        <Banner tone="warn" className="mt-3">
          <p>
            A newer shipped default is available. Your edit stays active until you restore or save
            over it — the shipped values were not overwritten.
          </p>
        </Banner>
      ) : null}
      <div className="mt-3 grid gap-3 md:grid-cols-2">
        <Field label="Context length">
          <input
            disabled={pending}
            value={draft.contextLength}
            onChange={(event) => onDraftChange({ ...draft, contextLength: event.target.value })}
            inputMode="numeric"
            className={INPUT_CLASS}
          />
        </Field>
        <Field label="Sentinel probe">
          <select
            disabled={pending}
            value={draft.sentinel ? "on" : "off"}
            onChange={(event) => onDraftChange({ ...draft, sentinel: event.target.value === "on" })}
            className={INPUT_CLASS}
          >
            <option value="off">Off</option>
            <option value="on">On</option>
          </select>
        </Field>
        <Field label="Launch flags (one per line)" className="md:col-span-2">
          <textarea
            disabled={pending}
            value={draft.extraArgsText}
            onChange={(event) => onDraftChange({ ...draft, extraArgsText: event.target.value })}
            rows={3}
            placeholder="--flash-attn on"
            className={INPUT_CLASS}
          />
        </Field>
      </div>
      <fieldset className="mt-3">
        <legend className="text-sm text-mute">Toggles</legend>
        <div className="mt-2 flex flex-wrap gap-4">
          <label className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              disabled={pending}
              checked={draft.vision}
              onChange={(event) => onDraftChange({ ...draft, vision: event.target.checked })}
            />
            Vision
          </label>
          <label className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              disabled={pending}
              checked={draft.speculation}
              onChange={(event) => onDraftChange({ ...draft, speculation: event.target.checked })}
            />
            Speculation
          </label>
          <label className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              disabled={pending}
              checked={draft.enableThinking}
              onChange={(event) =>
                onDraftChange({ ...draft, enableThinking: event.target.checked })
              }
            />
            Enable thinking
          </label>
        </div>
      </fieldset>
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
          disabled={saving || !dirty}
          className="rounded-md bg-inverse px-3 py-1.5 text-sm font-medium text-inverse-fg disabled:opacity-50"
        >
          {saving ? "Saving…" : "Save tune"}
        </button>
        <button
          type="button"
          disabled={pending}
          onClick={onCancel}
          className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover"
        >
          Cancel edit
        </button>
      </div>
      <p className="mt-2 text-xs text-faint">
        Changes apply to new Slot loads; running Slots keep the values they started with. Editing
        back to the shipped values clears the edit stamp.
      </p>
    </form>
  );
}
