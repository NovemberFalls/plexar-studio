import { installApiBase } from "./apiBase";
installApiBase();
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./index.css";
import App from "./App.tsx";
import PopoutTerminal from "./components/PopoutTerminal.tsx";
import { ThemeProvider } from "./hooks/useTheme";
import ErrorBoundary from "./components/ErrorBoundary";
import { ModelCatalogProvider } from "./modelCatalog";

const params = new URLSearchParams(window.location.search);
const popoutTerminalId = params.get("popout");
const popoutName = params.get("name") || "Terminal";
const popoutModel = params.get("model") || "";

createRoot(document.getElementById("root") as HTMLElement).render(
  <StrictMode>
    <ErrorBoundary>
      <ThemeProvider>
        <ModelCatalogProvider>
          {popoutTerminalId ? (
            <PopoutTerminal
              terminalId={popoutTerminalId}
              name={popoutName}
              model={popoutModel}
            />
          ) : (
            <App />
          )}
        </ModelCatalogProvider>
      </ThemeProvider>
    </ErrorBoundary>
  </StrictMode>
);
