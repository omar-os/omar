"use client";

import { useCallback, useEffect, useState, type FormEvent, type ReactNode } from "react";
import { OmarLogo } from "./chat-history";
import { Studio } from "./studio";
import { fetchGate, signIn, signOut, type Gate as GateState } from "./lib/login-client";

/** How often an open page checks it is still signed in. */
const RECHECK_MS = 5000;

/**
 * Mission Control as `omar serve` hands it out. With no password set it is
 * just the studio. Once root has one, every browser (this machine's too)
 * signs in first; signing in also unlocks the vault after a restart. The page
 * keeps checking, so a new password (`omar passwd`, which signs every browser
 * out) or a restart brings the login screen back.
 */
export function Gate({ origin }: { origin: string }) {
  const [gate, setGate] = useState<GateState | null>(null);
  const [error, setError] = useState("");
  const refresh = useCallback(() => {
    fetchGate(origin)
      .then((next) => {
        setGate((current) => (current?.kind === next.kind ? current : next));
        setError("");
      })
      .catch((cause: unknown) => setError(cause instanceof Error ? cause.message : String(cause)));
  }, [origin]);
  useEffect(() => {
    refresh();
    const timer = window.setInterval(refresh, RECHECK_MS);
    return () => window.clearInterval(timer);
  }, [refresh]);

  if (error && gate === null) return <Card title="Can't reach OMAR"><p role="alert" className="gate-error">{error}</p></Card>;
  if (gate === null) return <main className="studio-shell"><p className="workspace-loading" role="status">Opening OMAR…</p></main>;
  if (gate.kind === "open") return <Studio serveUrl={origin} />;
  if (gate.kind === "signed-out") return <SignIn origin={origin} onSignedIn={refresh} />;
  const account = {
    user: gate.user,
    onSignOut: () => void signOut(origin).then(refresh),
  };
  return <Studio serveUrl={origin} account={account} />;
}

function Card({ title, children }: { title: string; children: ReactNode }) {
  return (
    <main className="gate">
      <section className="gate-card">
        <div className="brand-lockup"><OmarLogo /><strong>OMAR</strong></div>
        <h1>{title}</h1>
        {children}
      </section>
    </main>
  );
}

function SignIn({ origin, onSignedIn }: { origin: string; onSignedIn: () => void }) {
  const [user, setUser] = useState("");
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
    <Card title="Sign in">
      <form className="gate-form" onSubmit={(event) => void submit(event)}>
        <label>Username<input name="username" autoComplete="username" autoCapitalize="none" spellCheck={false} autoFocus value={user} onChange={(event) => setUser(event.target.value)} /></label>
        <label>Password<input name="password" type="password" autoComplete="current-password" value={password} onChange={(event) => setPassword(event.target.value)} /></label>
        {error ? <p role="alert" className="gate-error">{error}</p> : null}
        <button type="submit" disabled={busy || !user || !password}>{busy ? "Signing in…" : "Sign in"}</button>
      </form>
      <p className="gate-note"><code>root</code>, with the password set on this machine by <code>omar passwd</code>. Signing in also unlocks the vault.</p>
    </Card>
  );
}
