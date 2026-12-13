import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen, fireEvent, cleanup } from "@testing-library/react";
import WhatsNewDialog, {
  parseChangelog, pickEntry, shouldOpenWhatsNew, WHATS_NEW_KEY,
} from "../components/WhatsNewDialog.tsx";
import UpdatesSettings from "../components/settings/UpdatesSettings.tsx";

const SRC = [
  "# Changelog", "", "## [2.0.0] - 2026-02-02", "",
  "Lead line one", "continues here.", "",
  "### Added", "- **Bold lead.** First item", "  continued text.", "- Second item", "",
  "### Fixed", "- A fix", "",
  "## [1.0.0] - 2026-01-01", "", "Old lead", "",
].join("\r\n");

beforeEach(() => {
  cleanup();
  localStorage.clear();
  vi.stubEnv("VITE_APP_VERSION", "2.0.0");
  vi.stubGlobal("fetch", vi.fn(async () => ({ ok: false })));
});

describe("parser", () => {
  it("picks the entry for the version, falling back to the first", () => {
    const entries = parseChangelog(SRC);
    expect(entries.map((e) => e.version)).toEqual(["2.0.0", "1.0.0"]);
    expect(pickEntry(entries, "1.0.0")?.lead).toEqual(["Old lead"]);
    expect(pickEntry(entries, "9.9.9")?.version).toBe("2.0.0");
  });

  it("renders title, lead, sections, bullets with continuations, and bold", () => {
    render(<WhatsNewDialog onClose={() => {}} source={SRC} version="2.0.0" />);
    const dialog = screen.getByRole("dialog");
    expect(dialog.getAttribute("aria-modal")).toBe("true");
    expect(screen.getByText("What's new in Plexar Studio 2.0.0")).toBeTruthy();
    expect(screen.getByText("Lead line one continues here.")).toBeTruthy();
    expect(screen.getByText("Added")).toBeTruthy();
    expect(screen.getByText("Bold lead.").tagName).toBe("STRONG");
    expect(screen.getByText(/First item continued text\./)).toBeTruthy();
    expect(screen.queryByText("Old lead")).toBeNull();
  });
});

describe("open-once", () => {
  it("fresh install records the version without opening", () => {
    expect(shouldOpenWhatsNew("2.0.0")).toBe(false);
    expect(localStorage.getItem(WHATS_NEW_KEY)).toBe("2.0.0");
  });

  it("upgrade opens; closing records so it does not open again", () => {
    localStorage.setItem(WHATS_NEW_KEY, "1.0.0");
    expect(shouldOpenWhatsNew("2.0.0")).toBe(true);
    const onClose = vi.fn();
    render(<WhatsNewDialog onClose={onClose} source={SRC} version="2.0.0" />);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalled();
    expect(localStorage.getItem(WHATS_NEW_KEY)).toBe("2.0.0");
    expect(shouldOpenWhatsNew("2.0.0")).toBe(false);
  });

  it("an existing user with no key (onboarding done) gets it once", () => {
    localStorage.setItem("cockpit-onboarding-suppressed", "true");
    expect(shouldOpenWhatsNew("2.0.0")).toBe(true);
  });

  it("Got it closes and records", () => {
    const onClose = vi.fn();
    render(<WhatsNewDialog onClose={onClose} source={SRC} version="2.0.0" />);
    fireEvent.click(screen.getByText("Got it"));
    expect(onClose).toHaveBeenCalled();
    expect(localStorage.getItem(WHATS_NEW_KEY)).toBe("2.0.0");
  });
});

describe("Settings > Updates", () => {
  it("the What's new button opens the dialog", () => {
    render(<UpdatesSettings />);
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(screen.getByTestId("whats-new"));
    expect(screen.getByRole("dialog")).toBeTruthy();
  });
});
