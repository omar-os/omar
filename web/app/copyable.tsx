"use client";

import { useState } from "react";
import { useT } from "./lib/i18n";
import { copyText } from "./lib/terminal-clipboard";

/** One row of a `dl.hook-setup`: a value to copy. */
export function Copyable({ label, value }: { label: string; value: string }) {
  const t = useT();
  const [copied, setCopied] = useState(false);
  return (
    <div>
      <dt>{label}</dt>
      <dd><code>{value}</code></dd>
      <button type="button" className="secondary-button" aria-label={t("hooks.copyWhat", { what: label })} onClick={() => void copyText(value).then(setCopied)}>
        {copied ? t("hooks.copied") : t("hooks.copy")}
      </button>
    </div>
  );
}

/** Said of an address nobody on the internet can reach. */
export function Unreachable() {
  const t = useT();
  return <small className="hook-warning">{t("hooks.unreachable")} <code>omar up --url https://…</code></small>;
}
