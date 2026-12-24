import { describe, expect, it } from "vitest";
import { SavedFiles } from "../state/savedFiles";

describe("SavedFiles", () => {
  it("lets a file reopened after the other tab closed be saved without asking", () => {
    const files = new SavedFiles();
    files.opening("a");
    files.wrote("a", "/bench.sr");
    files.opening("b");
    expect(files.ofOtherTabs("b", files.lastInSync("b", "/bench.sr"), ["b"])).toEqual([]);
    expect(files.ofOtherTabs("b", files.now(), ["a", "b"])).toEqual(["/bench.sr"]);
  });

  it("does not take a save to another file for one to the tab's own", () => {
    const files = new SavedFiles();
    files.opening("a");
    files.opening("b");
    files.wrote("a", "/bench.sr");
    files.wrote("b", "/other.sr");
    expect(files.ofOtherTabs("b", files.lastInSync("b", "/bench.sr"), ["b"])).toEqual(["/bench.sr"]);
    files.wrote("b", "/bench.sr");
    expect(files.ofOtherTabs("b", files.lastInSync("b", "/bench.sr"), ["b"])).toEqual([]);
  });
});
