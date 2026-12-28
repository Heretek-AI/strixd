import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import {
  type ApiKeyRecord,
  type ConnectRoute,
  createRoute,
  deleteKey,
  getConnect,
  getRoutes,
  getSettingsStatus,
  listKeys,
} from "../api";
import { copyText } from "../lib/clipboard";
import { enqueueDeferredDelete, removeFromQueryList } from "../lib/deferredDelete";
import { errorMessage } from "../lib/errors";
import { parseRecipeIds } from "../lib/format";
import { clearToken, hasStoredToken, saveToken } from "../lib/token";
import { ConfirmButton } from "../ui/ConfirmButton";
import { EmptyState } from "../ui/EmptyState";
import { Table } from "../ui/Table";
import { QueryError } from "./QueryError";

/// Generic snippets shown before any Route exists (or when the
/// connect payload has no routes): once Routes exist the gateway's
/// `/api/v1/connect` builds per-model snippets from the live catalog.
function fallbackSnippets(origin: string): { id: string; label: string; text: string }[] {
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
    { id: "openai", label: "OpenAI", text: openAi },
    { id: "anthropic", label: "Anthropic", text: anthropic },
  ];
}

function RouteConnectCard({
  route,
  copiedKey,
  onCopy,
}: {
  route: ConnectRoute;
  copiedKey: string | null;
  onCopy: (text: string, key: string) => void;
}) {
  return (
    <article className="min-w-0 rounded-lg border border-line bg-surface p-4">
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <h4 className="font-medium text-fg">{route.alias}</h4>
        <span className="text-xs text-faint">
          {route.task ?? "unresolved"} · {route.engine ?? "unknown engine"}
        </span>
      </div>
      <dl className="mt-2 grid gap-1 text-xs text-fg-3">
        <div className="flex flex-wrap gap-2">
          <dt className="text-faint">OpenAI base URL</dt>
          <dd className="break-all font-mono">{route.openai_base_url}</dd>
        </div>
        <div className="flex flex-wrap gap-2">
          <dt className="text-faint">Anthropic base URL</dt>
          <dd className="break-all font-mono">{route.anthropic_base_url}</dd>
        </div>
        <div className="flex flex-wrap gap-2">
          <dt className="text-faint">Model id</dt>
          <dd className="break-all font-mono">{route.alias}</dd>
        </div>
      </dl>
      <div className="mt-3 grid gap-3">
        {route.snippets.map((snippet) => {
          const key = `${route.alias}:${snippet.id}`;
          return (
            <div key={snippet.id} className="min-w-0 rounded-md border border-line bg-bg p-3">
              <div className="flex items-center justify-between gap-2">
                <h5 className="text-sm font-medium text-fg-2">{snippet.label}</h5>
                <button
                  type="button"
                  onClick={() => onCopy(snippet.text, key)}
                  className="rounded-md bg-raised px-3 py-1 text-xs text-fg-2 hover:bg-hover"
                >
                  {copiedKey === key ? "Copied" : "Copy"}
                </button>
              </div>
              <pre className="mt-2 max-w-full min-w-0 overflow-x-auto font-mono text-xs text-fg-3">
                {snippet.text}
              </pre>
            </div>
          );
        })}
      </div>
    </article>
  );
}

