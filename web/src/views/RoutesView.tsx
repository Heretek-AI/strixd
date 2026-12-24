import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import { createRoute, getRoutes } from "../api";
import { errorMessage } from "../lib/errors";
import { parseRecipeIds } from "../lib/format";
import { clearToken, hasStoredToken, saveToken } from "../lib/token";
import { ConfirmButton } from "../ui/ConfirmButton";
import { EmptyState } from "../ui/EmptyState";
import { QueryError } from "./QueryError";

function snippetCopies(origin: string): { label: string; text: string }[] {
  const openAi = [
    `curl ${origin}/v1/chat/completions \\`,
    `  -H "Authorization: Bearer $STRIXD_API_KEY" \\`,
    `  -H "Content-Type: application/json" \\`,
    `  -d '{"model":"<Assignment name>","messages":[{"role":"user","content":"Hello"}]}'`,
  ].join("\n");
  const anthropic = [
    `curl ${origin}/v1/messages \\`,
    `  -H "Authorization: Bearer $STRIXD_API_KEY" \\`,
    `  -H "x-api-key: $STRIXD_API_KEY" \\`,
    `  -H "anthropic-version: 2023-06-01" \\`,
    `  -H "Content-Type: application/json" \\`,
    `  -d '{"model":"<Assignment name>","max_tokens":256,"messages":[{"role":"user","content":"Hello"}]}'`,
  ].join("\n");
  return [
    { label: "OpenAI", text: openAi },
    { label: "Anthropic", text: anthropic },
  ];
}

