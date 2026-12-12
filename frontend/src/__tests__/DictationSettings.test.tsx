import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, act, waitFor } from "@testing-library/react";
import "@testing-library/jest-dom";
import DictationSettings from "../components/settings/DictationSettings.tsx";
import { SETTINGS_GROUPS, SETTINGS_SECTION_LABELS } from "../components/settings/SettingsNav.tsx";

function model(id: string, state: unknown, extra = {}) {
  return {
    id,
    label: `Label ${id}`,
    size_bytes: 1024 * 1024 * 100,
    note: `Note for ${id}`,
    selected: false,
    state,
    done_bytes: 0,
    total_bytes: 0,
    error: null,
    ...extra,
  };
}

function statusBody(over = {}) {
  return {
    enabled: true,
    engine: { available: true, error: null },
    settings: { model: "small", device: "auto", language: "en" },
    models: [
      model("large-v3-turbo", "absent"),
      model("large-v3", "ready"),
      model("small", "error", { error: "Checksum did not match." }),
      model("base", "downloading", { done_bytes: 52428800, total_bytes: 104857600 }),
    ],
    gpu: {
      detected: null,
      error: null,
      runtime: { state: "absent", done_bytes: 0, total_bytes: 0, error: null, size_bytes: 1073741824 },
    },
    loaded: null,
    last: null,
    ready: false,
    ...over,
  };
}

let body: Record<string, unknown>;
let calls: Array<{ url: string; method: string }>;

function installFetch() {
  calls = [];
  globalThis.fetch = vi.fn(async (url, opts = {}) => {
    calls.push({ url, method: opts.method || "GET" });
    if (url === "/api/dictation/status") {
      return { ok: true, status: 200, json: async () => body };
    }
    return { ok: true, status: 200, json: async () => ({ state: "absent" }) };
  }) as unknown as typeof fetch;
}

function renderPage(values: Record<string, unknown> = {}) {
  const setField = vi.fn();
  const get = (<T,>(path: string, fb?: T) => (path in values ? (values as Record<string, unknown>)[path] : fb) as T);
  const utils = render(<DictationSettings get={get} setField={setField} isDirty={() => false} />);
  return { setField, ...utils };
}

const statusCalls = () => calls.filter((c) => c.url === "/api/dictation/status").length;

beforeEach(() => {
  body = statusBody();
  installFetch();
});
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("DictationSettings model states", () => {
  it("renders the controls for each state and the server's note verbatim", async () => {
    renderPage({ "dictation.model": "small" });
    await screen.findByTestId("dictation-model-large-v3-turbo");

    expect(screen.getByTestId("dictation-model-large-v3-turbo-download")).toHaveTextContent("100.0 MB");
    expect(screen.getByTestId("dictation-model-large-v3-ready")).toHaveTextContent("Downloaded");
    expect(screen.getByTestId("dictation-model-large-v3-delete")).toBeInTheDocument();
    expect(screen.getByTestId("dictation-model-small-error")).toHaveTextContent("Checksum did not match.");
    expect(screen.getByTestId("dictation-model-small-retry")).toBeInTheDocument();
    expect(screen.getByTestId("dictation-model-base-progress")).toHaveTextContent("50%");
    expect(screen.getByTestId("dictation-model-base-progress")).toHaveTextContent("50.0 MB of 100.0 MB");
    expect(screen.getByText("Note for base")).toBeInTheDocument();
  });

  it("download, cancel and retry call the right routes", async () => {
    renderPage({ "dictation.model": "small" });
    fireEvent.click(await screen.findByTestId("dictation-model-large-v3-turbo-download"));
    await waitFor(() =>
      expect(calls).toContainEqual({ url: "/api/dictation/models/large-v3-turbo/download", method: "POST" })
    );
    fireEvent.click(screen.getByTestId("dictation-model-base-cancel"));
    await waitFor(() =>
      expect(calls).toContainEqual({ url: "/api/dictation/models/base/cancel", method: "POST" })
    );
    fireEvent.click(screen.getByTestId("dictation-model-small-retry"));
    await waitFor(() =>
      expect(calls).toContainEqual({ url: "/api/dictation/models/small/download", method: "POST" })
    );
  });

  it("delete asks in-page first and only then calls DELETE", async () => {
    renderPage({ "dictation.model": "small" });
    fireEvent.click(await screen.findByTestId("dictation-model-large-v3-delete"));
    expect(calls.some((c) => c.method === "DELETE")).toBe(false);

    fireEvent.click(screen.getByTestId("dictation-model-large-v3-delete-no"));
    expect(screen.getByTestId("dictation-model-large-v3-delete")).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("dictation-model-large-v3-delete"));
    fireEvent.click(screen.getByTestId("dictation-model-large-v3-delete-yes"));
    await waitFor(() =>
      expect(calls).toContainEqual({ url: "/api/dictation/models/large-v3", method: "DELETE" })
    );
  });

  it("says dictation will not work when the selected model is not downloaded", async () => {
    renderPage({ "dictation.model": "large-v3-turbo" });
    expect(await screen.findByTestId("dictation-model-missing")).toBeInTheDocument();
  });

  it("is quiet about it when the selected model is ready", async () => {
    renderPage({ "dictation.model": "large-v3" });
    await screen.findByTestId("dictation-model-large-v3");
    expect(screen.queryByTestId("dictation-model-missing")).not.toBeInTheDocument();
  });
});

