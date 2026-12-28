import { useQuery } from "@tanstack/react-query";
import { type FormEvent, type ReactNode, useEffect, useState } from "react";
import {
  type ChatCompletionPlaygroundResult,
  type ConnectEndpoints,
  type DecisionPlaygroundResult,
  type EmbeddingPlaygroundResult,
  editImage,
  generateImages,
  getConnect,
  type ImagePlaygroundItem,
  type ImagePlaygroundResult,
  type RerankPlaygroundResult,
  runChatCompletion,
  runClassify,
  runEmbedding,
  runRerank,
  runSystemOne,
  type SpeechPlaygroundResult,
  streamChatCompletion,
  synthesizeSpeech,
  type TranscriptionPlaygroundResult,
  transcribeAudio,
  translateAudio,
} from "../api";
import { errorMessage } from "../lib/errors";
import { formatBytes } from "../lib/format";
import { isRecord } from "../lib/sse";
import { Banner } from "../ui/Banner";
import { Button } from "../ui/Button";
import { Card } from "../ui/Card";
import { Field } from "../ui/Field";

type ModalityId = "llm" | "embedding" | "rerank" | "tts" | "asr" | "decision" | "image";

const MODALITIES: readonly { id: ModalityId; label: string }[] = [
  { id: "llm", label: "LLM" },
  { id: "embedding", label: "Embedding" },
  { id: "rerank", label: "Reranking" },
  { id: "tts", label: "TTS" },
  { id: "asr", label: "ASR" },
  { id: "decision", label: "Decision" },
  { id: "image", label: "Image" },
];

const INPUT_CLASS = "mt-1 w-full rounded-md border border-line-strong bg-bg px-3 py-2 text-fg";
const TEXTAREA_CLASS = `${INPUT_CLASS} min-h-24 font-mono text-sm`;
const FILE_CLASS = "mt-1 block w-full text-sm text-fg-2";

interface PanelProps {
  model: string;
  endpoints: ConnectEndpoints | undefined;
}

function resolveEndpoint(
  endpoints: ConnectEndpoints | undefined,
  field: keyof ConnectEndpoints,
  fallback: string,
): string {
  const value = endpoints?.[field];
  return typeof value === "string" && value.startsWith("/v1/") ? value : fallback;
}

function usePlaygroundRequest() {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const execute = async (action: () => Promise<void>): Promise<void> => {
    if (pending) {
      return;
    }
    setPending(true);
    setError(null);
    try {
      await action();
    } catch (caught: unknown) {
      setError(errorMessage(caught));
    } finally {
      setPending(false);
    }
  };
  return { pending, error, setError, execute };
}

function RawJson({ value }: { value: unknown }) {
  return (
    <details className="mt-3 text-sm text-fg-3">
      <summary className="cursor-pointer text-xs text-mute">Raw response</summary>
      <pre className="mt-2 overflow-x-auto rounded-sm border border-line bg-bg p-3 font-mono text-xs">
        {JSON.stringify(value, null, 2) ?? "null"}
      </pre>
    </details>
  );
}

function PanelCard({
  title,
  endpoint,
  children,
}: {
  title: string;
  endpoint: string;
  children: ReactNode;
}) {
  return (
    <Card className="mt-4" aria-label={`${title} playground`}>
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <h3 className="font-display text-base font-semibold tracking-[0.08em] text-fg uppercase">
          {title}
        </h3>
        <code className="font-mono text-xs text-mute">POST {endpoint}</code>
      </div>
      {children}
    </Card>
  );
}

function RequestError({ message }: { message: string | null }) {
  if (message === null) {
    return null;
  }
  return (
    <Banner tone="err" className="mt-3">
      {message}
    </Banner>
  );
}

function ModelError(model: string): string | null {
  return model.trim().length === 0 ? "Model or Route alias is required." : null;
}

