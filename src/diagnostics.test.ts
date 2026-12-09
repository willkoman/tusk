import { describe, expect, it } from "vitest";
import { clientLine, reportFileName, versionLine } from "./diagnostics";

describe("diagnostics helpers", () => {
  it("names the version, platform, and a non-direct channel", () => {
    const base = { version: "0.13.1", os: "windows", arch: "x86_64", logPath: null };
    expect(versionLine({ ...base, channel: "direct" })).toBe("Tusk 0.13.1 · windows x86_64");
    expect(versionLine({ ...base, channel: "flatpak" })).toBe("Tusk 0.13.1 · windows x86_64 · flatpak");
  });

  it("builds a sortable local-time report file name", () => {
    expect(reportFileName(new Date(2026, 11, 9, 14, 3, 7))).toBe("tusk-diagnostics-20261209-140307.txt");
  });

  it("bounds the web view line and strips control characters", () => {
    expect(clientLine("Mozilla/5.0\n Edg/131", 1280.4, 720, 1.25)).toBe("Mozilla/5.0  Edg/131 | 1280x720 @1.25x");
    expect(clientLine("x".repeat(500), 1, 1, 1).length).toBeLessThan(230);
  });
});
