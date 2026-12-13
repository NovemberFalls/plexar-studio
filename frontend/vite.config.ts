import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import { readFileSync } from "node:fs";
import pkg from "./package.json" with { type: "json" };

export default defineConfig({
  plugins: [react()],
  // Surfaced in the status strip as "v<app>". Read from package.json — the same
  // number the version bump and the Tauri installer use — so the running app can
  // never report a version that disagrees with the build it came from.
  define: {
    "import.meta.env.VITE_APP_VERSION": JSON.stringify(pkg.version),
    // The What's New dialog shows this version's entry; CHANGELOG.md lives outside frontend/.
    "import.meta.env.VITE_CHANGELOG": JSON.stringify(readFileSync(new URL("../CHANGELOG.md", import.meta.url), "utf8")),
  },
  server: {
    port: 5175,
    strictPort: true,
    host: process.env.TAURI_DEV_HOST || false,
    proxy: {
      "/api": "http://127.0.0.1:8520",
      "/ws": {
        target: "ws://127.0.0.1:8520",
        ws: true,
        // Suppress ECONNABORTED noise when WS connections drop during HMR/reload
        configure: (proxy) => {
          proxy.on("error", (err: NodeJS.ErrnoException) => {
            if (err.code !== "ECONNABORTED" && err.code !== "ECONNRESET") {
              console.error("[ws proxy]", err.message);
            }
          });
        },
      },
      "/login": "http://127.0.0.1:8520",
      "/logout": "http://127.0.0.1:8520",
      "/auth": "http://127.0.0.1:8520",
    },
  },
});