function LlmPanel({ model, endpoints }: PanelProps) {
  const [prompt, setPrompt] = useState("");
  const [system, setSystem] = useState("");
  const [maxTokens, setMaxTokens] = useState("");
  const [stream, setStream] = useState(false);
  const [result, setResult] = useState<ChatCompletionPlaygroundResult | null>(null);
  const [streamed, setStreamed] = useState<string | null>(null);
  const { pending, error, setError, execute } = usePlaygroundRequest();
  const endpoint = resolveEndpoint(endpoints, "chat_completions", "/v1/chat/completions");

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) {
      return;
    }
    const modelError = ModelError(model);
    if (modelError !== null) {
      setError(modelError);
      return;
    }
    if (prompt.trim().length === 0) {
      setError("Prompt must not be empty.");
      return;
    }
    const trimmedMax = maxTokens.trim();
    const parsedMax = trimmedMax.length > 0 ? Number(trimmedMax) : undefined;
    if (parsedMax !== undefined && (!Number.isFinite(parsedMax) || parsedMax <= 0)) {
      setError("Max tokens must be a positive number.");
      return;
    }
    const trimmedModel = model.trim();
    const messages =
      system.trim().length > 0
        ? [
            { role: "system", content: system },
            { role: "user", content: prompt },
          ]
        : [{ role: "user", content: prompt }];
    await execute(async () => {
      if (stream) {
        setResult(null);
        setStreamed("");
        const content = await streamChatCompletion(
          {
            model: trimmedModel,
            messages,
            ...(parsedMax !== undefined ? { max_tokens: Math.trunc(parsedMax) } : {}),
          },
          { onDelta: (delta) => setStreamed((current) => (current ?? "") + delta) },
        );
        setStreamed(content);
        return;
      }
      setStreamed(null);
      const next = await runChatCompletion({
        model: trimmedModel,
        prompt,
        system,
        ...(parsedMax !== undefined ? { maxTokens: parsedMax } : {}),
      });
      setResult(next);
    });
  }

  return (
    <PanelCard title="LLM" endpoint={endpoint}>
      <form onSubmit={onSubmit} className="mt-3 grid gap-3">
        <Field label="Prompt">
          <textarea
            value={prompt}
            onInput={(event) => setPrompt(event.currentTarget.value)}
            placeholder="Ask the selected Route alias…"
            className={TEXTAREA_CLASS}
          />
        </Field>
        <div className="grid gap-3 md:grid-cols-2">
          <Field label="System prompt (optional)">
            <input
              value={system}
              onInput={(event) => setSystem(event.currentTarget.value)}
              placeholder="Optional system instruction"
              className={INPUT_CLASS}
            />
          </Field>
          <Field label="Max tokens (optional)">
            <input
              type="number"
              min={1}
              value={maxTokens}
              onInput={(event) => setMaxTokens(event.currentTarget.value)}
              placeholder="256"
              className={INPUT_CLASS}
            />
          </Field>
        </div>
        <label className="flex items-center gap-2 text-sm text-fg-3">
          <input
            type="checkbox"
            checked={stream}
            onChange={(event) => setStream(event.target.checked)}
            className="h-4 w-4 accent-blood"
          />
          <span>Stream response</span>
        </label>
        <div>
          <Button type="submit" pending={pending}>
            {pending ? "Sending…" : "Send prompt"}
          </Button>
        </div>
      </form>
      <RequestError message={error} />
      {result !== null ? (
        <div className="mt-4 rounded-sm border border-line bg-bg p-3">
          <p className="label-mono">Response</p>
          <pre className="mt-2 whitespace-pre-wrap font-mono text-sm text-fg-2">
            {result.content.length > 0 ? result.content : "(empty content)"}
          </pre>
          {result.usage !== null ? (
            <p className="mt-2 font-mono text-xs text-fg-3">
              Usage: {JSON.stringify(result.usage)}
            </p>
          ) : null}
        </div>
      ) : null}
      {streamed !== null ? (
        <div className="mt-4 rounded-sm border border-line bg-bg p-3">
          <p className="label-mono">Streamed response</p>
          <pre className="mt-2 whitespace-pre-wrap font-mono text-sm text-fg-2">
            {streamed.length > 0 ? streamed : "(no content yet)"}
          </pre>
        </div>
      ) : null}
      {result !== null ? <RawJson value={result.raw} /> : null}
    </PanelCard>
  );
}

