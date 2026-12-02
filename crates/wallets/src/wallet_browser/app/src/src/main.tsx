import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import "./styles/reset.css";
import "./styles/global.css";

import { App } from "./App.tsx";
import { takeSessionTokenFromUrl } from "./utils/helpers.ts";

takeSessionTokenFromUrl();
// A new session URL pasted into an open tab changes only the fragment; reload to start fresh.
window.addEventListener("hashchange", () => window.location.reload());

const rootElement = document.getElementById("root");

if (rootElement) {
  createRoot(rootElement).render(
    <StrictMode>
      <App />
    </StrictMode>,
  );
} else {
  throw new Error('Root element with id "root" not found');
}
