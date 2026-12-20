import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import ChangeReview from "./ChangeReview";

const review = { branch: "feat/x", base: "main", linked: true, dirty: false, files: [{ path: "a.txt", added: 2, removed: 1 }] };
const fetchMock = vi.fn();

beforeEach(() => {
  fetchMock.mockReset();
  fetchMock.mockImplementation(async (url: string, init?: { body?: string }) => {
    const body = (data: unknown, ok = true) => ({ ok, json: async () => data });
    if (url.includes("/diff")) return body({ diff: "+two", truncated: false });
    if (init?.body) return body({ merged: true, removed: true });
    return body(review);
  });
  vi.stubGlobal("fetch", fetchMock);
});

describe("ChangeReview", () => {
  it("lists files and shows a diff on click", async () => {
    render(<ChangeReview sessionId="s1" />);
    fireEvent.click(await screen.findByTestId("review-file-a.txt"));
    expect((await screen.findByTestId("review-diff")).textContent).toBe("+two");
    expect(fetchMock).toHaveBeenCalledWith("/api/review/s1/diff?path=a.txt", undefined);
  });

  it("accepts with the chosen strategy", async () => {
    render(<ChangeReview sessionId="s1" />);
    fireEvent.change(await screen.findByTestId("review-strategy"), { target: { value: "squash" } });
    fireEvent.click(screen.getByTestId("review-accept"));
    await waitFor(() => expect(fetchMock.mock.calls.some(([u, i]) => u === "/api/review/s1/accept" && JSON.parse(i.body).strategy === "squash")).toBe(true));
  });

  it("rejects only after a second confirm click", async () => {
    render(<ChangeReview sessionId="s1" />);
    fireEvent.click(await screen.findByTestId("review-reject"));
    expect(fetchMock.mock.calls.some(([u]) => String(u).endsWith("/reject"))).toBe(false);
    fireEvent.click(screen.getByTestId("review-delete-branch"));
    fireEvent.click(screen.getByTestId("review-reject-confirm"));
    await waitFor(() => expect(fetchMock.mock.calls.some(([u, i]) => u === "/api/review/s1/reject" && JSON.parse(i.body).confirm === true && JSON.parse(i.body).delete_branch === true)).toBe(true));
  });

  it("shows the server's refusal", async () => {
    fetchMock.mockImplementation(async (_u: string, init?: { body?: string }) => init?.body ? { ok: false, json: async () => ({ error: "commit or discard first" }) } : { ok: true, json: async () => review });
    render(<ChangeReview sessionId="s1" />);
    fireEvent.click(await screen.findByTestId("review-accept"));
    expect((await screen.findByTestId("review-error")).textContent).toBe("commit or discard first");
  });
});
