"use client";

import { useCallback, useEffect, useState, type FormEvent } from "react";
import {
  deleteWarning,
  describeChanged,
  fetchSecrets,
  hint,
  hookEntry,
  hookUrl,
  managedNote,
  newToken,
  removeSecret,
  saveSecret,
  SecretsError,
  setPassword,
  type Secret,
  type Secrets,
} from "./lib/secrets-client";
import { copyText } from "./lib/terminal-clipboard";
import { tr, useT } from "./lib/i18n";

/** Why the page cannot show the vault, from a refusal's status. */
function explain(cause: unknown): string {
  if (cause instanceof SecretsError && cause.status === 401) {
    return tr("secrets.signedOut");
  }
  if (cause instanceof SecretsError && cause.status === 423) {
    return tr("secrets.locked");
  }
  return cause instanceof Error ? cause.message : String(cause);
}

/**
 * Root's first password. The vault needs one, and from then on every
 * browser signs in with it, so it says the username as `omar passwd` does.
 */
export function SetPasswordForm({
  serveUrl,
  onSet,
}: {
  serveUrl: string;
  onSet: (message: string) => void;
}) {
  const t = useT();
  const [password, setPasswordValue] = useState("");
  const [again, setAgain] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  async function submit(event: FormEvent) {
    event.preventDefault();
    if (password !== again) {
      setError(t("secrets.differ"));
      return;
    }
    setBusy(true);
    setError("");
    try {
      const message = await setPassword(serveUrl, password);
      setPasswordValue("");
      setAgain("");
      onSet(message);
    } catch (cause) {
      setError(explain(cause));
    } finally {
      setBusy(false);
    }
  }
  return (
    <form className="secrets-form" aria-label={t("secrets.setPassword")} onSubmit={(event) => void submit(event)}>
      <p>
        {t("secrets.noPassword")}
      </p>
      <label>
        {t("secrets.newPassword")}
        <input type="password" autoComplete="new-password" value={password} onChange={(event) => setPasswordValue(event.target.value)} />
      </label>
      <label>
        {t("secrets.again")}
        <input type="password" autoComplete="new-password" value={again} onChange={(event) => setAgain(event.target.value)} />
      </label>
      {error ? <p className="backends-error" role="alert">{error}</p> : null}
      <button type="submit" disabled={busy || !password || !again}>
        {busy ? t("secrets.setting") : t("secrets.setPassword")}
      </button>
    </form>
  );
}

/**
 * Named secrets in the vault: add, rotate, delete. A value goes in once and
 * never comes back; the list shows its last four characters, when it was
 * set, and which saved workflows read it through `env NAME(...) = vault(...)`.
 * Entries OMAR owns (backend keys, Slack tokens) are listed read-only with
 * where they are changed, so the operator sees everything the vault holds.
 * Webhook tokens are generated here, in the browser, and shown that once.
 */