function EmbeddingPanel({ model, endpoints }: PanelProps) {
  const [input, setInput] = useState("");
  const [result, setResult] = useState<EmbeddingPlaygroundResult | null>(null);
  const { pending, error, setError, execute } = usePlaygroundRequest();
  const endpoint = resolveEndpoint(endpoints, "embeddings", "/v1/embeddings");

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) {
      return;
    }
    const modelError = ModelError(model);
    if (modelError !== null) {
      setError(modelError);
      return;
    }
    if (input.trim().length === 0) {
      setError("Embedding input must not be empty.");
      return;
    }
    const trimmedModel = model.trim();
    await execute(async () => {
      setResult(await runEmbedding({ model: trimmedModel, input }));
    });
  }

  return (
    <PanelCard title="Embedding" endpoint={endpoint}>
      <form onSubmit={onSubmit} className="mt-3 grid gap-3">
        <Field label="Text to embed">
          <textarea
            value={input}
            onInput={(event) => setInput(event.currentTarget.value)}
            placeholder="Text to vectorize…"
            className={TEXTAREA_CLASS}
          />
        </Field>
        <div>
          <Button type="submit" pending={pending}>
            {pending ? "Embedding…" : "Generate embedding"}
          </Button>
        </div>
      </form>
      <RequestError message={error} />
      {result !== null ? (
        <div className="mt-4 rounded-sm border border-line bg-bg p-3">
          <p className="label-mono">Vectors</p>
          {result.vectors.length > 0 ? (
            <>
              <p className="mt-2 text-sm text-fg-2">
                {result.vectors.length} vector(s) · {result.vectors[0]?.length ?? 0} dimensions
              </p>
              <pre className="mt-2 overflow-x-auto font-mono text-xs text-fg-3">
                {JSON.stringify(result.vectors[0] ?? [], null, 2)}
              </pre>
            </>
          ) : (
            <p className="mt-2 text-sm text-fg-3">
              No embedding vectors returned; see raw response.
            </p>
          )}
        </div>
      ) : null}
      {result !== null ? <RawJson value={result.raw} /> : null}
    </PanelCard>
  );
}

function RerankPanel({ model, endpoints }: PanelProps) {
  const [query, setQuery] = useState("");
  const [documentsText, setDocumentsText] = useState("");
  const [result, setResult] = useState<RerankPlaygroundResult | null>(null);
  const { pending, error, setError, execute } = usePlaygroundRequest();
  const endpoint = resolveEndpoint(endpoints, "rerank", "/v1/rerank");

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) {
      return;
    }
    const modelError = ModelError(model);
    if (modelError !== null) {
      setError(modelError);
      return;
    }
    if (query.trim().length === 0) {
      setError("Query must not be empty.");
      return;
    }
    const documents = documentsText
      .split("\n")
      .map((line) => line.trim())
      .filter((line) => line.length > 0);
    if (documents.length === 0) {
      setError("Enter at least one document (one per line).");
      return;
    }
    const trimmedModel = model.trim();
    await execute(async () => {
      setResult(await runRerank({ model: trimmedModel, query, documents }));
    });
  }

  return (
    <PanelCard title="Reranking" endpoint={endpoint}>
      <form onSubmit={onSubmit} className="mt-3 grid gap-3">
        <Field label="Query">
          <input
            value={query}
            onInput={(event) => setQuery(event.currentTarget.value)}
            placeholder="What should the documents answer?"
            className={INPUT_CLASS}
          />
        </Field>
        <Field label="Documents (one per line)">
          <textarea
            value={documentsText}
            onInput={(event) => setDocumentsText(event.currentTarget.value)}
            placeholder={"First document\nSecond document"}
            className={TEXTAREA_CLASS}
          />
        </Field>
        <div>
          <Button type="submit" pending={pending}>
            {pending ? "Ranking…" : "Rank documents"}
          </Button>
        </div>
      </form>
      <RequestError message={error} />
      {result !== null ? (
        <div className="mt-4">
          <p className="label-mono">Ranked results</p>
          {result.results.length > 0 ? (
            <ol className="mt-2 grid gap-2">
              {result.results.map((item) => (
                <li
                  key={`${item.index}-${item.document ?? ""}-${item.score ?? ""}`}
                  className="rounded-sm border border-line bg-bg p-3 text-sm"
                >
                  <div className="flex flex-wrap justify-between gap-2 font-mono text-xs text-fg-3">
                    <span>index {item.index}</span>
                    <span>
                      {item.score === null ? "score —" : `score ${item.score.toFixed(4)}`}
                    </span>
                  </div>
                  <p className="mt-1 text-fg-2">
                    {item.document !== null ? item.document : "(no document text)"}
                  </p>
                </li>
              ))}
            </ol>
          ) : (
            <p className="mt-2 text-sm text-fg-3">No ranked results returned; see raw response.</p>
          )}
          <RawJson value={result.raw} />
        </div>
      ) : null}
    </PanelCard>
  );
}

