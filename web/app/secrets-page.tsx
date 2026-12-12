"use client";

import { useCallback, useEffect, useState, type FormEvent } from "react";
import {
  deleteWarning,
  describeChanged,
  fetchSecrets,
  hint,
  managedNote,
  removeSecret,
  saveSecret,
  SecretsError,
  setPassword,
  type Secret,
  type Secrets,
} from "./lib/secrets-client";

/** Why the page cannot show the vault, from a refusal's status. */
function explain(cause: unknown): string {
  if (cause instanceof SecretsError && cause.status === 401) {
    return "You were signed out: the password changed (omar passwd) or OMAR restarted. Sign in again to unlock the vault.";
  }
  if (cause instanceof SecretsError && cause.status === 423) {
    return "The vault is locked: its password changed. Sign out and sign in again, or run omar unlock.";
  }
  return cause instanceof Error ? cause.message : String(cause);
}

/** The host caveat (spec §2.2), said wherever secrets are handed out. */
export const HOST_NOTICE =
  "Outside the sbx sandbox, a grant controls what OMAR hands an agent, not what an agent running as your Unix user can read on its own: other processes' environments, or the CLIs' login files. Isolation holds only in the sandbox.";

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
  const [password, setPasswordValue] = useState("");
  const [again, setAgain] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  async function submit(event: FormEvent) {
    event.preventDefault();
    if (password !== again) {
      setError("The two passwords differ.");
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
    <form className="secrets-form" aria-label="Set a password" onSubmit={(event) => void submit(event)}>
      <p>
        No password is set yet. Set one for root first: it encrypts the vault, and from then on every browser
        signs in to Mission Control with it.
      </p>
      <label>
        New password for root
        <input type="password" autoComplete="new-password" value={password} onChange={(event) => setPasswordValue(event.target.value)} />
      </label>
      <label>
        Again
        <input type="password" autoComplete="new-password" value={again} onChange={(event) => setAgain(event.target.value)} />
      </label>
      {error ? <p className="backends-error" role="alert">{error}</p> : null}
      <button type="submit" disabled={busy || !password || !again}>
        {busy ? "Setting…" : "Set a password"}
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
 */
export function SecretsPage({ serveUrl, onClose }: { serveUrl: string; onClose: () => void }) {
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
    setBusy(true);
    setError("");
    setNotice("");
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
    }, `Saved ${entry}.`);
  }

  async function rotate(event: FormEvent, secret: string) {
    event.preventDefault();
    await act(async () => {
      await saveSecret(serveUrl, secret, rotated, true);
      setRotated("");
      setRotating(null);
    }, `Rotated ${secret}.`);
  }

  async function remove(secret: string) {
    await act(async () => {
      await removeSecret(serveUrl, secret);
      setDeleting(null);
    }, `Deleted ${secret}.`);
  }

  const own = secrets?.secrets.filter((secret) => secret.managedBy === null) ?? [];
  const managed = secrets?.secrets.filter((secret) => secret.managedBy !== null) ?? [];

  function row(secret: Secret) {
    const warning = deleteWarning(secret);
    const note = managedNote(secret.managedBy);
    return (
      <li key={secret.name} data-name={secret.name}>
        <span className="secret-main">
          <span className="secret-name">{secret.name}</span>
          <small>
            <span className="secret-hint">{hint(secret)}</span>
            {" · "}
            {secret.changed === null ? "changed —" : `changed ${describeChanged(secret.changed)}`}
          </small>
          <small className="secret-uses">
            {secret.workflows.length === 0
              ? note ?? "No saved workflow reads it."
              : `Read by ${[...new Set(secret.workflows.map((use) => use.name))].join(", ")}`}
          </small>
          {rotating === secret.name ? (
            <form className="secret-inline" aria-label={`Rotate ${secret.name}`} onSubmit={(event) => void rotate(event, secret.name)}>
              <input
                type="password"
                aria-label={`New value for ${secret.name}`}
                placeholder="New value"
                autoComplete="off"
                autoFocus
                value={rotated}
                onChange={(event) => setRotated(event.target.value)}
              />
              <button type="submit" disabled={busy || !rotated}>Save</button>
              <button type="button" className="secondary-button" onClick={() => { setRotating(null); setRotated(""); }}>Cancel</button>
            </form>
          ) : null}
          {deleting === secret.name ? (
            <span className="secret-confirm" role="alert">
              {warning ?? `Delete ${secret.name}? Its value cannot be shown or recovered.`}
            </span>
          ) : null}
        </span>
        {secret.managedBy === null && rotating !== secret.name ? (
          <span className="backend-actions">
            {deleting === secret.name ? (
              <>
                <button type="button" className="secondary-button" onClick={() => setDeleting(null)}>Cancel</button>
                <button type="button" className="danger-button" disabled={busy} aria-label={`Delete ${secret.name} for good`} onClick={() => void remove(secret.name)}>
                  Delete
                </button>
              </>
            ) : (
              <>
                <button type="button" className="secondary-button" aria-label={`Rotate ${secret.name}`} onClick={() => { setDeleting(null); setRotating(secret.name); }}>
                  Rotate
                </button>
                <button type="button" className="secondary-button" aria-label={`Delete ${secret.name}`} onClick={() => { setRotating(null); setDeleting(secret.name); }}>
                  Delete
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
      aria-label="Secrets"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <section className="backends-panel secrets-panel">
        <header>
          <h2>Secrets</h2>
          <button type="button" onClick={onClose}>Close</button>
        </header>
        <p className="backends-intro">
          Values are write-only: once saved, only their last 4 characters are shown. A workflow hands one to an
          agent with <code>env NAME(agent) = vault(&quot;name&quot;)</code>.
        </p>
        <p className="secrets-host-notice" role="note">{HOST_NOTICE}</p>
        {notice ? <p className="secrets-notice" role="status">{notice}</p> : null}
        {error ? <p className="backends-error" role="alert">{error}</p> : null}
        {secrets === null ? (
          error ? null : <p role="status">Opening the vault…</p>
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
            The vault is locked: its password changed. Sign out and sign in again, or run omar unlock.
          </p>
        ) : (
          <>
            <form className="secrets-form secrets-add" aria-label="Add a secret" onSubmit={(event) => void add(event)}>
              <input
                aria-label="Name"
                placeholder="Name, e.g. stripe/api_key"
                autoComplete="off"
                spellCheck={false}
                value={name}
                onChange={(event) => setName(event.target.value)}
              />
              <input
                type="password"
                aria-label="Value"
                placeholder="Value"
                autoComplete="off"
                value={value}
                onChange={(event) => setValue(event.target.value)}
              />
              <button type="submit" disabled={busy || !name.trim() || !value}>Add</button>
            </form>
            {own.length === 0 ? <p className="backends-intro">No secrets yet.</p> : null}
            <ul aria-label="Your secrets">{own.map(row)}</ul>
            {managed.length > 0 ? (
              <>
                <h3 className="secrets-heading">Kept by OMAR</h3>
                <ul aria-label="Kept by OMAR">{managed.map(row)}</ul>
              </>
            ) : null}
          </>
        )}
      </section>
    </div>
  );
}
