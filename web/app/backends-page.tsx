"use client";

import { useCallback, useEffect, useState, type FormEvent } from "react";
import { AgentTerminal } from "./agent-terminal";
import {
  checkSignIn,
  chooseCredential,
  connectTerminalUrl,
  fetchBackends,
  fetchBackendListing,
  startConnect,
  startDisconnect,
  type AgentBackends,
  type BackendStatus,
  type CredentialChoice,
  type CredentialSource,
} from "./lib/runtime-client";
import { backendLabel } from "./backend-menu";
import {
  backendKeyNote,
  fetchSecrets,
  hint,
  removeBackendKey,
  saveBackendKey,
  type Secrets,
} from "./lib/secrets-client";
import { credentialUse } from "./lib/credential-use";
import { SetPasswordForm } from "./secrets-page";
import { tr, useT, type MessageKey, type Translate } from "./lib/i18n";

/** Multi-provider CLIs: one key would not say which provider's it is. */
const NO_VAULT_KEY: Record<string, MessageKey> = {
  pi: "backends.noVaultPi",
  opencode: "backends.noVaultOpencode",
};

/** While a sign-in is open, how often its backend is asked whether it took. */
const POLL_MS = 3000;

/** What a terminal opened here does to a backend's sign-in. */
type Action = "connect" | "replace" | "disconnect" | "sandbox";

/** How the backend stands for sandboxed teams, or null without sbx. */
function describeSandbox(status: BackendStatus, t: Translate): string | null {
  const sandbox = status.sandbox;
  if (!sandbox || sandbox.status === "not_installed") return null;
  switch (sandbox.status) {
    case "connected":
      return sandbox.via
        ? t("backends.sandboxVia", { via: sandbox.via })
        : t("backends.sandboxConnected");
    case "signed_out":
      return t("backends.sandboxNotConnected");
    default:
      return sandbox.reason
        ? t("backends.sandboxVia", { via: sandbox.reason })
        : t("backends.sandboxUnknown");
  }
}

/** Its CLI's release, and whether OMAR is tested with it. */
function versionNote(status: BackendStatus, t: Translate): string {
  const version = `v${status.version}`;
  switch (status.version_warning?.level) {
    case "error":
      return t("backends.versionOld", { version, min: status.tested?.min ?? "" });
    case "warning":
      return t("backends.versionUntested", { version });
    default:
      return version;
  }
}

/**
 * Whether the page offers a choice of credential for the backend: a key is
 * provided by the admin, the user made a choice, or they have both a key of
 * their own and a sign-in.
 */
function choosing(status: BackendStatus): boolean {
  const credentials = status.credentials;
  if (!credentials) return false;
  const { available, choice } = credentials;
  return available.provided || choice !== "automatic" || (available.own_key && available.subscription);
}

/** A credential, as the status line names it. */
function sourceLabel(source: CredentialSource, t: Translate): string {
  switch (source) {
    case "provided":
      return t("backends.source.provided");
    case "own_key":
      return t("backends.source.ownKey");
    case "subscription":
      return t("backends.source.subscription");
  }
}

/** Whether the credential its agents run on is there to run on. */
function activeAvailable(status: BackendStatus): boolean {
  const credentials = status.credentials;
  return Boolean(credentials?.active && credentials.available[credentials.active]);
}

/** One entry of the credential selector, saying when it is not set up. */
function optionLabel(option: CredentialChoice, status: BackendStatus, t: Translate): string {
  const credentials = status.credentials!;
  if (option === "automatic") {
    return credentials.choice === "automatic" && credentials.active
      ? t("backends.choice.automaticNow", { source: t(`backends.choice.${credentials.active}`) })
      : t("backends.choice.automatic");
  }
  const label = t(`backends.choice.${option}`);
  return credentials.available[option] ? label : t("backends.choice.unavailable", { choice: label });
}