function TtsPanel({ model, endpoints }: PanelProps) {
  const [input, setInput] = useState("");
  const [voice, setVoice] = useState("alloy");
  const [responseFormat, setResponseFormat] = useState("mp3");
  const [result, setResult] = useState<SpeechPlaygroundResult | null>(null);
  const [previewUrl, setPreviewUrl] = useState<string | null>(null);
  const { pending, error, setError, execute } = usePlaygroundRequest();
  const endpoint = resolveEndpoint(endpoints, "audio_speech", "/v1/audio/speech");

  useEffect(() => {
    return () => {
      if (previewUrl !== null && typeof URL.revokeObjectURL === "function") {
        URL.revokeObjectURL(previewUrl);
      }
    };
  }, [previewUrl]);

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) {
      return;
    }
    const modelError = ModelError(model);
    if (modelError !== null) {
      setError(modelError);
      return;
    }
    if (input.trim().length === 0) {
      setError("Speech text must not be empty.");
      return;
    }
    const trimmedModel = model.trim();
    const trimmedVoice = voice.trim();
    await execute(async () => {
      const next = await synthesizeSpeech({
        model: trimmedModel,
        input,
        voice: trimmedVoice.length > 0 ? trimmedVoice : "alloy",
        responseFormat,
      });
      setResult(next);
      setPreviewUrl(
        typeof URL.createObjectURL === "function" ? URL.createObjectURL(next.blob) : null,
      );
    });
  }

  return (
    <PanelCard title="TTS" endpoint={endpoint}>
      <form onSubmit={onSubmit} className="mt-3 grid gap-3">
        <Field label="Speech text">
          <textarea
            value={input}
            onInput={(event) => setInput(event.currentTarget.value)}
            placeholder="Text to speak…"
            className={TEXTAREA_CLASS}
          />
        </Field>
        <div className="grid gap-3 md:grid-cols-2">
          <Field label="Voice">
            <input
              value={voice}
              onInput={(event) => setVoice(event.currentTarget.value)}
              placeholder="alloy"
              className={INPUT_CLASS}
            />
          </Field>
          <Field label="Response format">
            <select
              value={responseFormat}
              onChange={(event) => setResponseFormat(event.target.value)}
              className={INPUT_CLASS}
            >
              <option value="mp3">mp3</option>
              <option value="opus">opus</option>
              <option value="aac">aac</option>
              <option value="flac">flac</option>
              <option value="wav">wav</option>
              <option value="pcm">pcm</option>
            </select>
          </Field>
        </div>
        <div>
          <Button type="submit" pending={pending}>
            {pending ? "Synthesizing…" : "Generate speech"}
          </Button>
        </div>
      </form>
      <RequestError message={error} />
      {result !== null ? (
        <div className="mt-4 rounded-sm border border-line bg-bg p-3">
          <p className="label-mono">Speech</p>
          <p className="mt-2 text-sm text-fg-2">
            Speech ready · {formatBytes(result.bytes)} · {result.contentType || "unknown type"}
          </p>
          {previewUrl !== null ? (
            // biome-ignore lint/a11y/useMediaCaption: synthesized speech preview has no separate caption track
            <audio controls src={previewUrl} aria-label="Speech preview" className="mt-3 w-full" />
          ) : null}
        </div>
      ) : null}
    </PanelCard>
  );
}