/// Settings status contract (PB-05/PB-06, MB-06): ports, restart flag and
/// secret-presence booleans only — the gateway never returns secret values.
function SettingsStatusPanel() {
  const statusQuery = useQuery({
    queryKey: ["settingsStatus"],
    queryFn: getSettingsStatus,
    retry: false,
  });
  const status = statusQuery.data;
  return (
    <section
      className="mt-8 rounded-lg border border-line bg-surface p-4"
      aria-label="Settings status"
    >
      <h3 className="font-medium">Settings status</h3>
      <p className="mt-1 text-sm text-mute">
        Running versus configured port and secret-presence state. Secret values are never returned
        here — only whether a UI token or API key is configured.
      </p>
      {statusQuery.isPending ? (
        <p className="mt-3 text-sm text-mute">Loading settings status…</p>
      ) : null}
      {statusQuery.isError ? (
        <p className="mt-3 text-sm text-fg-3">
          Settings status unavailable — is the config file path configured?
        </p>
      ) : null}
      {status !== undefined ? (
        <dl className="mt-3 grid gap-2 text-sm sm:grid-cols-2">
          <div className="flex gap-2">
            <dt className="text-faint">Config path</dt>
            <dd className="break-all font-mono text-xs text-fg-3">
              {status.config_path ?? "built-in defaults"}
            </dd>
          </div>
          <div className="flex gap-2">
            <dt className="text-faint">Running port</dt>
            <dd className="text-fg-2">{status.running_port}</dd>
          </div>
          <div className="flex gap-2">
            <dt className="text-faint">Configured port</dt>
            <dd className="text-fg-2">
              {status.configured_port === null ? "unknown" : status.configured_port}
            </dd>
          </div>
          <div className="flex gap-2">
            <dt className="text-faint">Restart required</dt>
            <dd className="text-fg-2">{status.restart_required ? "yes" : "no"}</dd>
          </div>
          <div className="flex gap-2">
            <dt className="text-faint">UI token</dt>
            <dd className="text-fg-2">{status.secrets.ui_token_set ? "set" : "not set"}</dd>
          </div>
          <div className="flex gap-2">
            <dt className="text-faint">API key</dt>
            <dd className="text-fg-2">{status.secrets.api_key_set ? "set" : "not set"}</dd>
          </div>
        </dl>
      ) : null}
    </section>
  );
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
  const connectQuery = useQuery({
    queryKey: ["connect", origin],
    queryFn: () => getConnect(origin),
  });

  const createRouteMutation = useMutation({
    mutationFn: createRoute,
    onSuccess: async () => {
      setAlias("");
      setRecipeIdsInput("");
      setTuneRefInput("");
      setFormError(null);
      await queryClient.invalidateQueries({ queryKey: ["routes"] });
      await queryClient.invalidateQueries({ queryKey: ["connect"] });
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
    const ok = await copyText(text);
    setCopiedLabel(ok ? label : null);
  }

  const mutationError = createRouteMutation.isError
    ? errorMessage(createRouteMutation.error)
    : null;

  const routeFormValid = alias.trim().length > 0 && parseRecipeIds(recipeIdsInput).length > 0;
  const connectRoutes = connectQuery.data?.routes ?? [];
  const hasConnectRoutes = connectRoutes.length > 0;

  return (
    <section aria-label="Routes and API">
      <h2 className="text-xl font-semibold">Routes &amp; API</h2>
      <p className="mt-1 text-sm text-mute">
        A Route is a stable model alias on the gateway that names one Assignment — the persistent
        binding to the Recipe it runs.
      </p>

      {routesQuery.isPending ? <p className="mt-6 text-sm text-mute">Loading Routes…</p> : null}
      {routesQuery.isError ? (
        <div className="mt-6">
          <QueryError error={routesQuery.error} onRetry={() => routesQuery.refetch()} />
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
        <Table
          wrapperClassName="mt-6"
          rows={routesQuery.data ?? []}
          keyOf={(route) => route.alias}
          columns={[
            {
              key: "alias",
              header: "Alias",
              cellClassName: "font-medium text-fg",
              render: (route) => route.alias,
            },
            {
              key: "assignment",
              header: "Assignment",
              cellClassName: "text-fg-3",
              render: (route) => route.assignment_name,
            },
            {
              key: "recipe-id",
              header: "Recipe id",
              cellClassName: "text-fg-3",
              render: (route) => route.recipe_id ?? "—",
            },
          ]}
        />
      ) : null}

      <form onSubmit={onCreateRoute} className="mt-8 rounded-lg border border-line bg-surface p-4">
        <h3 className="font-medium">Create a Route</h3>
        <div className="mt-3 grid gap-3 md:grid-cols-2">
          <label className="block text-sm">
            <span className="text-mute">Alias</span>
            <input
              value={alias}
              onChange={(event) => setAlias(event.target.value)}
              placeholder="fast-chat"
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
            />
          </label>
          <label className="block text-sm">
            <span className="text-mute">Recipe ids (comma-separated)</span>
            <input
              value={recipeIdsInput}
              onChange={(event) => setRecipeIdsInput(event.target.value)}
              placeholder="recipe-a, recipe-b"
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
            />
          </label>
          <label className="block text-sm">
            <span className="text-mute">Tune id (optional)</span>
            <input
              value={tuneRefInput}
              onChange={(event) => setTuneRefInput(event.target.value)}
              placeholder="recipe-derived-tune"
              className="mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
            />
          </label>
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
        <div className="mt-4">
          <ConfirmButton
            label={createRouteMutation.isPending ? "Creating…" : "Create Route"}
            confirmLabel={`Create Route ${alias.trim()}?`}
            consequence={`Requests to ${alias.trim()} will go to ${parseRecipeIds(recipeIdsInput).join(", ")}.`}
            disabled={createRouteMutation.isPending}
            variant="primary"
            submitWhenArmed={routeFormValid}
            className="rounded-md bg-inverse px-3 py-1.5 text-sm font-medium text-inverse-fg disabled:opacity-50"
            cancelClassName="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover"
          />
        </div>
      </form>

      <div className="mt-8 rounded-lg border border-line bg-surface p-4">
        <h3 className="font-medium">API keys</h3>
        <p className="mt-1 text-sm text-mute">
          On a loopback bind no key is needed. When the gateway requires one, paste your bearer
          token here: it is stored only in this browser (`localStorage` key `strixd-token`) and sent
          as an `Authorization: Bearer` header on management requests — including the Dashboard
          telemetry stream, which is fetched with the same header.
        </p>
        {tokenError !== null ? (
          <p className="mt-2 text-sm text-err" role="alert">
            {tokenError}
          </p>
        ) : null}
        <p className="mt-2 text-sm text-fg-3">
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
              className="w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg"
            />
          </label>
          <button
            type="button"
            onClick={onSaveToken}
            className="rounded-md bg-inverse px-3 py-2 text-sm font-medium text-inverse-fg"
          >
            Save token
          </button>
          <ConfirmButton
            label="Clear token"
            confirmLabel="Clear the UI token?"
            consequence="Removes the bearer token from this browser (localStorage key strixd-token); you will need it again to manage a gateway that requires one."
            onConfirm={() => void onClearToken()}
            className="rounded-md bg-raised px-3 py-2 text-sm text-fg-2 hover:bg-hover"
          />
        </div>
      </div>

      <ApiKeysPanel />
      <SettingsStatusPanel />

      <section className="mt-8 min-w-0" aria-label="Connect snippets">
        <h3 className="font-medium">Connect snippets</h3>
        <p className="mt-1 text-sm text-mute">
          Copyable OpenAI, Anthropic and curl examples generated per Route from the live catalog.
          Snippets reference <code className="font-mono text-xs">$STRIXD_API_KEY</code> and never
          embed a credential.
        </p>
        {connectQuery.isPending ? (
          <p className="mt-3 text-sm text-mute">Loading Connect snippets…</p>
        ) : null}
        {connectQuery.isError ? (
          <p className="mt-3 text-sm text-fg-3">
            Dynamic snippets unavailable — showing generic endpoint examples.
          </p>
        ) : null}
        {hasConnectRoutes ? (
          <div className="mt-3 grid min-w-0 grid-cols-1 gap-4 lg:grid-cols-2">
            {connectRoutes.map((route) => (
              <RouteConnectCard
                key={route.alias}
                route={route}
                copiedKey={copiedLabel}
                onCopy={(text, key) => void onCopy(text, key)}
              />
            ))}
          </div>
        ) : (
          <div className="mt-3 grid min-w-0 grid-cols-1 gap-4 lg:grid-cols-2">
            {fallbackSnippets(origin).map((snippet) => (
              <div
                key={snippet.id}
                className="min-w-0 rounded-lg border border-line bg-surface p-4"
              >
                <div className="flex items-center justify-between gap-2">
                  <h4 className="font-medium">{snippet.label} snippet</h4>
                  <button
                    type="button"
                    onClick={() => void onCopy(snippet.text, snippet.id)}
                    className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover"
                  >
                    {copiedLabel === snippet.id ? "Copied" : "Copy"}
                  </button>
                </div>
                <pre className="mt-3 max-w-full min-w-0 overflow-x-auto rounded-md bg-bg p-3 font-mono text-xs text-fg-3">
                  {snippet.text}
                </pre>
              </div>
            ))}
          </div>
        )}
      </section>
    </section>
  );
}

/// Store-backed API keys (W2-10/#166): rows are shown by
/// fingerprint only (secrets are never listed). Deletes are
/// deferred behind an Undo toast — the row drops
/// optimistically and the DELETE commits only when the toast
/// settles without Undo (a key's secret could never be
/// recreated by an immediate delete).
function ApiKeysPanel() {
  const queryClient = useQueryClient();
  const keysQuery = useQuery({ queryKey: ["keys"], queryFn: listKeys });

  function onDeleteKey(key: ApiKeyRecord) {
    removeFromQueryList<ApiKeyRecord>(queryClient, ["keys"], key.id);
    enqueueDeferredDelete({
      message: `Deleted API key "${key.label}"`,
      commit: async () => {
        await deleteKey(key.id);
        await queryClient.invalidateQueries({ queryKey: ["keys"] });
      },
      onRestored: async () => {
        await queryClient.invalidateQueries({ queryKey: ["keys"] });
      },
    });
  }

  return (
    <div className="mt-8 rounded-lg border border-line bg-surface p-4">
      <h3 className="font-medium">Store-backed API keys</h3>
      <p className="mt-1 text-sm text-mute">
        Keys minted by the gateway (shown by fingerprint only — secrets are never listed). Deleting
        a key revokes it immediately once the delete commits; Undo is available briefly afterwards.
      </p>
      {keysQuery.isPending ? <p className="mt-3 text-sm text-mute">Loading API keys…</p> : null}
      {keysQuery.isError ? (
        <div className="mt-3">
          <QueryError error={keysQuery.error} onRetry={() => keysQuery.refetch()} />
        </div>
      ) : null}
      {keysQuery.data !== undefined && keysQuery.data.length === 0 ? (
        <p className="mt-3 text-sm text-fg-3">No store-backed API keys.</p>
      ) : null}
      {keysQuery.data !== undefined && keysQuery.data.length > 0 ? (
        <Table
          wrapperClassName="mt-3"
          rows={keysQuery.data ?? []}
          keyOf={(key) => key.id}
          columns={[
            {
              key: "label",
              header: "Label",
              cellClassName: "font-medium text-fg",
              render: (key) => key.label,
            },
            {
              key: "scopes",
              header: "Scopes",
              cellClassName: "text-fg-3",
              render: (key) => key.scopes,
            },
            {
              key: "fingerprint",
              header: "Fingerprint",
              cellClassName: "font-mono text-xs break-all text-fg-3",
              render: (key) => key.fingerprint,
            },
            {
              key: "state",
              header: "State",
              cellClassName: "text-fg-3",
              render: (key) => (key.disabled ? "Disabled" : "Active"),
            },
            {
              key: "delete",
              header: "Delete",
              render: (key) => (
                <ConfirmButton
                  label="Delete"
                  confirmLabel={`Delete API key ${key.label}?`}
                  consequence="Deletes this API key and revokes its live streams. Undo is available briefly afterwards."
                  onConfirm={() => onDeleteKey(key)}
                  className="rounded-md bg-raised px-3 py-1.5 text-sm text-fg-2 hover:bg-hover"
                />
              ),
            },
          ]}
        />
      ) : null}
    </div>
  );
}
