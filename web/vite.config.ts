import { readFileSync } from "node:fs";
import { fileURLToPath, URL } from "node:url";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, loadEnv, type Plugin } from "vite";

const appVersion = JSON.parse(
  readFileSync(fileURLToPath(new URL("./package.json", import.meta.url)), "utf-8"),
).version as string;

function versionHtmlPlugin(version: string): Plugin {
  return {
    name: "strixd-version-html",
    transformIndexHtml(html) {
      return html.replace(/%APP_VERSION%/g, version);
    },
  };
}

export default defineConfig(({ mode }) => {
  const env = loadEnv(mode, process.cwd(), "VITE_");
  const apiTarget = env.VITE_API_TARGET || "http://127.0.0.1:8080";
  // Fail at config load (not mid-request) on a malformed target:
  // Vite's proxy would otherwise crash the dev server on the
  // first proxied request with an opaque TypeError.
  let targetUrl: URL;
  try {
    targetUrl = new URL(apiTarget);
    if (targetUrl.protocol !== "http:" && targetUrl.protocol !== "https:") {
      throw new Error(`unsupported protocol ${targetUrl.protocol}`);
    }
  } catch {
    throw new Error(
      `Invalid VITE_API_TARGET: ${JSON.stringify(apiTarget)} (expected an http(s) URL, e.g. http://127.0.0.1:8080)`,
    );
  }
  // Pass the normalized href to the proxies: abbreviated forms
  // that `new URL` accepts (e.g. `http:localhost:8080`) parse to
  // a different href, and Vite's legacy proxy URL parser would
  // lose host/port on the raw string.
  const target = targetUrl.href;
  return {
    plugins: [react(), tailwindcss(), versionHtmlPlugin(appVersion)],
    resolve: {
      alias: {
        "@": fileURLToPath(new URL("./src", import.meta.url)),
      },
    },
    server: {
      proxy: {
        "/api": {
          target,
          changeOrigin: true,
          // `secure` gates TLS certificate verification; keep it
          // on unconditionally (a case-sensitive `"https://"`
          // prefix check silently disabled verification for
          // `HTTPS://…` targets). Plain-http targets ignore it.
          secure: true,
        },
        "/v1": {
          target,
          changeOrigin: true,
          secure: true,
        },
      },
    },
    build: {
      outDir: "dist",
      emptyOutDir: true,
    },
  };
});
