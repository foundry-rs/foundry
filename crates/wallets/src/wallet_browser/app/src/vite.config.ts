import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [react()],
  // `pnpm dev` serves the app from Vite, so forward API calls to a server on the default port.
  server: {
    // Leave CORS to the Rust server; Vite's default allows any loopback origin.
    cors: false,
    proxy: {
      "/api": {
        target: "http://127.0.0.1:9545",
        changeOrigin: true,
        // Answer 404 to non-loopback clients, such as LAN devices when Vite runs with `--host`.
        bypass: (req) =>
          /^(127\.|::1$|::ffff:127\.)/.test(req.socket.remoteAddress ?? "") ? undefined : false,
      },
    },
  },
  build: {
    outDir: "../assets",
    emptyOutDir: true,
    assetsDir: ".",
    sourcemap: true,
    cssCodeSplit: false,
    modulePreload: false,
    rollupOptions: {
      input: "index.html",
      output: {
        codeSplitting: false,
        manualChunks: undefined,
        entryFileNames: "main.js",
        chunkFileNames: "main.js",
        assetFileNames: (assetInfo) =>
          assetInfo.name?.endsWith(".css") ? "styles.css" : "[name][extname]",
      },
    },
  },
});
