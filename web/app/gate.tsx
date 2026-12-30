"use client";

import { useCallback, useEffect, useState, type FormEvent, type ReactNode } from "react";
import { OmarLogo } from "./chat-history";
import { Studio } from "./studio";
import { fetchGate, fetchNotice, signIn, signOut, type Gate as GateState } from "./lib/login-client";
import { reconnectNow } from "./lib/runtime-client";
import { useT } from "./lib/i18n";

/** How often an open page checks it is still signed in. */
const RECHECK_MS = 5000;

/**
 * Mission Control as `omar serve` hands it out. With no password set it is
 * just the studio. Once one is set, every browser (this machine's too)
 * signs in first; signing in also unlocks the vault after a restart. The page
 * keeps checking, so a new password (`omar passwd`, which signs every browser
 * out) or a restart brings the login screen back. A notice from the
 * server's administrator stays above it all.
 */
export function Gate({ origin }: { origin: string }) {
  const t = useT();
  const [notice, setNotice] = useState<string | null>(null);
  useEffect(() => {
    fetchNotice(origin).then(setNotice, () => {});
  }, [origin]);
  const page = <GatedPage origin={origin} />;
  if (!notice) return page;
  return (
    <div className="noticed">
      <p className="admin-notice" role="note" aria-label={t("gate.notice")}>{notice}</p>
      <div className="noticed-page">{page}</div>
    </div>
  );
}

function GatedPage({ origin }: { origin: string }) {
  const t = useT();
  const [gate, setGate] = useState<GateState | null>(null);
  /** The last way in the studio was shown, which it keeps through a lost sign-in. */
  const [shown, setShown] = useState<GateState | null>(null);
  const [error, setError] = useState("");
  const refresh = useCallback(() => {
    fetchGate(origin)
      .then((next) => {
        setGate((current) => (current?.kind === next.kind ? current : next));
        if (next.kind !== "signed-out") setShown((current) => (current?.kind === next.kind ? current : next));
        setError("");
      })
      .catch((cause: unknown) => setError(cause instanceof Error ? cause.message : String(cause)));
  }, [origin]);
  useEffect(() => {
    refresh();
    const timer = window.setInterval(refresh, RECHECK_MS);
    return () => window.clearInterval(timer);
  }, [refresh]);

  if (error && gate === null) return <Card title={t("gate.unreachable")}><p role="alert" className="gate-error">{error}</p></Card>;
  if (gate === null) return <main className="studio-shell"><p className="workspace-loading" role="status">{t("gate.opening")}</p></main>;
  const signedIn = () => {
    refresh();
    // Streams refused while signed out reopen now, not at their next retry.
    reconnectNow();
  };
  const username = gate.kind === "signed-out" ? gate.user : undefined;
  if (shown === null) return <SignIn origin={origin} username={username} onSignedIn={signedIn} />;
  // Once shown, the studio stays mounted: a restart signs every browser out,
  // and replacing the page with the login screen would lose the draft, the
  // thread and what is open. The sign-in asks over it instead.
  const signedOut = gate.kind === "signed-out";
  const account = shown.kind === "signed-in"
    // Signing out on purpose leaves the studio, unlike a restart.
    ? { user: shown.user, onSignOut: () => void signOut(origin).then(() => { setShown(null); refresh(); }) }
    : undefined;
  return (
    <>
      <div className="gate-studio" inert={signedOut}><Studio serveUrl={origin} account={account} /></div>
      {signedOut ? <SignIn origin={origin} username={username} onSignedIn={signedIn} overlay /> : null}
    </>
  );
}

function Card({ title, children, overlay = false }: { title: string; children: ReactNode; overlay?: boolean }) {
  return (
    <main className={overlay ? "gate gate-overlay" : "gate"}>
      <section className="gate-card">
        <div className="brand-lockup"><OmarLogo /><strong>OMAR</strong></div>
        <h1>{title}</h1>
        {children}
      </section>
    </main>
  );
}

/**
 * `username`: the daemon's Linux account, filled in so only the password is
 * left to type. `overlay`: over a studio whose sign-in lapsed, which stays as
 * it was behind.
 */
function SignIn({ origin, username, onSignedIn, overlay = false }: { origin: string; username?: string; onSignedIn: () => void; overlay?: boolean }) {
  const t = useT();
  const [user, setUser] = useState(username ?? "");
  const [password, setPassword] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  async function submit(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setError("");
    try {
      await signIn(origin, user.trim(), password);
      setPassword("");
      onSignedIn();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setBusy(false);
    }
  }
  return (
    <Card title={t("gate.signIn")} overlay={overlay}>
      <form className="gate-form" onSubmit={(event) => void submit(event)}>
        <label>{t("gate.username")}<input name="username" autoComplete="username" autoCapitalize="none" spellCheck={false} autoFocus={!username} value={user} onChange={(event) => setUser(event.target.value)} /></label>
        <label>{t("gate.password")}<input name="password" type="password" autoComplete="current-password" autoFocus={Boolean(username)} value={password} onChange={(event) => setPassword(event.target.value)} /></label>
        {error ? <p role="alert" className="gate-error">{error}</p> : null}
        <button type="submit" disabled={busy || !user || !password}>{busy ? t("gate.signingIn") : t("gate.signIn")}</button>
      </form>
      <p className="gate-note">{overlay ? t("gate.signedOutNote") : t("gate.vaultNote")}</p>
    </Card>
  );
}
