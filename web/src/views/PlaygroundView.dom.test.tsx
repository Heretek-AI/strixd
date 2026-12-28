import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { clearToken, saveToken } from "../lib/token";
import { click, mount, settle } from "../test/mount";
import { PlaygroundView } from "./PlaygroundView";

function memoryStorage(): Storage {
  const values = new Map<string, string>();
  return {
    get length() {
      return values.size;
    },
    clear: () => values.clear(),
    getItem: (key) => values.get(key) ?? null,
    key: (index) => [...values.keys()][index] ?? null,
    removeItem: (key) => {
      values.delete(key);
    },
    setItem: (key, value) => {
      values.set(key, String(value));
    },
  };
}

const connectEndpoints = {
  models: "/v1/models",
  chat_completions: "/v1/chat/completions",
  responses: "/v1/responses",
  messages: "/v1/messages",
  embeddings: "/v1/embeddings",
  rerank: "/v1/rerank",
  audio_speech: "/v1/audio/speech",
  audio_transcriptions: "/v1/audio/transcriptions",
  audio_translations: "/v1/audio/translations",
  images_generations: "/v1/images/generations",
  images_edits: "/v1/images/edits",
  systemone: "/v1/systemone",
  classify: "/v1/classify",
};

const connectPayload = {
  base_url: "http://localhost",
  endpoints: connectEndpoints,
  routes: [
    {
      alias: "smoke-route",
      assignment_name: "smoke-route",
      recipe_id: "recipe-smoke",
      engine: "llama-cpp",
      task: "llm",
      openai_base_url: "http://localhost/v1",
      anthropic_base_url: "http://localhost",
      endpoints: connectEndpoints,
      snippets: [],
    },
  ],
};

interface CapturedRequest {
  url: string;
  method: string;
  headers: Record<string, string>;
  body: unknown;
}

type Responder = (request: CapturedRequest) => Response | Promise<Response>;

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function installFetch(respond: Responder): CapturedRequest[] {
  const requests: CapturedRequest[] = [];
  globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
    const url = String(input);
    const headers = new Headers(init?.headers);
    const body = typeof init?.body === "string" ? JSON.parse(init.body) : (init?.body ?? null);
    const request: CapturedRequest = {
      url,
      method: init?.method ?? "GET",
      headers: Object.fromEntries(headers.entries()),
      body,
    };
    requests.push(request);
    if (url.includes("/api/v1/connect")) {
      return jsonResponse(connectPayload);
    }
    return respond(request);
  }) as unknown as typeof fetch;
  return requests;
}

function withClient(element: React.ReactElement) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  return <QueryClientProvider client={client}>{element}</QueryClientProvider>;
}

function buttonByText(container: HTMLElement, text: string): HTMLButtonElement {
  const found = [...container.querySelectorAll("button")].find(
    (button) => button.textContent?.trim() === text,
  ) as HTMLButtonElement | undefined;
  if (found === undefined) {
    throw new Error(`button not found: ${text}`);
  }
  return found;
}

function clickButton(container: HTMLElement, text: string): void {
  click(buttonByText(container, text));
}

function fieldByLabel(
  container: HTMLElement,
  labelText: string,
): HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement {
  const label = [...container.querySelectorAll("label")].find((candidate) =>
    candidate.textContent?.includes(labelText),
  );
  const control = label?.querySelector("input, textarea, select") as
    | HTMLInputElement
    | HTMLTextAreaElement
    | HTMLSelectElement
    | null
    | undefined;
  if (control === null || control === undefined) {
    throw new Error(`field not found for label: ${labelText}`);
  }
  return control;
}

