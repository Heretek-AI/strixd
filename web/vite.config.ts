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
  try {
    const parsed = new URL(apiTarget);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      throw new Error(`unsupported protocol ${parsed.protocol}`);
    }
  } catch {
    throw new Error(
      `Invalid VITE_API_TARGET: ${JSON.stringify(apiTarget)} (expected an http(s) URL, e.g. http://127.0.0.1:8080)`,
    );
  }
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
          target: apiTarget,
          changeOrigin: true,
          // `secure` only gates TLS verification: off for the plain
          // loopback http default, on (verify) for an https target.
          secure: apiTarget.startsWith("https://"),
        },
        "/v1": {
          target: apiTarget,
          changeOrigin: true,
          secure: apiTarget.startsWith("https://"),
        },
      },
    },
    build: {
      outDir: "dist",
      emptyOutDir: true,
    },
  };
});
