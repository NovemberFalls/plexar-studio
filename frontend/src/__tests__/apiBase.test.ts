import { describe, it, expect, afterEach } from "vitest";
import { installApiBase, resolveSidecarUrl, _resetApiBaseForTests } from "../apiBase";

const originalFetch = window.fetch;
const originalWebSocket = window.WebSocket;
const originalEventSource = window.EventSource;
const originalLocation = window.location;

const tauriLoc = { protocol: "https:", hostname: "tauri.localhost", host: "tauri.localhost" } as Location;
const browserLoc = { protocol: "http:", hostname: "127.0.0.1", host: "127.0.0.1:8520" } as Location;

afterEach(() => {
  window.fetch = originalFetch;
  window.WebSocket = originalWebSocket;
  window.EventSource = originalEventSource;
  Object.defineProperty(window, "location", { value: originalLocation, configurable: true, writable: true });
  _resetApiBaseForTests();
});

describe("apiBase", () => {
  it("rewrites relative sidecar URLs when served from the Tauri bundle", () => {
    expect(resolveSidecarUrl("/api/events", tauriLoc)).toBe("http://127.0.0.1:8520/api/events");
  });

  it("leaves relative URLs unchanged when served from the browser sidecar origin", () => {
    expect(resolveSidecarUrl("/api/events", browserLoc)).toBe("/api/events");
  });

  it("wraps window.EventSource as SidecarEventSource on Tauri origin and preserves static constants", () => {
    const receivedUrls: string[] = [];
    class FakeEventSource {
      static readonly CONNECTING = 0;
      static readonly OPEN = 1;
      static readonly CLOSED = 2;
      readonly url: string;
      constructor(url: string | URL) {
        this.url = url.toString();
        receivedUrls.push(this.url);
      }
    }

    Object.defineProperty(window, "location", { value: tauriLoc, configurable: true, writable: true });
    window.EventSource = FakeEventSource as unknown as typeof EventSource;
    _resetApiBaseForTests();

    installApiBase();

    expect(window.EventSource.name).toBe("SidecarEventSource");
    expect(window.EventSource.CONNECTING).toBe(0);
    expect(window.EventSource.OPEN).toBe(1);
    expect(window.EventSource.CLOSED).toBe(2);

    const es = new window.EventSource("/api/events");
    expect(es).toBeInstanceOf(FakeEventSource);
    expect(receivedUrls).toEqual(["http://127.0.0.1:8520/api/events"]);
  });
});