function setFieldValue(
  control: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement,
  value: string,
): void {
  const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(control), "value")?.set;
  act(() => {
    setter?.call(control, value);
    control.dispatchEvent(new Event("input", { bubbles: true }));
    control.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

function selectFile(control: HTMLInputElement, file: File): void {
  Object.defineProperty(control, "files", { value: [file], configurable: true });
  act(() => {
    control.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

describe("PlaygroundView", () => {
  const originalFetch = globalThis.fetch;

  beforeEach(() => {
    const globalStore = globalThis as unknown as Record<string, unknown>;
    globalStore.localStorage = memoryStorage();
    globalStore.sessionStorage = memoryStorage();
    clearToken();
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    clearToken();
  });

  test("LLM sends chat completion request and renders content, usage, and raw response", async () => {
    const requests = installFetch(() =>
      jsonResponse({
        choices: [{ message: { role: "assistant", content: "Iron reply" } }],
        usage: { prompt_tokens: 3, completion_tokens: 2, total_tokens: 5 },
      }),
    );
    const view = mount(withClient(<PlaygroundView />));
    try {
      await settle();
      expect(fieldByLabel(view.container, "Model or Route alias")).toHaveProperty(
        "value",
        "smoke-route",
      );
      setFieldValue(fieldByLabel(view.container, "Prompt"), "Say hello");
      clickButton(view.container, "Send prompt");
      await settle();
      const inference = requests.find((request) => request.url === "/v1/chat/completions");
      expect(inference?.method).toBe("POST");
      expect(inference?.body).toEqual({
        model: "smoke-route",
        messages: [{ role: "user", content: "Say hello" }],
        stream: false,
      });
      expect(view.container.textContent).toContain("Iron reply");
      expect(view.container.textContent).toContain("total_tokens");
      expect(view.container.textContent).toContain("/v1/chat/completions");
    } finally {
      view.unmount();
    }
  });

  test("Embedding sends input and renders vector dimensions", async () => {
    const requests = installFetch(() =>
      jsonResponse({ data: [{ index: 0, embedding: [0.5, -0.25, 0.75] }] }),
    );
    const view = mount(withClient(<PlaygroundView />));
    try {
      await settle();
      clickButton(view.container, "Embedding");
      await settle();
      setFieldValue(fieldByLabel(view.container, "Model or Route alias"), "embed-route");
      setFieldValue(fieldByLabel(view.container, "Text to embed"), "seven modalities");
      clickButton(view.container, "Generate embedding");
      await settle();
      const inference = requests.find((request) => request.url === "/v1/embeddings");
      expect(inference?.body).toEqual({
        model: "embed-route",
        input: "seven modalities",
      });
      expect(view.container.textContent).toContain("3 dimensions");
      expect(view.container.textContent).toContain("0.5");
      expect(view.container.textContent).toContain("/v1/embeddings");
    } finally {
      view.unmount();
    }
  });

  test("Reranking sends query and documents and renders ranked results", async () => {
    const requests = installFetch(() =>
      jsonResponse({
        results: [
          { index: 1, relevance_score: 0.91 },
          { index: 0, relevance_score: 0.2 },
        ],
      }),
    );
    const view = mount(withClient(<PlaygroundView />));
    try {
      await settle();
      clickButton(view.container, "Reranking");
      await settle();
      setFieldValue(fieldByLabel(view.container, "Query"), "fastest engine");
      setFieldValue(
        fieldByLabel(view.container, "Documents (one per line)"),
        "first doc\nsecond doc",
      );
      clickButton(view.container, "Rank documents");
      await settle();
      const inference = requests.find((request) => request.url === "/v1/rerank");
      expect(inference?.body).toEqual({
        model: "smoke-route",
        query: "fastest engine",
        documents: ["first doc", "second doc"],
      });
      expect(view.container.textContent).toContain("second doc");
      expect(view.container.textContent).toContain("0.9100");
      expect(view.container.textContent).toContain("/v1/rerank");
    } finally {
      view.unmount();
    }
  });

  test("TTS posts speech fields and shows status, size, and audio preview", async () => {
    const requests = installFetch(
      () =>
        new Response(new Uint8Array([1, 2, 3, 4]), {
          status: 200,
          headers: { "content-type": "audio/wav" },
        }),
    );
    const urlApi = globalThis.URL as unknown as {
      createObjectURL: (blob: Blob) => string;
      revokeObjectURL: (url: string) => void;
    };
    const originalCreate = urlApi.createObjectURL;
    const originalRevoke = urlApi.revokeObjectURL;
    urlApi.createObjectURL = () => "blob:speech-preview";
    urlApi.revokeObjectURL = () => {};
    const view = mount(withClient(<PlaygroundView />));
    try {
      await settle();
      clickButton(view.container, "TTS");
      await settle();
      setFieldValue(fieldByLabel(view.container, "Speech text"), "Hail the Omnissiah");
      setFieldValue(fieldByLabel(view.container, "Voice"), "nova");
      setFieldValue(fieldByLabel(view.container, "Response format"), "wav");
      clickButton(view.container, "Generate speech");
      await settle();
      const inference = requests.find((request) => request.url === "/v1/audio/speech");
      expect(inference?.body).toEqual({
        model: "smoke-route",
        input: "Hail the Omnissiah",
        voice: "nova",
        response_format: "wav",
      });
      expect(view.container.textContent).toContain("4 B");
      expect(view.container.textContent).toContain("audio/wav");
      const audio = view.container.querySelector("audio");
      expect(audio?.getAttribute("src")).toBe("blob:speech-preview");
    } finally {
      view.unmount();
      urlApi.createObjectURL = originalCreate;
      urlApi.revokeObjectURL = originalRevoke;
    }
  });

  test("ASR sends multipart FormData and translations switch endpoints", async () => {
    const requests = installFetch((request) =>
      jsonResponse({ text: request.url.endsWith("/translations") ? "translated" : "transcribed" }),
    );
    const view = mount(withClient(<PlaygroundView />));
    try {
      await settle();
      clickButton(view.container, "ASR");
      await settle();
      const fileInput = fieldByLabel(view.container, "Audio file") as HTMLInputElement;
      selectFile(fileInput, new File(["audio"], "voice.wav", { type: "audio/wav" }));
      setFieldValue(fieldByLabel(view.container, "Language (optional)"), "en");
      clickButton(view.container, "Transcribe audio");
      await settle();
      const transcribe = requests.find((request) => request.url === "/v1/audio/transcriptions");
      expect(transcribe?.method).toBe("POST");
      expect(transcribe?.headers["content-type"]).toBeUndefined();
      expect(transcribe?.body).toBeInstanceOf(FormData);
      const transcribeForm = transcribe?.body as FormData;
      expect(transcribeForm.get("model")).toBe("smoke-route");
      expect(transcribeForm.get("language")).toBe("en");
      expect((transcribeForm.get("file") as File).name).toBe("voice.wav");
      expect(view.container.textContent).toContain("transcribed");

      clickButton(view.container, "Translation");
      await settle();
      expect(view.container.querySelector('input[aria-label="Language (optional)"]')).toBeNull();
      clickButton(view.container, "Translate audio");
      await settle();
      const translate = requests.find((request) => request.url === "/v1/audio/translations");
      expect(translate?.body).toBeInstanceOf(FormData);
      const translateForm = translate?.body as FormData;
      expect(translateForm.get("model")).toBe("smoke-route");
      expect(translateForm.get("language")).toBeNull();
      expect((translateForm.get("file") as File).name).toBe("voice.wav");
      expect(view.container.textContent).toContain("translated");
    } finally {
      view.unmount();
    }
  });

  test("Decision sends SystemOne schema JSON and Classify labels", async () => {
    const requests = installFetch((request) => {
      if (request.url === "/v1/classify") {
        return jsonResponse({ label: "positive" });
      }
      return jsonResponse({ answer: "approved" });
    });
    const view = mount(withClient(<PlaygroundView />));
    try {
      await settle();
      clickButton(view.container, "Decision");
      await settle();
      setFieldValue(fieldByLabel(view.container, "Decision input"), "Approve the build?");
      setFieldValue(
        fieldByLabel(view.container, "Schema (JSON)"),
        '{"type":"object","properties":{"answer":{"type":"string"}}}',
      );
      clickButton(view.container, "Run SystemOne");
      await settle();
      const systemOne = requests.find((request) => request.url === "/v1/systemone");
      expect(systemOne?.body).toEqual({
        model: "smoke-route",
        input: "Approve the build?",
        output_schema: { type: "object", properties: { answer: { type: "string" } } },
      });
      expect(view.container.textContent).toContain("approved");
      expect(view.container.textContent).toContain("/v1/systemone");

      clickButton(view.container, "Classify");
      await settle();
      setFieldValue(fieldByLabel(view.container, "Labels (comma-separated)"), "positive, negative");
      clickButton(view.container, "Run classification");
      await settle();
      const classify = requests.find((request) => request.url === "/v1/classify");
      expect(classify?.body).toEqual({
        model: "smoke-route",
        input: "Approve the build?",
        labels: ["positive", "negative"],
      });
      expect(view.container.textContent).toContain("positive");
      expect(view.container.textContent).toContain("/v1/classify");
    } finally {
      view.unmount();
    }
  });

  test("Image generates, renders b64/URL safely, and edits with multipart FormData", async () => {
    let imageResponse: { data: Array<{ b64_json?: string; url?: string }> } = {
      data: [{ b64_json: "c21va2U=" }],
    };
    const requests = installFetch(() => jsonResponse(imageResponse));
    const view = mount(withClient(<PlaygroundView />));
    try {
      await settle();
      clickButton(view.container, "Image");
      await settle();
      setFieldValue(fieldByLabel(view.container, "Image prompt"), "a brass cog");
      setFieldValue(fieldByLabel(view.container, "Size"), "512x512");
      clickButton(view.container, "Generate image");
      await settle();
      const generate = requests.find((request) => request.url === "/v1/images/generations");
      expect(generate?.body).toEqual({
        model: "smoke-route",
        prompt: "a brass cog",
        size: "512x512",
      });
      const generatedImg = view.container.querySelector('img[alt="Generated output 1"]');
      expect(generatedImg?.getAttribute("src")).toBe("data:image/png;base64,c21va2U=");

      imageResponse = { data: [{ url: "javascript:alert(1)" }] };
      clickButton(view.container, "Generate image");
      await settle();
      expect(view.container.textContent).toContain("Blocked unsafe or unsupported image source");
      expect(view.container.querySelector('img[alt="Generated output 1"]')).toBeNull();

      clickButton(view.container, "Edit");
      await settle();
      const fileInput = fieldByLabel(view.container, "Source image") as HTMLInputElement;
      selectFile(fileInput, new File(["png"], "source.png", { type: "image/png" }));
      clickButton(view.container, "Edit image");
      await settle();
      const edit = requests.find((request) => request.url === "/v1/images/edits");
      expect(edit?.headers["content-type"]).toBeUndefined();
      expect(edit?.body).toBeInstanceOf(FormData);
      const form = edit?.body as FormData;
      expect(form.get("model")).toBe("smoke-route");
      expect(form.get("prompt")).toBe("a brass cog");
      expect(form.get("size")).toBe("512x512");
      expect((form.get("image") as File).name).toBe("source.png");
    } finally {
      view.unmount();
    }
  });

  test("renders gateway error envelopes and sends the stored bearer token", async () => {
    saveToken("viewer-token");
    const requests = installFetch(() =>
      jsonResponse(
        { error: { message: "Token rejected", type: "auth_error", code: "bad_token" } },
        401,
      ),
    );
    const view = mount(withClient(<PlaygroundView />));
    try {
      await settle();
      clickButton(view.container, "Embedding");
      await settle();
      setFieldValue(fieldByLabel(view.container, "Text to embed"), "locked");
      clickButton(view.container, "Generate embedding");
      await settle();
      const inference = requests.find((request) => request.url === "/v1/embeddings");
      expect(inference?.headers.authorization).toBe("Bearer viewer-token");
      const alert = view.container.querySelector('[role="alert"]');
      expect(alert?.textContent).toContain("Token rejected");
    } finally {
      view.unmount();
    }
  });
});
