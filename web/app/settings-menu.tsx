"use client";

import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { HTML_LANG, LANGUAGE_NAMES, LANGUAGES, storeLanguage, useLanguage, useT, type Language } from "./lib/i18n";

export type Theme = "dark" | "light";

/** Where the choice is kept; `layout.tsx` reads the same key before paint. */
export const THEME_KEY = "omar.theme";

function applyTheme(theme: Theme) {
  if (theme === "light") document.documentElement.dataset.theme = "light";
  else delete document.documentElement.dataset.theme;
  try {
    localStorage.setItem(THEME_KEY, theme);
  } catch {
    // Private windows may refuse storage; the choice still holds for the page.
  }
}

/** Where "Show terminal" is kept: off, agents open as chats. */
export const SHOW_TERMINAL_KEY = "omar.showTerminal";

const SHOW_TERMINAL_EVENT = "omar-show-terminal";
/** Kept here too, for a browser that refuses storage. */
let showTerminalFallback = false;

function readShowTerminal(): boolean {
  try {
    return localStorage.getItem(SHOW_TERMINAL_KEY) === "on";
  } catch {
    return showTerminalFallback;
  }
}

function storeShowTerminal(on: boolean) {
  showTerminalFallback = on;
  try {
    if (on) localStorage.setItem(SHOW_TERMINAL_KEY, "on");
    else localStorage.removeItem(SHOW_TERMINAL_KEY);
  } catch {
    // As for the theme: the choice still holds for the page.
  }
  window.dispatchEvent(new Event(SHOW_TERMINAL_EVENT));
}

function subscribeShowTerminal(onChange: () => void) {
  window.addEventListener(SHOW_TERMINAL_EVENT, onChange);
  window.addEventListener("storage", onChange);
  return () => {
    window.removeEventListener(SHOW_TERMINAL_EVENT, onChange);
    window.removeEventListener("storage", onChange);
  };
}

/**
 * Whether this browser shows agents' terminals instead of their chats. Off
 * in the server render, then this browser's choice.
 */
export function useShowTerminal(): boolean {
  return useSyncExternalStore(subscribeShowTerminal, readShowTerminal, () => false);
}

/** Signed in on the login screen, as root. */
export type Account = {
  user: string;
  onSignOut: () => void;
};

/**
 * Settings: this browser's theme and language, and the daemon's backends, secrets, usage, the
 * assistant's memory and upgrading OMAR where it has them.
 *
 * Dark is the default and the server render, so the attribute is only ever
 * added for light. The choice outlives the page through local storage and is
 * applied before paint by a script in the layout, so a light page does not
 * flash dark while React loads. The language is kept and applied the same way,
 * but only to `<html lang>` before paint; the words follow once React runs.
 */