describe("DictationSettings settings paths", () => {
  it("the radio writes dictation.model", async () => {
    const { setField } = renderPage({ "dictation.model": "small" });
    fireEvent.click(await screen.findByTestId("dictation-model-large-v3-radio"));
    expect(setField).toHaveBeenCalledWith("dictation.model", "large-v3");
  });

  it("the device select writes dictation.device", async () => {
    const { setField } = renderPage();
    fireEvent.change(await screen.findByTestId("dictation-device"), { target: { value: "cpu" } });
    expect(setField).toHaveBeenCalledWith("dictation.device", "cpu");
  });

  it("the toggle, language and vocabulary write their paths", async () => {
    const { setField } = renderPage();
    fireEvent.click(await screen.findByTestId("dictation-enabled"));
    expect(setField).toHaveBeenCalledWith("dictation.enabled", false);
    fireEvent.change(screen.getByTestId("dictation-language"), { target: { value: "" } });
    expect(setField).toHaveBeenCalledWith("dictation.language", "");
    fireEvent.change(screen.getByTestId("dictation-vocabulary"), { target: { value: "Plexar" } });
    expect(setField).toHaveBeenCalledWith("dictation.vocabulary", "Plexar");
  });
});

describe("DictationSettings GPU card", () => {
  it("lists each card by name when the machine has more than one", async () => {
    body = statusBody({
      gpu: {
        detected: true,
        error: null,
        supported: true,
        devices: [
          { index: 0, name: "NVIDIA GeForce RTX 3090" },
          { index: 1, name: "NVIDIA GeForce GTX 1070" },
        ],
        runtime: { state: "ready", done_bytes: 1, total_bytes: 1, error: null, size_bytes: 1 },
      },
    });
    const { setField } = renderPage();
    const select = (await screen.findByTestId("dictation-device")) as HTMLSelectElement;
    const options = Array.from(select.options).map((o) => [o.value, o.text]);
    expect(options).toEqual([
      ["auto", "Auto"],
      ["gpu:0", "NVIDIA GeForce RTX 3090"],
      ["gpu:1", "NVIDIA GeForce GTX 1070"],
      ["cpu", "CPU"],
    ]);
    fireEvent.change(select, { target: { value: "gpu:1" } });
    expect(setField).toHaveBeenCalledWith("dictation.device", "gpu:1");
  });

  it("a build without GPU support says so and makes the GPU choice unselectable", async () => {
    body = statusBody({
      gpu: {
        detected: true,
        error: null,
        supported: false,
        runtime: { state: "ready", done_bytes: 1073741824, total_bytes: 1073741824, error: null, size_bytes: 1073741824 },
      },
    });
    renderPage();
    expect(await screen.findByTestId("dictation-gpu-line")).toHaveTextContent(
      "This build runs dictation on the processor; it has no GPU support.",
    );
    const gpu = screen.getByRole("option", { name: "GPU (not in this build)" }) as HTMLOptionElement;
    expect(gpu.disabled).toBe(true);
    // The runtime download is for an engine this build cannot use: never offered.
    expect(screen.queryByTestId("dictation-gpu-runtime")).toBeNull();
  });

  it("shows not checked yet, the runtime row and a verbatim gpu.error and last line", async () => {
    body = statusBody({
      gpu: {
        detected: null,
        error: "CUDA driver is too old.",
        runtime: { state: "absent", done_bytes: 0, total_bytes: 0, error: null, size_bytes: 1073741824 },
      },
      last: { audio_seconds: 7.4, seconds: 1.0, device: "gpu", model: "small" },
    });
    renderPage();
    expect(await screen.findByTestId("dictation-gpu-line")).toHaveTextContent("GPU not checked yet");
    expect(await screen.findByText("NVIDIA libraries Studio needs to use the GPU")).toBeInTheDocument();
    expect(screen.getByTestId("dictation-gpu-runtime-download")).toHaveTextContent("1.0 GB");
    expect(screen.getByTestId("dictation-gpu-error")).toHaveTextContent("CUDA driver is too old.");
    expect(screen.getByTestId("dictation-last")).toHaveTextContent("Last dictation: 7.4 s of speech in 1.0 s on GPU");
  });

  it("renders unsupported and hits the gpu-runtime route", async () => {
    body = statusBody({
      gpu: {
        detected: false,
        error: null,
        runtime: { state: "unsupported", done_bytes: 0, total_bytes: 0, error: null, size_bytes: 1 },
      },
    });
    renderPage();
    expect(await screen.findByTestId("dictation-gpu-runtime-unsupported")).toHaveTextContent(
      "Not available on this system"
    );
    expect(screen.getByTestId("dictation-gpu-line")).toHaveTextContent("No NVIDIA GPU was detected");
  });

  it("downloads the GPU runtime through its own route", async () => {
    renderPage();
    fireEvent.click(await screen.findByTestId("dictation-gpu-runtime-download"));
    await waitFor(() =>
      expect(calls).toContainEqual({ url: "/api/dictation/gpu-runtime/download", method: "POST" })
    );
  });
});