function AsrPanel({ model, endpoints }: PanelProps) {
  const [mode, setMode] = useState<"transcribe" | "translate">("transcribe");
  const [file, setFile] = useState<File | null>(null);
  const [language, setLanguage] = useState("");
  const [result, setResult] = useState<TranscriptionPlaygroundResult | null>(null);
  const { pending, error, setError, execute } = usePlaygroundRequest();
  const endpoint =
    mode === "transcribe"
      ? resolveEndpoint(endpoints, "audio_transcriptions", "/v1/audio/transcriptions")
      : resolveEndpoint(endpoints, "audio_translations", "/v1/audio/translations");

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) {
      return;
    }
    const modelError = ModelError(model);
    if (modelError !== null) {
      setError(modelError);
      return;
    }
    if (file === null) {
      setError("Choose an audio file first.");
      return;
    }
    const trimmedModel = model.trim();
    const selected = file;
    const currentMode = mode;
    await execute(async () => {
      const next =
        currentMode === "transcribe"
          ? await transcribeAudio({ model: trimmedModel, file: selected, language })
          : await translateAudio({ model: trimmedModel, file: selected });
      setResult(next);
    });
  }

  return (
    <PanelCard title="ASR" endpoint={endpoint}>
      <fieldset aria-label="ASR mode" className="mt-3 flex flex-wrap gap-2 border-0 p-0">
        <Button
          variant={mode === "transcribe" ? "primary" : "ghost"}
          aria-pressed={mode === "transcribe"}
          onClick={() => setMode("transcribe")}
        >
          Transcription
        </Button>
        <Button
          variant={mode === "translate" ? "primary" : "ghost"}
          aria-pressed={mode === "translate"}
          onClick={() => setMode("translate")}
        >
          Translation
        </Button>
      </fieldset>
      <form onSubmit={onSubmit} className="mt-3 grid gap-3">
        <Field label="Audio file">
          <input
            type="file"
            accept="audio/*"
            onChange={(event) => setFile(event.target.files?.[0] ?? null)}
            className={FILE_CLASS}
          />
        </Field>
        {mode === "transcribe" ? (
          <Field label="Language (optional)">
            <input
              aria-label="Language (optional)"
              value={language}
              onInput={(event) => setLanguage(event.currentTarget.value)}
              placeholder="en"
              className={INPUT_CLASS}
            />
          </Field>
        ) : null}
        <div>
          <Button type="submit" pending={pending}>
            {pending
              ? mode === "transcribe"
                ? "Transcribing…"
                : "Translating…"
              : mode === "transcribe"
                ? "Transcribe audio"
                : "Translate audio"}
          </Button>
        </div>
      </form>
      <RequestError message={error} />
      {result !== null ? (
        <div className="mt-4 rounded-sm border border-line bg-bg p-3">
          <p className="label-mono">Transcript</p>
          <pre className="mt-2 whitespace-pre-wrap font-mono text-sm text-fg-2">
            {result.text.length > 0 ? result.text : "(empty transcript)"}
          </pre>
        </div>
      ) : null}
      {result !== null ? <RawJson value={result.raw} /> : null}
    </PanelCard>
  );
}

function decisionSummary(raw: unknown): string | null {
  if (!isRecord(raw)) {
    return null;
  }
  for (const key of ["answer", "label", "result", "output", "content", "class", "category"]) {
    const value = raw[key];
    if (typeof value === "string" && value.length > 0) {
      return value;
    }
  }
  return null;
}

function parseDecisionSchema(text: string): { schema: unknown; error: string | null } {
  if (text.trim().length === 0) {
    return { schema: undefined, error: null };
  }
  try {
    return { schema: JSON.parse(text) as unknown, error: null };
  } catch {
    return { schema: undefined, error: "Schema must be valid JSON." };
  }
}

