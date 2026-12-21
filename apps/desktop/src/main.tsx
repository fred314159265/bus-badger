import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "@fontsource/ibm-plex-sans/400.css";
import "@fontsource/ibm-plex-sans/500.css";
import "@fontsource/ibm-plex-sans/600.css";
import "@fontsource/jetbrains-mono/400.css";
import "@fontsource/jetbrains-mono/500.css";
import "@fontsource/jetbrains-mono/600.css";
import "./styles/tokens.css";
import "./styles/app.css";
import { App } from "./App";
import { logFrontendEvent } from "./backend/api";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { StandaloneJsStudio } from "./components/StandaloneJsStudio";

window.addEventListener("error", (ev) => {
  const loc = ev.filename ? ` (${ev.filename}:${ev.lineno}:${ev.colno})` : "";
  const stack = ev.error instanceof Error && ev.error.stack ? ` :: ${ev.error.stack}` : "";
  logFrontendEvent("window.error", `${ev.message}${loc}${stack}`, "ERROR");
});

window.addEventListener("unhandledrejection", (ev) => {
  const reason =
    ev.reason instanceof Error
      ? `${ev.reason.message}${ev.reason.stack ? ` :: ${ev.reason.stack}` : ""}`
      : String(ev.reason);
  logFrontendEvent("unhandledrejection", reason, "ERROR");
});

const isStandaloneJs =
  new URLSearchParams(window.location.search).get("standalone") === "js_studio";

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <ErrorBoundary boundaryName={isStandaloneJs ? "StandaloneJsStudio" : "App"}>
      {isStandaloneJs ? <StandaloneJsStudio /> : <App />}
    </ErrorBoundary>
  </StrictMode>
);