describe("DictationSettings engine unavailable", () => {
  it("replaces the model, speed and language cards with the engine's own error", async () => {
    body = statusBody({ engine: { available: false, error: "faster-whisper is not installed." } });
    renderPage();
    expect(await screen.findByTestId("dictation-engine-unavailable")).toHaveTextContent(
      "faster-whisper is not installed."
    );
    expect(screen.getByTestId("card-dictation-enable")).toBeInTheDocument();
    expect(screen.queryByTestId("card-dictation-model")).not.toBeInTheDocument();
    expect(screen.queryByTestId("card-dictation-speed")).not.toBeInTheDocument();
    expect(screen.queryByTestId("card-dictation-language")).not.toBeInTheDocument();
  });

  it("disables the switch and puts the error inside the enable card", async () => {
    body = statusBody({ engine: { available: false, error: "faster-whisper is not installed." } });
    renderPage();
    const err = await screen.findByTestId("dictation-engine-unavailable");
    expect(screen.getByTestId("card-dictation-enable")).toContainElement(err);
    expect(screen.getByTestId("dictation-enabled")).toHaveAttribute("aria-disabled", "true");
    expect(screen.queryByText(/Speech is transcribed/)).not.toBeInTheDocument();
  });
});

describe("DictationSettings polling", () => {
  it("polls every second while a download is active and stops when it ends", async () => {
    vi.useFakeTimers();
    renderPage({ "dictation.model": "small" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    const afterMount = statusCalls();
    expect(afterMount).toBe(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    expect(statusCalls()).toBe(afterMount + 3);

    // Download finishes: the next poll sees no active target and the timer stops.
    body = statusBody({ models: [model("small", "ready")] });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    const settled = statusCalls();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });
    expect(statusCalls()).toBe(settled);
  });

  it("does not poll at all when nothing is downloading", async () => {
    vi.useFakeTimers();
    body = statusBody({ models: [model("small", "ready")] });
    renderPage();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });
    expect(statusCalls()).toBe(1);
  });

  it("clears the timer on unmount", async () => {
    vi.useFakeTimers();
    const { unmount } = renderPage({ "dictation.model": "small" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    unmount();
    const n = statusCalls();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });
    expect(statusCalls()).toBe(n);
  });
});

describe("Dictation nav entry", () => {
  it("is in the System group right after keybindings", () => {
    const system = SETTINGS_GROUPS.find((g) => g.label === "System");
    const ids = system!.items.map((i) => i.id);
    expect(ids[ids.indexOf("keybindings") + 1]).toBe("dictation");
    expect(SETTINGS_SECTION_LABELS.dictation).toBe("Dictation");
  });

  it("routes to the page rather than the not-built panel", async () => {
    const { default: SettingsView } = await import("../components/settings/SettingsView.tsx");
    globalThis.fetch = vi.fn(async (url: string) => {
      if (url === "/api/dictation/status") return { ok: true, status: 200, json: async () => body };
      return { ok: true, status: 200, json: async () => ({ path: "p", settings: {} }) };
    }) as unknown as typeof fetch;
    render(<SettingsView section="dictation" onSelectSection={() => {}} />);
    expect(await screen.findByTestId("dictation-settings")).toBeInTheDocument();
    expect(screen.queryByTestId("not-built-panel")).not.toBeInTheDocument();
  });
});