function parseDecisionLabels(text: string): string[] {
  return text
    .split(/[\n,]+/)
    .map((label) => label.trim())
    .filter((label) => label.length > 0);
}

function DecisionPanel({ model, endpoints }: PanelProps) {
  const [mode, setMode] = useState<"systemone" | "classify">("systemone");
  const [input, setInput] = useState("");
  const [schemaText, setSchemaText] = useState("");
  const [labelsText, setLabelsText] = useState("");
  const [result, setResult] = useState<DecisionPlaygroundResult | null>(null);
  const { pending, error, setError, execute } = usePlaygroundRequest();
  const endpoint =
    mode === "systemone"
      ? resolveEndpoint(endpoints, "systemone", "/v1/systemone")
      : resolveEndpoint(endpoints, "classify", "/v1/classify");

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) {
      return;
    }
    const validation =
      ModelError(model) ?? (input.trim().length === 0 ? "Decision input must not be empty." : null);
    if (validation !== null) {
      setError(validation);
      return;
    }
    const trimmedModel = model.trim();
    if (mode === "systemone") {
      const parsed = parseDecisionSchema(schemaText);
      if (parsed.error !== null) {
        setError(parsed.error);
        return;
      }
      await execute(async () => {
        setResult(
          await runSystemOne({
            model: trimmedModel,
            input,
            ...(parsed.schema !== undefined ? { schema: parsed.schema } : {}),
          }),
        );
      });
      return;
    }
    const labels = parseDecisionLabels(labelsText);
    if (labels.length === 0) {
      setError("Enter at least one label.");
      return;
    }
    await execute(async () => {
      setResult(await runClassify({ model: trimmedModel, input, labels }));
    });
  }

  const summary = result !== null ? decisionSummary(result.raw) : null;

  return (
    <PanelCard title="Decision" endpoint={endpoint}>
      <fieldset aria-label="Decision mode" className="mt-3 flex flex-wrap gap-2 border-0 p-0">
        <Button
          variant={mode === "systemone" ? "primary" : "ghost"}
          aria-pressed={mode === "systemone"}
          onClick={() => setMode("systemone")}
        >
          SystemOne
        </Button>
        <Button
          variant={mode === "classify" ? "primary" : "ghost"}
          aria-pressed={mode === "classify"}
          onClick={() => setMode("classify")}
        >
          Classify
        </Button>
      </fieldset>
      <form onSubmit={onSubmit} className="mt-3 grid gap-3">
        <Field label="Decision input">
          <textarea
            value={input}
            onInput={(event) => setInput(event.currentTarget.value)}
            placeholder="Input to decide or classify…"
            className={TEXTAREA_CLASS}
          />
        </Field>
        {mode === "systemone" ? (
          <Field label="Schema (JSON)">
            <textarea
              value={schemaText}
              onInput={(event) => setSchemaText(event.currentTarget.value)}
              placeholder='{"type":"object","properties":{"answer":{"type":"string"}}}'
              className={TEXTAREA_CLASS}
            />
          </Field>
        ) : (
          <Field label="Labels (comma-separated)">
            <input
              value={labelsText}
              onInput={(event) => setLabelsText(event.currentTarget.value)}
              placeholder="positive, negative, neutral"
              className={INPUT_CLASS}
            />
          </Field>
        )}
        <div>
          <Button type="submit" pending={pending}>
            {pending ? "Deciding…" : mode === "systemone" ? "Run SystemOne" : "Run classification"}
          </Button>
        </div>
      </form>
      <RequestError message={error} />
      {result !== null ? (
        <div className="mt-4 rounded-sm border border-line bg-bg p-3">
          <p className="label-mono">Decision</p>
          {summary !== null ? <p className="mt-2 text-sm text-fg-2">{summary}</p> : null}
          <RawJson value={result.raw} />
        </div>
      ) : null}
    </PanelCard>
  );
}

const BASE64_PATTERN = /^[A-Za-z0-9+/=]+$/;

