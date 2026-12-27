import { useEffect } from "react";
import { toggleDictation, cancelDictation } from "../../hooks/useDictation";
import type { DictationDeps } from "../../hooks/useDictation";

const SHIFT_LAYOUT_KEYS: Record<string, number> = {
  "!": 1, "@": 2, "#": 3, "$": 4, "%": 5, "^": 6, "&": 7, "*": 8,
};

export interface UseWorkspaceShortcutsParams {
  activeIds: ReadonlyArray<string | number | null>;
  layout: number;
  pageStart: number;
  scrollMode: boolean;
  gridPageCount: number;
  paneRefs: { readonly current: ReadonlyArray<{ focus: () => void } | null> };
  onNewSession: () => void;
  onToggleSidebar: () => void;
  onOpenPalette: () => void;
  onSetLayout: (n: number) => void;
  setPage: (updater: (prev: number) => number) => void;
  zoomIn: () => void;
  zoomOut: () => void;
  zoomReset: () => void;
  dictationDepsRef?: { readonly current: () => DictationDeps };
  dictationStatusRef?: { readonly current: string };
}

export function useWorkspaceShortcuts(params: UseWorkspaceShortcutsParams): void {
  const {
    activeIds, layout, pageStart, scrollMode, gridPageCount,
    paneRefs, onNewSession, onToggleSidebar, onOpenPalette,
    onSetLayout, setPage, zoomIn, zoomOut, zoomReset,
    dictationDepsRef, dictationStatusRef,
  } = params;

  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      if (e.ctrlKey && e.shiftKey && e.code === "Space") {
        e.preventDefault();
        if (dictationDepsRef) toggleDictation(dictationDepsRef.current());
        return;
      }
      if (e.key === "Escape" && dictationStatusRef?.current === "recording") {
        e.preventDefault();
        cancelDictation();
        return;
      }
      if (e.ctrlKey && e.shiftKey && e.key === "N") {
        e.preventDefault();
        onNewSession();
      }
      if (e.ctrlKey && e.shiftKey && (e.key === "B" || e.key === "E")) {
        e.preventDefault();
        onToggleSidebar();
      }
      if (e.ctrlKey && !e.shiftKey && (e.key === "k" || e.key === "K")) {
        e.preventDefault();
        onOpenPalette();
      }
      if (e.ctrlKey && e.shiftKey && Object.hasOwn(SHIFT_LAYOUT_KEYS, e.key)) {
        e.preventDefault();
        onSetLayout(SHIFT_LAYOUT_KEYS[e.key]);
      }
      if (e.ctrlKey && e.shiftKey && (e.key === "PageUp" || e.key === "PageDown")) {
        e.preventDefault();
        const step = e.key === "PageDown" ? 1 : -1;
        if (!scrollMode) setPage((p) => Math.max(0, Math.min(p + step, gridPageCount - 1)));
      }
      if (e.ctrlKey && !e.shiftKey && e.key >= "1" && e.key <= "8") {
        const i = parseInt(e.key) - 1;
        if (i < layout && activeIds[pageStart + i] != null) {
          e.preventDefault();
          paneRefs.current[pageStart + i]?.focus();
        }
      }
      if (e.ctrlKey && !e.shiftKey && (e.key === "=" || e.key === "+")) {
        e.preventDefault();
        zoomIn();
      }
      if (e.ctrlKey && !e.shiftKey && e.key === "-") {
        e.preventDefault();
        zoomOut();
      }
      if (e.ctrlKey && !e.shiftKey && e.key === "0") {
        e.preventDefault();
        zoomReset();
      }
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [
    activeIds, layout, pageStart, scrollMode, gridPageCount,
    paneRefs, onNewSession, onToggleSidebar, onOpenPalette,
    onSetLayout, setPage, zoomIn, zoomOut, zoomReset,
    dictationDepsRef, dictationStatusRef,
  ]);

  useEffect(() => {
    const handler = (e: WheelEvent) => {
      if (!e.ctrlKey) return;
      e.preventDefault();
      if (e.deltaY < 0) zoomIn();
      else if (e.deltaY > 0) zoomOut();
    };
    window.addEventListener("wheel", handler, { passive: false });
    return () => window.removeEventListener("wheel", handler);
  }, [zoomIn, zoomOut]);
}