export function SettingsMenu({
  onOpenBackends,
  onOpenSecrets,
  onOpenUsage,
  onOpenMemory,
  onOpenUpgrade,
  account,
  advanced = false,
}: {
  /** Opens the Backends page; absent where nothing can be connected. */
  onOpenBackends?: () => void;
  /** Opens the Secrets page; absent on a read-only view. */
  onOpenSecrets?: () => void;
  /** Opens the Usage page; absent on a read-only view. */
  onOpenUsage?: () => void;
  /** Opens the assistant's Memory manager; absent on a read-only view. */
  onOpenMemory?: () => void;
  /** Opens Upgrade OMAR; absent on a read-only view. */
  onOpenUpgrade?: () => void;
  account?: Account;
  /** Offer the Advanced section's Show terminal toggle. */
  advanced?: boolean;
} = {}) {
  const t = useT();
  const language = useLanguage();
  const showTerminal = useShowTerminal();
  // Read off the document rather than storage: the layout script has already
  // applied the stored choice by the time this runs. Nothing visible depends
  // on it until the menu opens, so the server's "dark" never mismatches.
  const [theme, setTheme] = useState<Theme>(() =>
    typeof document !== "undefined" &&
    document.documentElement.dataset.theme === "light"
      ? "light"
      : "dark",
  );
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!open) return;
    const dismiss = (event: MouseEvent) => {
      if (!rootRef.current?.contains(event.target as Node)) setOpen(false);
    };
    window.addEventListener("mousedown", dismiss);
    return () => window.removeEventListener("mousedown", dismiss);
  }, [open]);

  function choose(next: Theme) {
    applyTheme(next);
    setTheme(next);
    setOpen(false);
  }

  function chooseLanguage(next: Language) {
    storeLanguage(next);
    setOpen(false);
  }

  return (
    <div className="settings-menu" ref={rootRef}>
      <button
        type="button"
        className="settings-trigger"
        aria-haspopup="menu"
        aria-expanded={open}
        aria-label={t("settings.title")}
        title={t("settings.title")}
        onClick={() => setOpen((was) => !was)}
      >
        {/* A gear: the menu holds more than the theme. */}
        <svg
          className="settings-gear"
          viewBox="0 0 24 24"
          width="16"
          height="16"
          aria-hidden="true"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.8"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <circle cx="12" cy="12" r="3" />
          <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z" />
        </svg>
      </button>
      {open ? (
        <div className="settings-options" role="menu" aria-label={t("settings.title")}>
          <span className="settings-heading">{t("settings.theme")}</span>
          {(["light", "dark"] as const).map((option) => (
            <button
              key={option}
              type="button"
              role="menuitemradio"
              aria-checked={theme === option}
              className={theme === option ? "current" : undefined}
              onClick={() => choose(option)}
            >
              {option === "light" ? t("settings.themeLight") : t("settings.themeDark")}
              {theme === option ? <span aria-hidden="true">✓</span> : null}
            </button>
          ))}
          <span className="settings-heading">{t("settings.language")}</span>
          {LANGUAGES.map((option) => (
            <button
              key={option}
              type="button"
              role="menuitemradio"
              aria-checked={language === option}
              className={language === option ? "current" : undefined}
              lang={HTML_LANG[option]}
              onClick={() => chooseLanguage(option)}
            >
              {LANGUAGE_NAMES[option]}
              {language === option ? <span aria-hidden="true">✓</span> : null}
            </button>
          ))}
          {onOpenBackends ? (
            <>
              <span className="settings-heading">{t("settings.backends")}</span>
              <button
                type="button"
                role="menuitem"
                onClick={() => {
                  setOpen(false);
                  onOpenBackends();
                }}
              >
                {t("settings.connectBackends")}
              </button>
            </>
          ) : null}
          {onOpenSecrets ? (
            <>
              <span className="settings-heading">{t("settings.vault")}</span>
              <button
                type="button"
                role="menuitem"
                onClick={() => {
                  setOpen(false);
                  onOpenSecrets();
                }}
              >
                {t("settings.secrets")}
              </button>
            </>
          ) : null}
          {onOpenUsage ? (
            <>
              <span className="settings-heading">{t("settings.usageHeading")}</span>
              <button
                type="button"
                role="menuitem"
                onClick={() => {
                  setOpen(false);
                  onOpenUsage();
                }}
              >
                {t("settings.usage")}
              </button>
            </>
          ) : null}
          {onOpenMemory ? (
            <>
              <span className="settings-heading">{t("settings.assistant")}</span>
              <button
                type="button"
                role="menuitem"
                onClick={() => {
                  setOpen(false);
                  onOpenMemory();
                }}
              >
                {t("settings.memory")}
              </button>
            </>
          ) : null}
          {onOpenUpgrade ? (
            <>
              <span className="settings-heading">OMAR</span>
              <button
                type="button"
                role="menuitem"
                onClick={() => {
                  setOpen(false);
                  onOpenUpgrade();
                }}
              >
                {t("settings.upgrade")}
              </button>
            </>
          ) : null}
          {advanced ? (
            <>
              <span className="settings-heading">{t("settings.advanced")}</span>
              <button
                type="button"
                role="menuitemcheckbox"
                aria-checked={showTerminal === true}
                className={showTerminal ? "current" : undefined}
                title={t("settings.showTerminalHint")}
                onClick={() => {
                  storeShowTerminal(!showTerminal);
                }}
              >
                {t("settings.showTerminal")}
                {showTerminal ? <span aria-hidden="true">✓</span> : null}
              </button>
            </>
          ) : null}
          {account ? (
            <>
              <span className="settings-heading">{t("settings.signedInAs", { user: account.user })}</span>
              <button
                type="button"
                role="menuitem"
                onClick={() => {
                  setOpen(false);
                  account.onSignOut();
                }}
              >
                {t("settings.signOut")}
              </button>
            </>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
