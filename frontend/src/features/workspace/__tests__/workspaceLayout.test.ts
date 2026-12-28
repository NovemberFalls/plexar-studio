import { describe, it, expect } from "vitest";
import {
  computeFillTracks,
  computeLayout,
  normalizeWorkdir,
  locationKey,
  dedupeLocations,
  placeInView,
  buildRenderItems,
} from "../layoutGrid";

describe("computeFillTracks", () => {
  it("returns exact tracks for simple cases", () => {
    expect(computeFillTracks(2, [1, 2])).toEqual({ tracks: 2, exact: true });
    expect(computeFillTracks(4, [3])).toEqual({ tracks: 12, exact: true });
    expect(computeFillTracks(4, [6])).toEqual({ tracks: 4, exact: true });
  });

  it("falls back to layout when LCM exceeds MAX_FILL_TRACKS", () => {
    expect(computeFillTracks(8, [5, 7, 8])).toEqual({ tracks: 8, exact: false });
  });
});

describe("computeLayout", () => {
  it("returns correct area counts for n=1..9", () => {
    for (let n = 1; n <= 9; n++) {
      const { areas } = computeLayout(n, false);
      expect(areas.length).toBe(n > 8 ? 8 : n);
    }
  });

  it("mirrors featured column on flip for n=3,5,7", () => {
    const l3 = computeLayout(3, false);
    const l3f = computeLayout(3, true);
    expect(l3.areas[0].col).toBe("1 / 2");
    expect(l3f.areas[0].col).toBe("2 / 3");

    const l5 = computeLayout(5, false);
    const l5f = computeLayout(5, true);
    expect(l5.areas[0].col).toBe("1 / 2");
    expect(l5f.areas[0].col).toBe("2 / 3");

    const l7 = computeLayout(7, false);
    const l7f = computeLayout(7, true);
    expect(l7.areas[0].col).toBe("1 / 2");
    expect(l7f.areas[0].col).toBe("3 / 4");
  });
});

describe("normalizeWorkdir", () => {
  it("converts forward slashes to backslashes and strips trailing separator", () => {
    expect(normalizeWorkdir("C:/Code/App/")).toBe("C:\\Code\\App");
    expect(normalizeWorkdir("/home/User/Proj")).toBe("\\home\\User\\Proj");
  });

  it("returns empty string for non-string or empty input", () => {
    expect(normalizeWorkdir("")).toBe("");
    expect(normalizeWorkdir(null)).toBe("");
    expect(normalizeWorkdir(undefined)).toBe("");
    expect(normalizeWorkdir(123)).toBe("");
  });
});

describe("locationKey", () => {
  it("lowercases Windows drive paths", () => {
    expect(locationKey("C:/Code/App/")).toBe("c:\\code\\app");
  });

  it("does not lowercase Unix paths", () => {
    expect(locationKey("/home/User/Proj/")).toBe("\\home\\User\\Proj");
  });
});

describe("dedupeLocations", () => {
  it("drops duplicates by locationKey, keeping first bypassPermissions", () => {
    const locs = [
      { path: "C:/Code/App", bypassPermissions: true },
      { path: "c:\\code\\app", bypassPermissions: false },
      { path: "/home/User/Proj" },
      { path: "/home/User/Proj/" },
    ];
    const result = dedupeLocations(locs);
    expect(result).toHaveLength(2);
    expect(result[0].bypassPermissions).toBe(true);
    expect(result[1].path).toBe("/home/User/Proj");
  });

  it("drops empty paths", () => {
    const locs = [{ path: "" }, { path: "C:/x" }];
    expect(dedupeLocations(locs)).toHaveLength(1);
  });
});

describe("placeInView", () => {
  it("returns same ref if id already present", () => {
    const ids = ["a", "b", null];
    const result = placeInView(ids, "a", 0);
    expect(result).toBe(ids);
  });

  it("fills first empty slot at or after from", () => {
    const ids = ["a", null, "c"];
    const result = placeInView(ids, "b", 1);
    expect(result).toEqual(["a", "b", "c"]);
  });

  it("pads with nulls when from > ids.length", () => {
    const ids = ["a"];
    const result = placeInView(ids, "b", 3);
    expect(result).toEqual(["a", null, null, "b"]);
  });
});

describe("buildRenderItems", () => {
  it("grid mode offsets slots by pageStart with empty spans", () => {
    const result = buildRenderItems({
      scrollMode: false,
      layout: 4,
      pageStart: 2,
      fillWidth: false,
      activeIds: [1, 2, 3, 4],
      sessions: [],
      gitStatuses: {},
      groupOrder: [],
    });
    expect(result.items).toHaveLength(4);
    expect(result.items[0]).toEqual({ type: "slot", idx: 2 });
    expect(result.items[3]).toEqual({ type: "slot", idx: 5 });
    expect(result.tracks).toBe(4);
    expect(result.spans.size).toBe(0);
  });

  it("scroll mode skips nulls, uses 'No folder', pulls branch from gitStatuses", () => {
    const sessions = [
      { id: 1, name: "s1", terminalId: "t1", workdir: "/home/a" },
      { id: 2, name: "s2", terminalId: "t2", workdir: "" },
    ];
    const result = buildRenderItems({
      scrollMode: true,
      layout: 4,
      pageStart: 0,
      fillWidth: false,
      activeIds: [1, null, 2],
      sessions,
      gitStatuses: { "\\home\\a": { git: true, branch: "main" } },
      groupOrder: [],
    });
    const headers = result.items.filter((i) => i.type === "header");
    expect(headers).toHaveLength(2);
    expect(headers[0]).toMatchObject({ folder: "\\home\\a", label: "a", branch: "main" });
    expect(headers[1]).toMatchObject({ folder: "", label: "No folder", branch: null });
  });

  it("respects groupOrder (unknown last in insertion order)", () => {
    const sessions = [
      { id: 1, name: "s1", terminalId: "t1", workdir: "/b" },
      { id: 2, name: "s2", terminalId: "t2", workdir: "/a" },
    ];
    const result = buildRenderItems({
      scrollMode: true,
      layout: 4,
      pageStart: 0,
      fillWidth: false,
      activeIds: [1, 2],
      sessions,
      gitStatuses: {},
      groupOrder: ["\\a"],
    });
    const headers = result.items.filter((i) => i.type === "header");
    expect(headers[0].folder).toBe("\\a");
    expect(headers[1].folder).toBe("\\b");
  });

  it("checks tracks/spans for fillWidth true and false", () => {
    const sessions = [
      { id: 1, name: "s1", terminalId: "t1", workdir: "/a" },
      { id: 2, name: "s2", terminalId: "t2", workdir: "/b" },
    ];
    const noFill = buildRenderItems({
      scrollMode: true,
      layout: 4,
      pageStart: 0,
      fillWidth: false,
      activeIds: [1, 2],
      sessions,
      gitStatuses: {},
      groupOrder: [],
    });
    expect(noFill.tracks).toBe(4);
    expect(noFill.spans.get(0)).toBe(1);

    const withFill = buildRenderItems({
      scrollMode: true,
      layout: 4,
      pageStart: 0,
      fillWidth: true,
      activeIds: [1, 2],
      sessions,
      gitStatuses: {},
      groupOrder: [],
    });
    expect(withFill.tracks).toBe(4);
    expect(withFill.spans.get(0)).toBe(4);
  });
});