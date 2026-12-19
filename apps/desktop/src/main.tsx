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
import { StandaloneJsStudio } from "./components/StandaloneJsStudio";

const isStandaloneJs =
  new URLSearchParams(window.location.search).get("standalone") === "js_studio";

createRoot(document.getElementById("root")!).render(
  <StrictMode>{isStandaloneJs ? <StandaloneJsStudio /> : <App />}</StrictMode>
);
