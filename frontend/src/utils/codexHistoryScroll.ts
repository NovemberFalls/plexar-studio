// User intent, not terminal onScroll alone, crosses into saved conversation.
// xterm also emits scroll events while replaying output or resizing its buffer.
export interface ScrollSubscription { dispose: () => void }
export interface UpwardScrollOptions {
  enabled: () => boolean;
  atTop: () => boolean;
  onHistory: () => void;
  subscribeScroll?: (callback: () => void) => ScrollSubscription | null | undefined | void;
}

export function attachUpwardHistoryScroll(element: HTMLElement, { enabled, atTop, onHistory, subscribeScroll }: UpwardScrollOptions): { dispose: () => void } {
  let disposed = false;
  let frame: number | null = null;
  let touchY: number | null = null;
  let draggingScrollbar: boolean | Element | null = false;
  let pointerMoved = false;

  const allowed = () => !disposed && enabled();
  const cross = (event?: Event): boolean => {
    if (!allowed() || !atTop()) return false;
    event?.preventDefault();
    event?.stopImmediatePropagation();
    onHistory();
    return true;
  };
  const checkAfterScroll = () => {
    if (frame !== null) cancelAnimationFrame(frame);
    frame = requestAnimationFrame(() => { frame = null; cross(); });
  };
  const wheel = (event: WheelEvent) => {
    if (event.deltaY >= 0 || event.ctrlKey || event.metaKey || !allowed()) return;
    if (!cross(event)) checkAfterScroll();
  };
  const key = (event: KeyboardEvent) => {
    if (event.key !== "PageUp" || event.altKey || event.ctrlKey || event.metaKey || !allowed()) return;
    if (!cross(event)) checkAfterScroll();
  };
  const touchStart = (event: TouchEvent) => { touchY = event.touches.length === 1 ? event.touches[0].clientY : null; };
  const touchMove = (event: TouchEvent) => {
    if (touchY === null || event.touches.length !== 1) return;
    const nextY = event.touches[0].clientY;
    if (nextY > touchY + 3 && allowed() && !cross(event)) checkAfterScroll();
    touchY = nextY;
  };
  const touchEnd = () => { touchY = null; };
  const pointerDown = (event: PointerEvent) => {
    const eventTarget = event.target as Element;
    const target = eventTarget.closest?.(".xterm-viewport, .xterm-scrollable-element, .scrollbar, .slider") || element;
    const bounds = target.getBoundingClientRect();
    draggingScrollbar = event.pointerType !== "touch" && (eventTarget.closest?.(".scrollbar, .slider") || event.clientX >= bounds.right - 20);
    pointerMoved = false;
  };
  const pointerMove = () => { if (draggingScrollbar) pointerMoved = true; };
  const pointerEnd = () => { draggingScrollbar = false; pointerMoved = false; };
  const scroll = () => { if (draggingScrollbar && pointerMoved) cross(); };

  element.addEventListener("wheel", wheel, { capture: true, passive: false });
  element.addEventListener("keydown", key, true);
  element.addEventListener("touchstart", touchStart, { passive: true });
  element.addEventListener("touchmove", touchMove, { capture: true, passive: false });
  element.addEventListener("touchend", touchEnd);
  element.addEventListener("touchcancel", touchEnd);
  element.addEventListener("pointerdown", pointerDown, true);
  window.addEventListener("pointermove", pointerMove, true);
  window.addEventListener("pointerup", pointerEnd, true);
  element.addEventListener("scroll", scroll, true);
  const subscription = subscribeScroll?.(scroll) as ScrollSubscription | null | undefined;
  return { dispose() {
    disposed = true;
    if (frame !== null) cancelAnimationFrame(frame);
    element.removeEventListener("wheel", wheel, true);
    element.removeEventListener("keydown", key, true);
    element.removeEventListener("touchstart", touchStart);
    element.removeEventListener("touchmove", touchMove, true);
    element.removeEventListener("touchend", touchEnd);
    element.removeEventListener("touchcancel", touchEnd);
    element.removeEventListener("pointerdown", pointerDown, true);
    window.removeEventListener("pointermove", pointerMove, true);
    window.removeEventListener("pointerup", pointerEnd, true);
    element.removeEventListener("scroll", scroll, true);
    subscription?.dispose();
  } };
}

export interface CodexScrollTerminal {
  buffer: { active: { viewportY: number } };
  onScroll?: (callback: () => void) => ScrollSubscription;
}

export function attachCodexHistoryScroll(terminal: CodexScrollTerminal, element: HTMLElement, options: Pick<UpwardScrollOptions, "enabled" | "onHistory"> & Partial<UpwardScrollOptions>): { dispose: () => void } {
  return attachUpwardHistoryScroll(element, {
    ...options,
    atTop: () => terminal.buffer.active.viewportY === 0,
    subscribeScroll: (callback: () => void) => terminal.onScroll?.(callback),
  });
}
