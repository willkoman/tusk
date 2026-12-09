import { Show, createSignal, onMount } from "solid-js";
import { commands, errorMessage, type DiagInfo } from "../commands";
import { clientLine, reportFileName, versionLine } from "../diagnostics";
import { pickSavePath, UNVERIFIED_PICKER } from "../filePicker";

/**
 * Settings → Diagnostics: which Tusk this is, where its local timing log lives,
 * and a report the user can copy or save to send on. Nothing here transmits
 * anything; the report is text the user handles themselves.
 */
export function DiagnosticsPane() {
  const [info, setInfo] = createSignal<DiagInfo | null>(null);
  const [note, setNote] = createSignal("");
  const [failed, setFailed] = createSignal(false);
  const [busy, setBusy] = createSignal(false);

  onMount(() => {
    commands.diagInfo().then(setInfo).catch(() => setInfo(null));
  });

  const say = (text: string, isError = false) => { setNote(text); setFailed(isError); };

  const report = () =>
    commands.diagReport(clientLine(navigator.userAgent, window.innerWidth, window.innerHeight, window.devicePixelRatio || 1));

  const act = async (work: () => Promise<string>) => {
    if (busy()) return;
    setBusy(true);
    try {
      say(await work());
    } catch (e) {
      say(errorMessage(e), true);
    } finally {
      setBusy(false);
    }
  };

  const copyVersion = () => act(async () => {
    const i = info();
    if (!i) return "";
    await navigator.clipboard.writeText(versionLine(i));
    return "Version copied.";
  });

  const copyReport = () => act(async () => {
    await navigator.clipboard.writeText(await report());
    return "Report copied to the clipboard.";
  });

  const saveReport = () => act(async () => {
    const picked = await pickSavePath({ defaultPath: reportFileName(new Date()), filters: [{ name: "Text", extensions: ["txt"] }] });
    if (!picked.path) return "";
    if (!picked.verified) return UNVERIFIED_PICKER;
    await commands.writeTextFile(picked.path, await report());
    return `Report saved to ${picked.path}`;
  });

  return (
    <>
      <div class="settings-row diag-row">
        <span class="settings-label">
          <span>Version</span>
          <small>Quote this when you report a problem.</small>
        </span>
        <span class="settings-inline">
          <span class="diag-version">{info() ? versionLine(info()!) : "…"}</span>
          <button class="ghost" disabled={!info() || busy()} onClick={copyVersion}>Copy</button>
        </span>
      </div>
      <div class="settings-row diag-row">
        <span class="settings-label">
          <span>Diagnostics report</span>
          <small>The version, your platform, and the newest part of the timing log.</small>
        </span>
        <span class="settings-inline">
          <button disabled={busy()} onClick={copyReport}>Copy report</button>
          <button class="ghost" disabled={busy()} onClick={saveReport}>Save report…</button>
        </span>
      </div>
      <Show when={note()}>
        <div class={failed() ? "error" : "settings-note"}>{note()}</div>
      </Show>
      <div class="settings-note">
        Tusk keeps a small timing log on this computer: how long each connect, query, page and metadata read took,
        where the time went (waiting for the connection, the server round trip, drawing the result), and how many rows
        and bytes came back. It never records SQL text, result data, error messages, or host, user and database names,
        and it is never sent anywhere. It is capped at two files of 1 MB.
      </div>
      <Show when={info()?.logPath}>
        <div class="settings-note">
          Log file: <code class="diag-path">{info()!.logPath}</code>
        </div>
      </Show>
    </>
  );
}
