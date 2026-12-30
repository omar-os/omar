"use client";

import { useEffect, useState } from "react";
import { tr, useT } from "./lib/i18n";

type Call = { tool: string; port?: string; status: string };
type Turn = {
  id: string; backend: string; status: string; model?: string; elapsed_ms?: number;
  input_tokens?: number; cached_input_tokens?: number; output_tokens?: number; cost_usd?: number;
  tools_truncated?: boolean; tools: { id: string; name: string; status: string; last_seen_ms?: number }[];
};
type Receipt = {
  status: string; elapsed_ms: number; error?: string;
};
type Evidence = { receipt: Receipt | null; turns: Turn[]; calls: Call[]; calls_truncated: boolean };

export function useEvidence(url: string, live: boolean) {
  const [data, setData] = useState<Evidence | null>(null);
  const [error, setError] = useState("");
  useEffect(() => {
    const abort = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    // A model process can emit final usage just after OMAR accepts its last write.
    let tailReads = 0;
    async function read() {
      let pending = false;
      try {
        const response = await fetch(url, { signal: abort.signal });
        if (!response.ok) throw new Error();
        const next: Evidence = await response.json();
        if (abort.signal.aborted) return;
        setData(next);
        setError("");
        pending = next.turns.some(turn => turn.status === "running");
      } catch {
        if (abort.signal.aborted) return;
        setError(tr("evidence.loadFailed"));
      }
      if (live || (pending && tailReads++ < 30)) timer = setTimeout(read, 1500);
    }
    void read();
    return () => { abort.abort(); clearTimeout(timer); };
  }, [url, live]);
  return { data, error };
}

/** Show outstanding tools first, even if a sibling tool has already finished.
 * The trace endpoint is scoped to this run, segment and invocation. */
export function ToolActivity({ data, active }: { data: Evidence; active: boolean }) {
  const tools = data.turns.flatMap(turn => turn.tools.map(tool => ({ turn, tool })));
  if (!tools.length) return null;
  const pending = active ? tools.filter(({ turn, tool }) => turn.status === "running" &&
    ["running", "in_progress"].includes(tool.status)) : [];
  const latest = tools.reduce((last, entry) => entry.turn !== last.turn ||
    (entry.tool.last_seen_ms ?? 0) >= (last.tool.last_seen_ms ?? 0) ? entry : last);
  const visible = pending.length ? pending : [latest];
  return <section className="trace-activity" aria-label="Tool activity" aria-live="polite">
    <strong>{pending.length ? "Running now" : "Last recorded tool"}</strong>
    {visible.map(({ turn, tool }) => <div key={turn.id + "/" + tool.id}>
      <code>{tool.name}</code>
      <span>{!pending.length && ["running", "in_progress"].includes(tool.status) ? "No result recorded" : tool.status.replaceAll("_", " ")}</span>
    </div>)}
  </section>;
}

export function InvocationCalls({ data }: { data: Evidence }) {
  const t = useT();
  if (!data.calls.length && !data.turns.length) return null;
  return <section className="trace-evidence" aria-label={t("evidence.calls")}>
    <h4>{t("evidence.calls")}</h4>
    {data.turns.map(turn => <details key={turn.id}><summary>{t("evidence.turn", { model: turn.model ?? turn.backend })} <small>{turn.status}</small></summary>
      <dl className="trace-attrs">{Object.entries({
        [t("evidence.requestId")]: turn.id, [t("evidence.backend")]: turn.backend, [t("evidence.model")]: turn.model, [t("evidence.elapsed")]: turn.elapsed_ms,
        [t("evidence.inputTokens")]: turn.input_tokens, [t("evidence.cachedTokens")]: turn.cached_input_tokens,
        [t("evidence.outputTokens")]: turn.output_tokens, [t("evidence.cost")]: turn.cost_usd,
      }).filter(([,v]) => v != null).map(([label,value]) => <div key={label}><dt>{label}</dt><dd><code>{value}</code></dd></div>)}</dl>
      {turn.tools.map(tool => <details key={tool.id}><summary>{tool.name} <small>{tool.status}</small></summary><code>{tool.id}</code></details>)}
      {turn.tools_truncated && <p>{t("evidence.toolsTruncated")}</p>}
    </details>)}
    {data.calls.map((call, i) => <details key={i}><summary><code>{call.tool}</code> <small>{call.status}</small></summary>
      <p>{call.port ? <>{t("evidence.bufferedWrite")} <code>{call.port}</code>.</> : t("evidence.accepted")}</p></details>)}
    {data.calls_truncated && <p>{t("evidence.callsTruncated")}</p>}
  </section>;
}

export function ReceiptDetails({ receipt }: { receipt: Receipt | null }) {
  const t = useT();
  if (!receipt) return null;
  return <section className="trace-evidence"><h4>{t("evidence.receipt")}</h4>
    <dl className="trace-attrs"><div><dt>{t("evidence.outcome")}</dt><dd>{receipt.status}</dd></div>
      <div><dt>{t("evidence.executorTime")}</dt><dd>{receipt.elapsed_ms} ms</dd></div>
    </dl>
  </section>;
}