function safeImageSource(item: ImagePlaygroundItem): string | null {
  if (item.b64Json !== null) {
    const cleaned = item.b64Json.replace(/\s+/g, "");
    return cleaned.length > 0 && BASE64_PATTERN.test(cleaned)
      ? `data:image/png;base64,${cleaned}`
      : null;
  }
  if (item.url !== null) {
    try {
      const resolved = new URL(item.url.trim(), window.location.origin);
      if (resolved.protocol === "http:" || resolved.protocol === "https:") {
        return resolved.href;
      }
    } catch {
      return null;
    }
  }
  return null;
}

function ImagePanel({ model, endpoints }: PanelProps) {
  const [mode, setMode] = useState<"generate" | "edit">("generate");
  const [prompt, setPrompt] = useState("");
  const [size, setSize] = useState("512x512");
  const [file, setFile] = useState<File | null>(null);
  const [result, setResult] = useState<ImagePlaygroundResult | null>(null);
  const { pending, error, setError, execute } = usePlaygroundRequest();
  const endpoint =
    mode === "generate"
      ? resolveEndpoint(endpoints, "images_generations", "/v1/images/generations")
      : resolveEndpoint(endpoints, "images_edits", "/v1/images/edits");

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) {
      return;
    }
    const modelError = ModelError(model);
    if (modelError !== null) {
      setError(modelError);
      return;
    }
    if (prompt.trim().length === 0) {
      setError("Image prompt must not be empty.");
      return;
    }
    if (mode === "edit" && file === null) {
      setError("Choose a source image first.");
      return;
    }
    const trimmedModel = model.trim();
    const selectedFile = file;
    const currentMode = mode;
    await execute(async () => {
      if (currentMode === "edit" && selectedFile !== null) {
        setResult(
          await editImage({
            model: trimmedModel,
            prompt,
            size,
            image: selectedFile,
          }),
        );
        return;
      }
      setResult(await generateImages({ model: trimmedModel, prompt, size }));
    });
  }

  return (
    <PanelCard title="Image" endpoint={endpoint}>
      <fieldset aria-label="Image mode" className="mt-3 flex flex-wrap gap-2 border-0 p-0">
        <Button
          variant={mode === "generate" ? "primary" : "ghost"}
          aria-pressed={mode === "generate"}
          onClick={() => setMode("generate")}
        >
          Generate
        </Button>
        <Button
          variant={mode === "edit" ? "primary" : "ghost"}
          aria-pressed={mode === "edit"}
          onClick={() => setMode("edit")}
        >
          Edit
        </Button>
      </fieldset>
      <form onSubmit={onSubmit} className="mt-3 grid gap-3">
        <Field label="Image prompt">
          <textarea
            value={prompt}
            onInput={(event) => setPrompt(event.currentTarget.value)}
            placeholder="Describe the image…"
            className={TEXTAREA_CLASS}
          />
        </Field>
        <Field label="Size">
          <select
            value={size}
            onChange={(event) => setSize(event.target.value)}
            className={INPUT_CLASS}
          >
            <option value="256x256">256x256</option>
            <option value="512x512">512x512</option>
            <option value="768x768">768x768</option>
            <option value="1024x1024">1024x1024</option>
            <option value="1024x1792">1024x1792</option>
            <option value="1792x1024">1792x1024</option>
          </select>
        </Field>
        {mode === "edit" ? (
          <Field label="Source image">
            <input
              type="file"
              accept="image/*"
              onChange={(event) => setFile(event.target.files?.[0] ?? null)}
              className={FILE_CLASS}
            />
          </Field>
        ) : null}
        <div>
          <Button type="submit" pending={pending}>
            {pending
              ? mode === "generate"
                ? "Generating…"
                : "Editing…"
              : mode === "generate"
                ? "Generate image"
                : "Edit image"}
          </Button>
        </div>
      </form>
      <RequestError message={error} />
      {result !== null ? (
        <div className="mt-4 grid gap-3">
          {result.images.length > 0 ? (
            <div className="grid gap-3 sm:grid-cols-2">
              {result.images.map((item, index) => {
                const src = safeImageSource(item);
                const key = `${index}-${item.url ?? item.b64Json?.slice(0, 16) ?? "empty"}`;
                return src !== null ? (
                  <img
                    key={key}
                    src={src}
                    alt={`Generated output ${index + 1}`}
                    referrerPolicy="no-referrer"
                    className="max-w-full rounded-sm border border-line"
                  />
                ) : (
                  <p
                    key={key}
                    role="status"
                    className="rounded-sm border border-warn-line bg-warn-subtle/40 p-3 text-xs text-warn-fg"
                  >
                    Blocked unsafe or unsupported image source.
                  </p>
                );
              })}
            </div>
          ) : (
            <p className="text-sm text-fg-3">No images returned; see raw response.</p>
          )}
          <RawJson value={result.raw} />
        </div>
      ) : null}
    </PanelCard>
  );
}