function describe(status: BackendStatus, t: Translate, rejected?: string): string {
  if (rejected) return t("backends.rejected");
  const active = status.credentials?.active;
  if (active && choosing(status)) {
    const source = sourceLabel(active, t);
    return activeAvailable(status)
      ? t("backends.activeVia", { source })
      : t("backends.activeMissing", { source });
  }
  switch (status.status) {
    case "connected":
      return status.via ? t("backends.connectedVia", { via: status.via }) : t("backends.connected");
    case "signed_out":
      return t("backends.notSignedIn");
    case "not_installed":
      return t("backends.notInstalled");
    default:
      return status.reason ? t("backends.unknownReason", { reason: status.reason }) : t("backends.unknown");
  }
}

/**
 * Where the operator gets backends ready: each one's status, and a Connect
 * that runs `omar connect <backend>` in a terminal here, the same install and
 * sign-in as on the command line. Once the backend reports connected, its CLI
 * answers a test prompt, since a stored key can still be rejected; the
 * terminal closes only when that works. A working sign-in can be replaced
 * (`omar connect <backend> --replace`) or, once confirmed, signed out
 * (`omar disconnect <backend>`); both are done when their terminal ends.
 * Where Docker Sandboxes is installed, each backend also shows its sandbox
 * sign-in, with a Sandbox button that runs `omar connect <backend> --sandbox`,
 * done when its terminal ends too. Each row also says what its agents use:
 * the chat's assistant, on the backend it runs on, and workflow agents.
 */