export function SecretsPage({
  serveUrl,
  readOnly = false,
  onClose,
}: {
  serveUrl: string;
  /** A view: everything is listed, and nothing can be changed. */
  readOnly?: boolean;
  onClose: () => void;
}) {
  const t = useT();
  const [secrets, setSecrets] = useState<Secrets | null>(null);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [name, setName] = useState("");
  const [value, setValue] = useState("");
  const [busy, setBusy] = useState(false);
  // The secret being rotated or waiting on a second click to delete.
  const [rotating, setRotating] = useState<string | null>(null);
  const [rotated, setRotated] = useState("");
  const [deleting, setDeleting] = useState<string | null>(null);
  const [caller, setCaller] = useState<"any" | "github">("any");
  const [hookName, setHookName] = useState("");
  // A token just generated: the only time its value is on the page.
  const [made, setMade] = useState<{ name: string; value: string } | null>(null);

  const refresh = useCallback(async () => {
    try {
      setSecrets(await fetchSecrets(serveUrl));
      setError("");
    } catch (cause) {
      setError(explain(cause));
    }
  }, [serveUrl]);

  useEffect(() => {
    let cancelled = false;
    fetchSecrets(serveUrl)
      .then((next) => {
        if (!cancelled) setSecrets(next);
      })
      .catch((cause) => {
        if (!cancelled) setError(explain(cause));
      });
    return () => {
      cancelled = true;
    };
  }, [serveUrl]);

  async function act(run: () => Promise<void>, done: string) {
    if (readOnly) return;
    setBusy(true);
    setError("");
    setNotice("");
    setMade(null);
    try {
      await run();
      setNotice(done);
    } catch (cause) {
      setError(explain(cause));
    } finally {
      setBusy(false);
      await refresh();
    }
  }

  async function add(event: FormEvent) {
    event.preventDefault();
    const entry = name.trim();
    await act(async () => {
      await saveSecret(serveUrl, entry, value, false);
      setName("");
      setValue("");
    }, t("secrets.saved", { name: entry }));
  }

  async function rotate(event: FormEvent, secret: string) {
    event.preventDefault();
    await act(async () => {
      await saveSecret(serveUrl, secret, rotated, true);
      setRotated("");
      setRotating(null);
    }, t("secrets.rotated", { name: secret }));
  }

  async function generate(entry: string, replace: boolean) {
    const token = newToken();
    await act(async () => {
      await saveSecret(serveUrl, entry, token, replace);
      setMade({ name: entry, value: token });
      setHookName("");
      setRotating(null);
    }, t(replace ? "secrets.rotated" : "secrets.saved", { name: entry }));
  }

  async function remove(secret: string) {
    await act(async () => {
      await removeSecret(serveUrl, secret);
      setDeleting(null);
    }, t("secrets.deleted", { name: secret }));
  }

  const own = secrets?.secrets.filter((secret) => secret.managedBy === null && !secret.hook) ?? [];
  const hooks = secrets?.secrets.filter((secret) => secret.hook) ?? [];
  const managed = secrets?.secrets.filter((secret) => secret.managedBy !== null) ?? [];

  function row(secret: Secret) {
    const warning = deleteWarning(secret, t);
    const note = managedNote(secret.managedBy, t);
    return (
      <li key={secret.name} data-name={secret.name}>
        <span className="secret-main">
          <span className="secret-name">{secret.name}</span>
          <small>
            <span className="secret-hint">{hint(secret, t)}</span>
            {" · "}
            {secret.changed === null ? t("secrets.changedNever") : t("secrets.changed", { when: describeChanged(secret.changed, undefined, t) })}
          </small>
          <small className="secret-uses">
            {secret.workflows.length === 0
              ? note ?? t("secrets.unused")
              : t("secrets.readBy", { names: [...new Set(secret.workflows.map((use) => use.name))].join(", ") })}
          </small>
          {made?.name === secret.name ? (
            <div className="hook-made" role="alert">
              <p>{t("hooks.made", { name: secret.name })}</p>
              <dl className="hook-setup"><Copyable label={t("hooks.token")} value={made.value} /></dl>
            </div>
          ) : null}
          {secret.hook && secrets ? <HookSetup hook={secret.hook} {...hookUrl(secrets.address, serveUrl, secret.hook.path)} /> : null}
          {rotating === secret.name && secret.hook ? (
            <span className="secret-confirm" role="alert">{t("hooks.rotateConfirm", { name: secret.name })}</span>
          ) : rotating === secret.name ? (
            <form className="secret-inline" aria-label={t("secrets.rotateLabel", { name: secret.name })} onSubmit={(event) => void rotate(event, secret.name)}>
              <input
                type="password"
                aria-label={t("secrets.newValueFor", { name: secret.name })}
                placeholder={t("secrets.newValue")}
                autoComplete="off"
                autoFocus
                value={rotated}
                onChange={(event) => setRotated(event.target.value)}
              />
              <button type="submit" disabled={busy || !rotated}>{t("common.save")}</button>
              <button type="button" className="secondary-button" onClick={() => { setRotating(null); setRotated(""); }}>{t("common.cancel")}</button>
            </form>
          ) : null}
          {deleting === secret.name ? (
            <span className="secret-confirm" role="alert">
              {warning ?? t("secrets.deleteConfirm", { name: secret.name })}
            </span>
          ) : null}
        </span>
        {secret.hook && rotating === secret.name ? (
          <span className="backend-actions">
            <button type="button" className="secondary-button" onClick={() => setRotating(null)}>{t("common.cancel")}</button>
            <button type="button" className="danger-button" disabled={busy} aria-label={t("hooks.rotateFor", { name: secret.name })} onClick={() => void generate(secret.name, true)}>{t("hooks.new")}</button>
          </span>
        ) : null}
        {secret.managedBy === null && rotating !== secret.name ? (
          <span className="backend-actions">
            {deleting === secret.name ? (
              <>
                <button type="button" className="secondary-button" onClick={() => setDeleting(null)}>{t("common.cancel")}</button>
                <button type="button" className="danger-button" disabled={busy} aria-label={t("secrets.deleteForGood", { name: secret.name })} onClick={() => void remove(secret.name)}>
                  {t("secrets.delete")}
                </button>
              </>
            ) : (
              <>
                <button type="button" className="secondary-button" disabled={readOnly} aria-label={t("secrets.rotateLabel", { name: secret.name })} onClick={() => { setDeleting(null); setRotating(secret.name); }}>
                  {t("secrets.rotate")}
                </button>
                <button type="button" className="secondary-button" disabled={readOnly} aria-label={t("secrets.deleteLabel", { name: secret.name })} onClick={() => { setRotating(null); setDeleting(secret.name); }}>
                  {t("secrets.delete")}
                </button>
              </>
            )}
          </span>
        ) : null}
      </li>
    );
  }

  return (
    <div
      className="backends-page"
      role="dialog"
      aria-label={t("secrets.title")}
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <section className="backends-panel secrets-panel">
        <header>
          <h2>{t("secrets.title")}</h2>
          <button type="button" onClick={onClose}>{t("common.close")}</button>
        </header>
        <p className="backends-intro">
          {t("secrets.introBefore")} <code>env NAME(agent) = vault(&quot;name&quot;)</code>.
        </p>
        <p className="secrets-host-notice" role="note">{t("secrets.hostNotice")}</p>
        {notice ? <p className="secrets-notice" role="status">{notice}</p> : null}
        {error ? <p className="backends-error" role="alert">{error}</p> : null}
        {secrets === null ? (
          error ? null : <p role="status">{t("secrets.opening")}</p>
        ) : !secrets.password && readOnly ? (
          <p className="backends-intro">{t("secrets.noPasswordView")}</p>
        ) : !secrets.password ? (
          <SetPasswordForm
            serveUrl={serveUrl}
            onSet={(message) => {
              setNotice(message);
              void refresh();
            }}
          />
        ) : !secrets.unlocked ? (
          <p className="backends-error" role="alert">
            {t("secrets.locked")}
          </p>
        ) : (
          <>
            <form className="secrets-form secrets-add" aria-label={t("secrets.add")} onSubmit={(event) => void add(event)}>
              <input
                aria-label={t("secrets.name")}
                placeholder={t("secrets.namePlaceholder")}
                autoComplete="off"
                spellCheck={false}
                disabled={readOnly}
                value={name}
                onChange={(event) => setName(event.target.value)}
              />
              <input
                type="password"
                aria-label={t("secrets.value")}
                placeholder={t("secrets.value")}
                autoComplete="off"
                disabled={readOnly}
                value={value}
                onChange={(event) => setValue(event.target.value)}
              />
              <button type="submit" disabled={readOnly || busy || !name.trim() || !value}>{t("quote.add")}</button>
            </form>
            {own.length === 0 ? <p className="backends-intro">{t("secrets.none")}</p> : null}
            <ul aria-label={t("secrets.yours")}>{own.map(row)}</ul>
            <h3 className="secrets-heading">{t("hooks.title")}</h3>
            <p className="backends-intro">{t("hooks.intro")} <code>physical action go : string from Webhook(&quot;name&quot;)</code>.</p>
            <form className="secrets-form secrets-add" aria-label={t("hooks.title")} onSubmit={(event) => { event.preventDefault(); void generate(hookEntry(caller, hookName), false); }}>
              <select aria-label={t("hooks.kind")} disabled={readOnly} value={caller} onChange={(event) => setCaller(event.target.value as "any" | "github")}>
                <option value="any">{t("hooks.any")}</option>
                <option value="github">{t("hooks.github")}</option>
              </select>
              <input
                aria-label={caller === "github" ? t("hooks.github") : t("hooks.name")}
                placeholder={t(caller === "github" ? "hooks.repoPlaceholder" : "hooks.namePlaceholder")}
                autoComplete="off"
                autoCapitalize="none"
                spellCheck={false}
                disabled={readOnly}
                value={hookName}
                onChange={(event) => setHookName(event.target.value)}
              />
              <button type="submit" disabled={readOnly || busy || !hookName.trim()}>{t("hooks.generate")}</button>
            </form>
            {hooks.length === 0 ? <p className="backends-intro">{t("hooks.none")}</p> : null}
            <ul aria-label={t("hooks.title")}>{hooks.map(row)}</ul>
            {managed.length > 0 ? (
              <>
                <h3 className="secrets-heading">{t("secrets.kept")}</h3>
                <ul aria-label={t("secrets.kept")}>{managed.map(row)}</ul>
              </>
            ) : null}
          </>
        )}
      </section>
    </div>
  );
}

/** What to enter at a token's caller. */
function HookSetup({ hook, url, reachable }: { hook: NonNullable<Secret["hook"]>; url: string; reachable: boolean }) {
  const t = useT();
  const settings = `https://github.com/${hook.repo}/settings/hooks/new`;
  return (
    <>
      <dl className="hook-setup">
        {hook.repo ? <div><dt>{t("hooks.where")}</dt><dd><a href={settings} target="_blank" rel="noreferrer">{settings.slice("https://".length)}</a></dd></div> : null}
        <Copyable label={hook.repo ? "Payload URL" : "URL"} value={url} />
        {hook.repo ? (
          <>
            <div><dt>Content type</dt><dd><code>application/json</code></dd></div>
            <div><dt>Secret</dt><dd>{t("hooks.tokenHere")}</dd></div>
          </>
        ) : <div><dt>Header</dt><dd><code>Authorization: Bearer</code> {t("hooks.tokenHere")}</dd></div>}
      </dl>
      {reachable ? null : <small className="hook-warning">{t("hooks.unreachable")} <code>omar up --url https://…</code></small>}
    </>
  );
}

function Copyable({ label, value }: { label: string; value: string }) {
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