/// Built-in 7-modality endpoint playground: one Route alias, one
/// request form per modality (LLM, Embedding, Reranking, TTS, ASR,
/// Decision, Image Generation) against the live same-origin gateway
/// endpoints. Uses primitives only; no history or CMS state.
export function PlaygroundView() {
  const [modality, setModality] = useState<ModalityId>("llm");
  const [model, setModel] = useState("");
  const connectQuery = useQuery({
    queryKey: ["connect"],
    queryFn: () => getConnect(),
    retry: false,
  });
  const routes = connectQuery.data?.routes ?? [];
  const firstAlias = routes[0]?.alias ?? "";
  const endpoints = connectQuery.data?.endpoints;

  useEffect(() => {
    if (firstAlias.length > 0) {
      setModel((current) => (current.trim().length === 0 ? firstAlias : current));
    }
  }, [firstAlias]);

  const sharedProps: PanelProps = { model, endpoints };

  return (
    <section aria-label="Endpoint Playground">
      <h2 className="text-xl font-semibold">Endpoint Playground</h2>
      <p className="mt-1 text-sm text-mute">
        Exercise all seven modalities against the live gateway using one Route alias. Requests stay
        same-origin under <code className="font-mono text-xs">/v1</code> and carry the stored bearer
        token when present.
      </p>

      <Card className="mt-5">
        <Field label="Model or Route alias">
          <input
            list="playground-model-options"
            value={model}
            onInput={(event) => setModel(event.currentTarget.value)}
            placeholder="Select or type a Route alias"
            className={INPUT_CLASS}
          />
        </Field>
        {routes.length > 0 ? (
          <datalist id="playground-model-options">
            {routes.map((route) => (
              <option key={route.alias} value={route.alias}>
                {route.task ?? "llm"}
              </option>
            ))}
          </datalist>
        ) : null}
        {connectQuery.isPending ? <p className="mt-1 text-xs text-mute">Loading Routes…</p> : null}
        {connectQuery.isError ? (
          <p className="mt-1 text-xs text-mute">
            Route list unavailable — enter a model or Route alias manually.
          </p>
        ) : null}
        <fieldset aria-label="Modality" className="mt-4 flex flex-wrap gap-2 border-0 p-0">
          {MODALITIES.map((item) => (
            <Button
              key={item.id}
              variant={modality === item.id ? "primary" : "ghost"}
              aria-pressed={modality === item.id}
              onClick={() => setModality(item.id)}
            >
              {item.label}
            </Button>
          ))}
        </fieldset>
      </Card>

      {modality === "llm" ? <LlmPanel {...sharedProps} /> : null}
      {modality === "embedding" ? <EmbeddingPanel {...sharedProps} /> : null}
      {modality === "rerank" ? <RerankPanel {...sharedProps} /> : null}
      {modality === "tts" ? <TtsPanel {...sharedProps} /> : null}
      {modality === "asr" ? <AsrPanel {...sharedProps} /> : null}
      {modality === "decision" ? <DecisionPanel {...sharedProps} /> : null}
      {modality === "image" ? <ImagePanel {...sharedProps} /> : null}
    </section>
  );
}