export function BackendsPage({
  serveUrl,
  readOnly = false,
  onClose,
}: {
  serveUrl: string;
  /** A view: everything is shown, and nothing can be changed. */
  readOnly?: boolean;
  onClose: () => void;
}) {
  const t = useT();
  const [statuses, setStatuses] = useState<BackendStatus[] | null>(null);
  const [error, setError] = useState("");
  const [connecting, setConnecting] = useState<string | null>(null);
  const [action, setAction] = useState<Action>("connect");
  // The backend whose sign-out is waiting on a second click.
  const [confirming, setConfirming] = useState<string | null>(null);
  // "waiting" for the sign-in, "checking" its test prompt, or "rejected".
  const [phase, setPhase] = useState<"waiting" | "checking" | "rejected">(
    "waiting",
  );
  // Backends whose test prompt failed, and the CLI's reason.
  const [rejected, setRejected] = useState<Record<string, string>>({});
  // The vault, for backends whose API key it can hold; null until read, or
  // from a runtime without one.
  const [vault, setVault] = useState<Secrets | null>(null);
  // The backend whose API key form is open, what is typed, and what happened.
  const [keyFor, setKeyFor] = useState<string | null>(null);
  const [key, setKey] = useState("");
  const [keyNote, setKeyNote] = useState("");
  // While a typed key's test prompt runs.
  const [testingKey, setTestingKey] = useState(false);
  // The backend whose credential choice is being saved.
  const [choosingFor, setChoosingFor] = useState<string | null>(null);
  // The chat's backend, and what its assistant runs on.
  const [chat, setChat] = useState<AgentBackends | null>(null);

  // Again with each new listing: the chat's sign-in is read off the same check.
  useEffect(() => {
    let cancelled = false;
    fetchBackends(serveUrl)
      .then((next) => {
        if (!cancelled) setChat(next);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [serveUrl, statuses]);

  async function choose(backend: string, choice: CredentialChoice) {
    if (readOnly) return;
    setError("");
    setChoosingFor(backend);
    try {
      const credentials = await chooseCredential(serveUrl, backend, choice);
      setStatuses((all) =>
        all?.map((status) => (status.name === backend ? { ...status, credentials } : status)) ?? all,
      );
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setChoosingFor(null);
    }
  }

  const refreshVault = useCallback(async () => {
    try {
      setVault(await fetchSecrets(serveUrl));
    } catch {
      setVault(null);
    }
  }, [serveUrl]);

  useEffect(() => {
    let cancelled = false;
    fetchSecrets(serveUrl)
      .then((next) => {
        if (!cancelled) setVault(next);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [serveUrl]);

  // What a saved or removed key changes: which credentials each backend
  // has. The cached listing is enough; its credentials are read anew.
  async function refreshCredentials() {
    try {
      const listing = await fetchBackendListing(serveUrl);
      if (listing) setStatuses(listing.backends);
    } catch {
      // The next refresh shows it.
    }
  }

  async function storeKey(event: FormEvent, backend: string) {
    event.preventDefault();
    if (readOnly) return;
    setError("");
    const label = backendLabel(backend);
    setTestingKey(true);
    setKeyNote(t("backends.checkingKey", { label }));
    try {
      const saved = await saveBackendKey(serveUrl, backend, key);
      setKey("");
      setKeyFor(null);
      setKeyNote(backendKeyNote(label, saved, t));
    } catch (cause) {
      // Not saved: the form stays open with the key, to fix a typo.
      setKeyNote("");
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setTestingKey(false);
    }
    await refreshVault();
    await refreshCredentials();
  }

  async function dropKey(backend: string) {
    if (readOnly) return;
    setError("");
    try {
      await removeBackendKey(serveUrl, backend);
      setKeyNote(t("backends.keyRemoved", { label: backendLabel(backend) }));
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    }
    await refreshVault();
    await refreshCredentials();
  }

  /** The API key line under a backend: stored, a form, or the reason there is none. */
  function apiKey(backend: string) {
    if (NO_VAULT_KEY[backend]) {
      return <small className="backend-key">{t(NO_VAULT_KEY[backend])}</small>;
    }
    const slot = vault?.backends.find((entry) => entry.backend === backend);
    if (!vault || !slot) return null;
    const stored = vault.secrets.find((secret) => secret.name === `backends/${backend}`);
    const label = backendLabel(backend);
    if (keyFor === backend) {
      if (!vault.password) {
        return (
          <span className="backend-key">
            <SetPasswordForm
              serveUrl={serveUrl}
              onSet={(message) => {
                setKeyNote(message);
                void refreshVault();
              }}
            />
          </span>
        );
      }
      return (
        <form className="backend-key" onSubmit={(event) => void storeKey(event, backend)}>
          <input
            type="password"
            aria-label={t("backends.keyLabel", { label })}
            placeholder={slot.var}
            autoComplete="off"
            autoFocus
            value={key}
            onChange={(event) => setKey(event.target.value)}
          />
          <button type="submit" disabled={!key || testingKey}>
            {testingKey ? t("backends.testing") : t("common.save")}
          </button>
          <button type="button" className="secondary-button" onClick={() => { setKeyFor(null); setKey(""); }}>
            {t("common.cancel")}
          </button>
        </form>
      );
    }
    return (
      <small className="backend-key">
        {stored ? (
          <>
            {t("backends.keyStoredShort", { hint: hint(stored, t) })}{" · "}
            <button type="button" className="link-button" disabled={readOnly} aria-label={t("backends.replaceKey", { label })} onClick={() => setKeyFor(backend)}>
              {t("backends.replace")}
            </button>
            {" · "}
            <button type="button" className="link-button" disabled={readOnly} aria-label={t("backends.removeKey", { label })} onClick={() => void dropKey(backend)}>
              {t("backends.remove")}
            </button>
          </>
        ) : (
          <button type="button" className="link-button" disabled={readOnly} aria-label={t("backends.useKeyFor", { label })} onClick={() => setKeyFor(backend)}>
            {t("backends.useKey")}
          </button>
        )}
      </small>
    );
  }

  // Fresh: it watches a sign-in land, which a cached answer would miss.
  const refresh = useCallback(async () => {
    try {
      const listing = await fetchBackendListing(serveUrl, true);
      setStatuses(listing?.backends ?? []);
      setError(listing ? "" : tr("backends.predates"));
      return listing?.backends ?? [];
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
      return null;
    }
  }, [serveUrl]);

  useEffect(() => {
    let cancelled = false;
    fetchBackendListing(serveUrl)
      .then((listing) => {
        if (cancelled) return;
        setStatuses(listing?.backends ?? []);
        if (!listing) setError(tr("backends.predates"));
      })
      .catch((cause) => {
        if (!cancelled) setError(String(cause?.message ?? cause));
      });
    return () => {
      cancelled = true;
    };
  }, [serveUrl]);

  // `closing`: the terminal has ended, so a rejection closes it too and the
  // row says why; there is nothing left in it to sign in again with.
  const check = useCallback(
    async (backend: string, closing = false) => {
      setPhase("checking");
      try {
        await checkSignIn(serveUrl, backend);
        setRejected((all) => {
          const rest = { ...all };
          delete rest[backend];
          return rest;
        });
        setConnecting(null);
        setPhase("waiting");
      } catch (cause) {
        const reason = cause instanceof Error ? cause.message : String(cause);
        setRejected((all) => ({ ...all, [backend]: reason }));
        if (closing) {
          setConnecting(null);
          setPhase("waiting");
        } else {
          setPhase("rejected");
        }
      }
    },
    [serveUrl],
  );

  // A sign-in is done when its backend says so and then answers a prompt.
  // A replaced one already reads connected, so it waits for its terminal.
  useEffect(() => {
    if (!connecting || action !== "connect" || phase !== "waiting") return;
    const timer = setInterval(() => {
      void refresh().then((list) => {
        const now = list?.find((status) => status.name === connecting);
        if (now?.status === "connected") void check(connecting);
      });
    }, POLL_MS);
    return () => clearInterval(timer);
  }, [connecting, action, phase, refresh, check]);

  async function connect(backend: string, next: Action = "connect") {
    if (readOnly) return;
    setError("");
    setConfirming(null);
    try {
      if (next === "disconnect") {
        await startDisconnect(serveUrl, backend);
      } else {
        await startConnect(serveUrl, backend, {
          replace: next === "replace",
          sandbox: next === "sandbox",
        });
      }
      setPhase("waiting");
      setAction(next);
      setConnecting(backend);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    }
  }

  // A replace, sign-out or sandbox sign-in is done when its terminal ends.
  async function ended() {
    if (!connecting || action === "connect") return;
    const list = await refresh();
    const now = list?.find((status) => status.name === connecting);
    if (action === "replace" && now?.status === "connected") {
      void check(connecting, true);
    } else {
      setConnecting(null);
    }
  }

  const working = (status: BackendStatus) =>
    status.status === "connected" && !rejected[status.name];
  // A sign-in counts once it works, a key once it is there.
  const connected =
    statuses?.filter(
      (status) => working(status) || (activeAvailable(status) && status.credentials?.active !== "subscription"),
    ).length ?? 0;

  return (
    <div
      className="backends-page"
      role="dialog"
      aria-label={t("backends.title")}
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <section className="backends-panel">
        <header>
          <h2>{t("backends.title")}</h2>
          <button type="button" onClick={onClose}>
            {t("common.close")}
          </button>
        </header>
        <p className="backends-intro">
          {statuses === null
            ? t("backends.checking")
            : connected === 0
              ? t("backends.noneConnected")
              : t("backends.count", { connected, total: statuses.length })}
        </p>
        {error ? (
          <p className="backends-error" role="alert">
            {error}
          </p>
        ) : null}
        {keyNote ? (
          <p className="secrets-notice" role="status">
            {keyNote}
          </p>
        ) : null}
        <ul>
          {(statuses ?? []).map((status) => {
            const sandbox = describeSandbox(status, t);
            const uses = credentialUse(status, chat?.backend === status.name ? chat.credential : null, t);
            return (
              <li key={status.name} data-status={status.status}>
                <span className="backend-name">
                  {backendLabel(status.name)}
                  <small title={rejected[status.name]}>
                    {describe(status, t, rejected[status.name])}
                  </small>
                  {uses ? (
                    <small className="backend-uses" title={t("backends.uses.help")}>
                      {uses}
                    </small>
                  ) : null}
                  {choosing(status) && status.credentials ? (
                    <label className="backend-credential">
                      <span>{t("backends.use")}</span>
                      <select
                        aria-label={t("backends.credentialLabel", { label: backendLabel(status.name) })}
                        title={t("backends.credentialHelp", { label: backendLabel(status.name) })}
                        value={status.credentials.choice}
                        disabled={readOnly || choosingFor === status.name}
                        onChange={(event) =>
                          void choose(status.name, event.target.value as CredentialChoice)
                        }
                      >
                        {status.credentials.options.map((option) => (
                          <option key={option} value={option}>
                            {optionLabel(option, status, t)}
                          </option>
                        ))}
                      </select>
                    </label>
                  ) : null}
                  {sandbox ? (
                    <small className="backend-sandbox">
                      {sandbox}
                      {status.sandbox?.status !== "connected" ? (
                        <>
                          {" · "}
                          <button
                            type="button"
                            className="link-button"
                            disabled={readOnly}
                            aria-label={t("backends.setUpSandboxFor", { label: backendLabel(status.name) })}
                            onClick={() => void connect(status.name, "sandbox")}
                          >
                            {t("backends.setUp")}
                          </button>
                        </>
                      ) : null}
                    </small>
                  ) : null}
                  {status.version ? (
                    <small
                      className="backend-version"
                      data-level={status.version_warning?.level}
                      title={status.version_warning?.message}
                    >
                      {versionNote(status, t)}
                    </small>
                  ) : null}
                  {apiKey(status.name)}
                </span>
                <span className="backend-actions">
                  {confirming === status.name ? (
                    <>
                      <button
                        type="button"
                        className="secondary-button"
                        onClick={() => setConfirming(null)}
                      >
                        {t("common.cancel")}
                      </button>
                      <button
                        type="button"
                        aria-label={t("backends.signOutLabel", { label: backendLabel(status.name) })}
                        onClick={() => void connect(status.name, "disconnect")}
                      >
                        {t("settings.signOut")}
                      </button>
                    </>
                  ) : (
                    <>
                      {status.status === "connected" ? (
                        <button
                          type="button"
                          className="secondary-button"
                          disabled={readOnly}
                          aria-label={t("backends.disconnectLabel", { label: backendLabel(status.name) })}
                          onClick={() => setConfirming(status.name)}
                        >
                          {t("backends.disconnect")}
                        </button>
                      ) : null}
                      {working(status) ? (
                        <button
                          type="button"
                          className="secondary-button"
                          disabled={readOnly}
                          aria-label={t("backends.replaceSignIn", { label: backendLabel(status.name) })}
                          onClick={() => void connect(status.name, "replace")}
                        >
                          {t("backends.replace")}
                        </button>
                      ) : (
                        <button
                          type="button"
                          disabled={readOnly}
                          aria-label={t("backends.connectLabel", { label: backendLabel(status.name) })}
                          onClick={() => void connect(status.name)}
                        >
                          {t("backends.connect")}
                        </button>
                      )}
                    </>
                  )}
                </span>
              </li>
            );
          })}
        </ul>
      </section>
      {connecting ? (
        <AgentTerminal
          serveUrl={serveUrl}
          agent={connecting}
          url={connectTerminalUrl(serveUrl, connecting)}
          title={
            action === "replace"
              ? t("backends.replaceSignIn", { label: backendLabel(connecting) })
              : action === "disconnect"
                ? t("backends.disconnectLabel", { label: backendLabel(connecting) })
                : action === "sandbox"
                  ? t("backends.setUpSandboxFor", { label: backendLabel(connecting) })
                  : t("backends.connectLabel", { label: backendLabel(connecting) })
          }
          note={
            phase === "checking" ? (
              <span role="status">
                {t("backends.checkingSignIn")}
              </span>
            ) : phase === "rejected" ? (
              <span className="backends-rejected" role="alert">
                {rejected[connecting]}. {t("backends.signInAgain")}{" "}
                <button type="button" onClick={() => void check(connecting)}>
                  {t("props.checkAgain")}
                </button>
              </span>
            ) : (
              t(`backends.note.${action}`)
            )
          }
          onEnded={() => void ended()}
          onClose={() => {
            setConnecting(null);
            setPhase("waiting");
            void refresh();
          }}
        />
      ) : null}
    </div>
  );
}