export function RoutesView() {
  const queryClient = useQueryClient();
  const routesQuery = useQuery({ queryKey: ["routes"], queryFn: getRoutes });
  const [alias, setAlias] = useState("");
  const [recipeIdsInput, setRecipeIdsInput] = useState("");
  const [tuneRefInput, setTuneRefInput] = useState("");
  const [formError, setFormError] = useState<string | null>(null);
  const [tokenInput, setTokenInput] = useState("");
  const [tokenStored, setTokenStored] = useState<boolean>(() => hasStoredToken());
  const [tokenError, setTokenError] = useState<string | null>(null);
  const [copiedLabel, setCopiedLabel] = useState<string | null>(null);
  const origin = typeof window !== "undefined" ? window.location.origin : "http://127.0.0.1:8080";

  const createRouteMutation = useMutation({
    mutationFn: createRoute,
    onSuccess: async () => {
      setAlias("");
      setRecipeIdsInput("");
      setTuneRefInput("");
      setFormError(null);
      await queryClient.invalidateQueries({ queryKey: ["routes"] });
    },
  });

  function onCreateRoute(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    // Block pending submissions even when implicit submission
    // (Enter) reaches the handler without clicking the button.
    if (createRouteMutation.isPending) {
      return;
    }
    const trimmedAlias = alias.trim();
    const recipeIds = parseRecipeIds(recipeIdsInput);
    if (trimmedAlias.length === 0) {
      setFormError("Alias must not be empty.");
      return;
    }
    if (recipeIds.length === 0) {
      setFormError("Enter at least one Recipe id.");
      return;
    }
    setFormError(null);
    const trimmedTuneRef = tuneRefInput.trim();
    createRouteMutation.mutate({
      alias: trimmedAlias,
      recipe_ids: recipeIds,
      ...(trimmedTuneRef.length > 0 ? { tune_ref: trimmedTuneRef } : {}),
    });
  }

  async function onSaveToken() {
    if (tokenInput.trim().length > 0 && !saveToken(tokenInput)) {
      setTokenError("Token rejected: use printable ASCII without spaces.");
      return;
    }
    setTokenError(null);
    setTokenStored(hasStoredToken());
    setTokenInput("");
    // Refresh authenticated queries so a saved token takes effect
    // immediately (routes/doctor/slots/recipes/runners/downloads).
    await queryClient.invalidateQueries();
  }

  async function onClearToken() {
    clearToken();
    setTokenError(null);
    setTokenStored(hasStoredToken());
    setTokenInput("");
    await queryClient.invalidateQueries();
  }

  async function onCopy(text: string, label: string) {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedLabel(label);
    } catch {
      setCopiedLabel(null);
    }
  }

  const mutationError = createRouteMutation.isError
    ? errorMessage(createRouteMutation.error)
    : null;

  const routeFormValid = alias.trim().length > 0 && parseRecipeIds(recipeIdsInput).length > 0;

  return (
    <section aria-label="Routes and API">
      <h2 className="text-xl font-semibold">Routes &amp; API</h2>
      <p className="mt-1 text-sm text-zinc-400">
        A Route is a stable model alias on the gateway that names one Assignment — the persistent
        binding to the Recipe it runs.
      </p>

      {routesQuery.isPending ? <p className="mt-6 text-sm text-zinc-400">Loading Routes…</p> : null}
      {routesQuery.isError ? (
        <div className="mt-6">
          <QueryError
            message={errorMessage(routesQuery.error)}
            onRetry={() => routesQuery.refetch()}
          />
        </div>
      ) : null}
      {routesQuery.data !== undefined && routesQuery.data.length === 0 ? (
        <EmptyState
          title="No Routes yet."
          detail="Create one below — requests use the Route alias as the model name."
          className="mt-6"
        />
      ) : null}
      {routesQuery.data !== undefined && routesQuery.data.length > 0 ? (
        <div className="mt-6 overflow-x-auto rounded-lg border border-zinc-800">
          <table className="w-full text-left text-sm">
            <thead className="bg-zinc-900 text-zinc-400">
              <tr>
                <th scope="col" className="px-4 py-2 font-medium">
                  Alias
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Assignment
                </th>
                <th scope="col" className="px-4 py-2 font-medium">
                  Recipe id
                </th>
              </tr>
            </thead>
            <tbody>
              {routesQuery.data.map((route) => (
                <tr key={route.alias} className="border-t border-zinc-800">
                  <td className="px-4 py-2 font-medium text-zinc-100">{route.alias}</td>
                  <td className="px-4 py-2 text-zinc-300">{route.assignment_name}</td>
                  <td className="px-4 py-2 text-zinc-300">{route.recipe_id ?? "—"}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : null}

      <form
        onSubmit={onCreateRoute}
        className="mt-8 rounded-lg border border-zinc-800 bg-zinc-900 p-4"
      >
        <h3 className="font-medium">Create a Route</h3>
        <div className="mt-3 grid gap-3 md:grid-cols-2">
          <label className="block text-sm">
            <span className="text-zinc-400">Alias</span>
            <input
              value={alias}
              onChange={(event) => setAlias(event.target.value)}
              placeholder="fast-chat"
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <label className="block text-sm">
            <span className="text-zinc-400">Recipe ids (comma-separated)</span>
            <input
              value={recipeIdsInput}
              onChange={(event) => setRecipeIdsInput(event.target.value)}
              placeholder="recipe-a, recipe-b"
              className="mt-1 w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <label className="block text-sm">
            <span className="text-zinc-400">Tune id (optional)</span>
            <input
              value={tuneRefInput}
              onChange={(event) => setTuneRefInput(event.target.value)}
              placeholder="recipe-derived-tune"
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
        <div className="mt-4">
          <ConfirmButton
            label={createRouteMutation.isPending ? "Creating…" : "Create Route"}
            confirmLabel={`Create Route ${alias.trim()}?`}
            consequence={`Requests to ${alias.trim()} will go to ${parseRecipeIds(recipeIdsInput).join(", ")}.`}
            disabled={createRouteMutation.isPending}
            variant="primary"
            submitWhenArmed={routeFormValid}
            className="rounded-md bg-zinc-100 px-3 py-1.5 text-sm font-medium text-zinc-900 disabled:opacity-50"
            cancelClassName="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
          />
        </div>
      </form>

      <div className="mt-8 rounded-lg border border-zinc-800 bg-zinc-900 p-4">
        <h3 className="font-medium">API keys</h3>
        <p className="mt-1 text-sm text-zinc-400">
          On a loopback bind no key is needed. When the gateway requires one, paste your bearer
          token here: it is stored only in this browser (`localStorage` key `strixd-token`) and sent
          as an `Authorization: Bearer` header on management requests — including the Dashboard
          telemetry stream, which is fetched with the same header.
        </p>
        {tokenError !== null ? (
          <p className="mt-2 text-sm text-red-300" role="alert">
            {tokenError}
          </p>
        ) : null}
        <p className="mt-2 text-sm text-zinc-300">
          {tokenStored
            ? "A bearer token is stored in this browser."
            : "No bearer token is stored in this browser."}
        </p>
        <div className="mt-3 flex flex-wrap gap-2">
          <label className="block flex-1 text-sm">
            <span className="sr-only">Bearer token</span>
            <input
              type="password"
              value={tokenInput}
              onChange={(event) => setTokenInput(event.target.value)}
              placeholder="Bearer token"
              autoComplete="off"
              className="w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100"
            />
          </label>
          <button
            type="button"
            onClick={onSaveToken}
            className="rounded-md bg-zinc-100 px-3 py-2 text-sm font-medium text-zinc-900"
          >
            Save token
          </button>
          <ConfirmButton
            label="Clear token"
            confirmLabel="Clear the UI token?"
            consequence="Removes the bearer token from this browser (localStorage key strixd-token); you will need it again to manage a gateway that requires one."
            onConfirm={() => void onClearToken()}
            className="rounded-md bg-zinc-800 px-3 py-2 text-sm text-zinc-200 hover:bg-zinc-700"
          />
        </div>
      </div>

      <div className="mt-8 grid gap-4 lg:grid-cols-2">
        {snippetCopies(origin).map((snippet) => (
          <div key={snippet.label} className="rounded-lg border border-zinc-800 bg-zinc-900 p-4">
            <div className="flex items-center justify-between gap-2">
              <h3 className="font-medium">{snippet.label} snippet</h3>
              <button
                type="button"
                onClick={() => onCopy(snippet.text, snippet.label)}
                className="rounded-md bg-zinc-800 px-3 py-1.5 text-sm text-zinc-200 hover:bg-zinc-700"
              >
                {copiedLabel === snippet.label ? "Copied" : "Copy"}
              </button>
            </div>
            <pre className="mt-3 overflow-x-auto rounded-md bg-zinc-950 p-3 font-mono text-xs text-zinc-300">
              {snippet.text}
            </pre>
          </div>
        ))}
      </div>
    </section>
  );
}
