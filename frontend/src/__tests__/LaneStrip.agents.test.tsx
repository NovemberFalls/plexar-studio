import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import LaneStrip from "../components/shell/LaneStrip";

const lead = { id: "1", name: "implementor", terminalId: "t1", status: "running" };
const agent = { id: "2", name: "FW-Docs", terminalId: "t2", status: "running", parentTerminalId: "t1" };
const nested = { id: "3", name: "FW-Sub", terminalId: "t3", status: "running", parentTerminalId: "t2" };
const orphan = { id: "4", name: "orphan", terminalId: "t4", status: "running", parentTerminalId: "gone" };
const chip = (name: string) => screen.queryByLabelText(`Select session ${name}`);

describe("LaneStrip agents toggle", () => {
  it("hides only sessions whose orchestrator is present, and says how many", () => {
    const onToggleAgents = vi.fn();
    const props = { sessions: [lead, agent, nested, orphan], onToggleAgents };
    const { rerender } = render(<LaneStrip {...props} showAgents />);
    expect(chip("FW-Docs")).not.toBeNull();
    const toggle = screen.getByRole("button", { name: "Show agents" });
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    expect(toggle.textContent).toContain("Agents 2");
    fireEvent.click(toggle);
    expect(onToggleAgents).toHaveBeenCalledOnce();

    rerender(<LaneStrip {...props} showAgents={false} />);
    expect(chip("implementor")).not.toBeNull();
    expect(chip("orphan")).not.toBeNull();
    expect(chip("FW-Docs")).toBeNull();
    expect(chip("FW-Sub")).toBeNull();
    expect(screen.getByRole("button", { name: "Show agents" }).getAttribute("aria-pressed")).toBe("false");
  });

  it("shows no toggle when there are no agents", () => {
    render(<LaneStrip sessions={[lead, orphan]} onToggleAgents={() => {}} />);
    expect(screen.queryByRole("button", { name: "Show agents" })).toBeNull();
  });
});
