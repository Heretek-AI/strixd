import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import {
  editImage,
  generateImages,
  runChatCompletion,
  runClassify,
  runEmbedding,
  runRerank,
  runSystemOne,
  synthesizeSpeech,
  transcribeAudio,
  translateAudio,
} from "../api";
import { subscribeUnauthorized } from "../lib/authEvents";
import { isApiError } from "../lib/errors";
import { clearToken, saveToken } from "../lib/token";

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

interface CapturedRequest {
  url: string;
  method: string;
  headers: Record<string, string>;
  body: BodyInit | null | undefined;
}

function captureFetch(respond: (request: CapturedRequest) => Response): CapturedRequest[] {
  const requests: CapturedRequest[] = [];
  globalThis.fetch = (async (input: unknown, init?: RequestInit) => {
    const headers = new Headers(init?.headers);
    const request: CapturedRequest = {
      url: String(input),
      method: init?.method ?? "GET",
      headers: Object.fromEntries(headers.entries()),
      body: init?.body,
    };
    requests.push(request);
    return respond(request);
  }) as unknown as typeof fetch;
  return requests;
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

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

describe("playground inference client", () => {
  test("LLM posts chat messages with bearer token and reads content/usage", async () => {
    saveToken("playground-token");
    const requests = captureFetch(() =>
      jsonResponse({
        choices: [{ message: { role: "assistant", content: "Hello back" } }],
        usage: { total_tokens: 9 },
      }),
    );
    const result = await runChatCompletion({
      model: "chat-route",
      prompt: "Hello",
      system: "Be terse.",
      maxTokens: 32,
    });
    expect(requests).toHaveLength(1);
    const request = requests[0];
    expect(request?.url).toBe("/v1/chat/completions");
    expect(request?.method).toBe("POST");
    expect(request?.headers.authorization).toBe("Bearer playground-token");
    expect(request?.headers["content-type"]).toBe("application/json");
    expect(JSON.parse(String(request?.body))).toEqual({
      model: "chat-route",
      messages: [
        { role: "system", content: "Be terse." },
        { role: "user", content: "Hello" },
      ],
      stream: false,
      max_tokens: 32,
    });
    expect(result.content).toBe("Hello back");
    expect(result.usage).toEqual({ total_tokens: 9 });
  });

  test("embedding and rerank construct their request bodies and parse results", async () => {
    const requests = captureFetch((request) => {
      if (request.url === "/v1/embeddings") {
        return jsonResponse({
          data: [{ index: 0, embedding: [0.5, -0.25, 0.75] }],
        });
      }
      return jsonResponse({
        results: [
          { index: 1, relevance_score: 0.9, document: { text: "second doc" } },
          { index: 0, relevance_score: 0.1 },
        ],
      });
    });
    const embedded = await runEmbedding({ model: "embed-route", input: "strixd" });
    expect(JSON.parse(String(requests[0]?.body))).toEqual({
      model: "embed-route",
      input: "strixd",
    });
    expect(embedded.vectors).toEqual([[0.5, -0.25, 0.75]]);

    const ranked = await runRerank({
      model: "rank-route",
      query: "which?",
      documents: ["first doc", "second doc"],
    });
    expect(JSON.parse(String(requests[1]?.body))).toEqual({
      model: "rank-route",
      query: "which?",
      documents: ["first doc", "second doc"],
    });
    expect(ranked.results).toEqual([
      { index: 1, score: 0.9, document: "second doc" },
      { index: 0, score: 0.1, document: "first doc" },
    ]);
  });

  test("speech posts JSON fields and returns the binary blob metadata", async () => {
    const requests = captureFetch(
      () =>
        new Response(new Uint8Array([1, 2, 3, 4]), {
          status: 200,
          headers: { "content-type": "audio/mpeg" },
        }),
    );
    const result = await synthesizeSpeech({
      model: "tts-route",
      input: "Speak this",
      voice: "nova",
      responseFormat: "wav",
    });
    expect(JSON.parse(String(requests[0]?.body))).toEqual({
      model: "tts-route",
      input: "Speak this",
      voice: "nova",
      response_format: "wav",
    });
    expect(result.bytes).toBe(4);
    expect(result.contentType).toBe("audio/mpeg");
  });

  test("transcription and translation send multipart FormData without JSON content-type", async () => {
    const requests = captureFetch((request) => {
      if (request.url === "/v1/audio/translations") {
        return jsonResponse({ text: "translated" });
      }
      return jsonResponse({ text: "transcribed" });
    });
    const file = new File(["audio-bytes"], "clip.wav", { type: "audio/wav" });
    const transcribed = await transcribeAudio({
      model: "asr-route",
      file,
      language: " en ",
    });
    expect(transcribed.text).toBe("transcribed");
    const transcription = requests[0];
    expect(transcription?.url).toBe("/v1/audio/transcriptions");
    expect(transcription?.headers["content-type"]).toBeUndefined();
    expect(transcription?.body).toBeInstanceOf(FormData);
    const form = transcription?.body as FormData;
    expect(form.get("model")).toBe("asr-route");
    expect(form.get("language")).toBe("en");
    const uploaded = form.get("file") as File;
    expect(uploaded.name).toBe("clip.wav");

    const translated = await translateAudio({ model: "asr-route", file });
    expect(translated.text).toBe("translated");
    const translation = requests[1];
    expect(translation?.url).toBe("/v1/audio/translations");
    const translationForm = translation?.body as FormData;
    expect(translationForm.get("model")).toBe("asr-route");
    expect(translationForm.get("language")).toBeNull();
    expect((translationForm.get("file") as File).name).toBe("clip.wav");
  });

  test("decision endpoints send schema JSON and labels", async () => {
    const requests = captureFetch((request) => {
      if (request.url === "/v1/classify") {
        return jsonResponse({ label: "positive" });
      }
      return jsonResponse({ answer: "yes" });
    });
    const systemOne = await runSystemOne({
      model: "decision-route",
      input: "Approve?",
      schema: { type: "object", properties: { answer: { type: "string" } } },
    });
    expect(systemOne.raw).toEqual({ answer: "yes" });
    expect(JSON.parse(String(requests[0]?.body))).toEqual({
      model: "decision-route",
      input: "Approve?",
      output_schema: { type: "object", properties: { answer: { type: "string" } } },
    });

    const classified = await runClassify({
      model: "decision-route",
      input: "great product",
      labels: ["positive", "negative"],
    });
    expect(classified.raw).toEqual({ label: "positive" });
    expect(JSON.parse(String(requests[1]?.body))).toEqual({
      model: "decision-route",
      input: "great product",
      labels: ["positive", "negative"],
    });
  });

  test("image generation posts JSON and edits send multipart FormData", async () => {
    const requests = captureFetch(() =>
      jsonResponse({ data: [{ url: "https://example.invalid/image.png" }] }),
    );
    const generated = await generateImages({
      model: "image-route",
      prompt: "a brass cog",
      size: "512x512",
    });
    expect(JSON.parse(String(requests[0]?.body))).toEqual({
      model: "image-route",
      prompt: "a brass cog",
      size: "512x512",
    });
    expect(generated.images).toEqual([{ url: "https://example.invalid/image.png", b64Json: null }]);

    const file = new File(["png-bytes"], "source.png", { type: "image/png" });
    const edited = await editImage({
      model: "image-route",
      prompt: "add rust",
      size: "512x512",
      image: file,
    });
    const editRequest = requests[1];
    expect(editRequest?.url).toBe("/v1/images/edits");
    expect(editRequest?.headers["content-type"]).toBeUndefined();
    expect(editRequest?.body).toBeInstanceOf(FormData);
    const form = editRequest?.body as FormData;
    expect(form.get("model")).toBe("image-route");
    expect(form.get("prompt")).toBe("add rust");
    expect(form.get("size")).toBe("512x512");
    expect((form.get("image") as File).name).toBe("source.png");
    expect(edited.images[0]?.url).toBe("https://example.invalid/image.png");
  });

  test("error envelopes become ApiError and 401 notifies the auth gate", async () => {
    captureFetch(() =>
      jsonResponse(
        {
          error: {
            message: "Token required",
            type: "auth_error",
            code: "token_required",
          },
        },
        401,
      ),
    );
    let notified = 0;
    const unsubscribe = subscribeUnauthorized(() => {
      notified += 1;
    });
    try {
      await expect(runSystemOne({ model: "decision-route", input: "hi" })).rejects.toMatchObject({
        message: "Token required",
        status: 401,
        code: "token_required",
        type: "auth_error",
      });
    } finally {
      unsubscribe();
    }
    expect(notified).toBe(1);
    try {
      await runClassify({ model: "decision-route", input: "hi", labels: ["a"] });
      throw new Error("expected rejection");
    } catch (error: unknown) {
      expect(isApiError(error)).toBe(true);
    }
  });
});
