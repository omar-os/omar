/**
 * The UI's own words in English and Simplified Chinese, and this browser's
 * choice between them. Only the chrome is translated: what users, agents, the
 * runtime and `.omar` programs say is shown as it is.
 *
 * `zh` is typed by `en`'s keys, so a string added to one and not the other
 * fails to compile. `{name}` in a string is filled from `t`'s `vars`.
 */

import { useCallback, useSyncExternalStore } from "react";
import { en, zh } from "./strings.ts";

export type Language = "en" | "zh";
export type MessageKey = keyof typeof en;
export type Translate = (key: MessageKey, vars?: Record<string, string | number>) => string;

export const LANGUAGES: readonly Language[] = ["en", "zh"];
/** What each language is called in the menu: in itself, so it can be found. */
export const LANGUAGE_NAMES: Record<Language, string> = { en: "English", zh: "中文" };
/** `<html lang>` for each language. */
export const HTML_LANG: Record<Language, string> = { en: "en", zh: "zh-CN" };

/** Where the choice is kept; `layout.tsx` reads the same key before paint. */
export const LANGUAGE_KEY = "omar.language";

export const dictionaries: Record<Language, Record<MessageKey, string>> = { en, zh };

/**
 * The language to show: the stored choice if there is one, else Chinese for a
 * browser that prefers it, else English. Mirrored by the layout's script.
 */
export function resolveLanguage(stored: string | null | undefined, browser: string | null | undefined): Language {
  if (stored === "en" || stored === "zh") return stored;
  return browser?.toLowerCase().startsWith("zh") ? "zh" : "en";
}

/** Whether `key` names a string: for keys built from values a server sends. */
export function isMessageKey(key: string): key is MessageKey {
  return Object.hasOwn(en, key);
}

/**
 * `key` in `language`, with `{name}` placeholders filled from `vars`. A key
 * neither dictionary has (one built from an unexpected value) reads as itself.
 */
export function translate(language: Language, key: MessageKey, vars?: Record<string, string | number>): string {
  const text: string = dictionaries[language][key] ?? en[key] ?? key;
  if (!vars) return text;
  return text.replace(/\{(\w+)\}/g, (whole, name: string) => (name in vars ? String(vars[name]) : whole));
}

/** English, for helpers outside React whose callers may not pass a language. */
export const english: Translate = (key, vars) => translate("en", key, vars);

const LANGUAGE_EVENT = "omar-language";
/** Kept here too, for a browser that refuses storage. */
let fallback: Language | null = null;

function readLanguage(): Language {
  let stored: string | null = fallback;
  try {
    stored = localStorage.getItem(LANGUAGE_KEY) ?? fallback;
  } catch {
    // Private windows may refuse storage; the page's choice still holds.
  }
  return resolveLanguage(stored, navigator.language);
}

/** Remembers `language` in this browser and shows it everywhere at once. */
export function storeLanguage(language: Language) {
  fallback = language;
  try {
    localStorage.setItem(LANGUAGE_KEY, language);
  } catch {
    // As for the theme: the choice still holds for the page.
  }
  document.documentElement.lang = HTML_LANG[language];
  window.dispatchEvent(new Event(LANGUAGE_EVENT));
}

// The layout's script sets `<html lang>` before paint in the Worker build; the
// SPA has no such script, so it is set as soon as this module loads.
if (typeof document !== "undefined") document.documentElement.lang = HTML_LANG[readLanguage()];

function subscribe(onChange: () => void) {
  // Another tab's choice arrives as a storage event; follow it here too.
  const fromOtherTab = () => {
    document.documentElement.lang = HTML_LANG[readLanguage()];
    onChange();
  };
  window.addEventListener(LANGUAGE_EVENT, onChange);
  window.addEventListener("storage", fromOtherTab);
  return () => {
    window.removeEventListener(LANGUAGE_EVENT, onChange);
    window.removeEventListener("storage", fromOtherTab);
  };
}

/**
 * This browser's language. English in the server render, so hydration
 * matches; then the stored choice.
 */
export function useLanguage(): Language {
  return useSyncExternalStore(subscribe, readLanguage, () => "en");
}

/**
 * `key` in this browser's language now, for effects and callbacks: text they
 * store stays in the language it was made in.
 */
export const tr: Translate = (key, vars) =>
  translate(typeof window === "undefined" ? "en" : readLanguage(), key, vars);

/** `t(key, vars)` in this browser's language; rerenders when it changes. */
export function useT(): Translate {
  const language = useLanguage();
  return useCallback((key, vars) => translate(language, key, vars), [language]);
}
