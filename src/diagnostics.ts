import type { DiagInfo } from "./commands";

/**
 * Pure helpers for the diagnostics surfaces (status bar version, Settings →
 * Diagnostics). The log itself is written in Rust (`diag.rs`); the frontend only
 * adds its own timings through `commands.diagEvent` and asks for the report.
 */

/** `Tusk 0.13.1 · windows x86_64` (+ `· flatpak` when a package manager owns updates). */
export function versionLine(info: DiagInfo): string {
  const parts = [`Tusk ${info.version}`, `${info.os} ${info.arch}`];
  if (info.channel !== "direct") parts.push(info.channel);
  return parts.join(" · ");
}

/** `tusk-diagnostics-20261209-143007.txt`, in local time: the name a user will look for. */
export function reportFileName(now: Date): string {
  const p = (n: number) => String(n).padStart(2, "0");
  const day = `${now.getFullYear()}${p(now.getMonth() + 1)}${p(now.getDate())}`;
  const time = `${p(now.getHours())}${p(now.getMinutes())}${p(now.getSeconds())}`;
  return `tusk-diagnostics-${day}-${time}.txt`;
}

/** The web view's own description of itself, for the report header. */
export function clientLine(userAgent: string, width: number, height: number, dpr: number): string {
  const ua = userAgent.replace(/[\u0000-\u001f\u007f]/g, " ").slice(0, 200);
  return `${ua} | ${Math.round(width)}x${Math.round(height)} @${Math.round(dpr * 100) / 100}x`;
}
