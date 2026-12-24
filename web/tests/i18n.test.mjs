/**
 * The UI's language: English and Chinese say the same things, and the
 * choice resolves the same way in the layout's pre-paint script as in React.
 */

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import vm from "node:vm";

import { dictionaries, english, HTML_LANG, isMessageKey, LANGUAGE_KEY, resolveLanguage, translate } from "../app/lib/i18n.ts";

const placeholders = (text) => [...text.matchAll(/\{(\w+)\}/g)].map((match) => match[1]).sort();

test("English and Chinese have the same keys", () => {
  assert.deepEqual(Object.keys(dictionaries.zh).sort(), Object.keys(dictionaries.en).sort());
});

test("every string is filled in, with the same placeholders in both", () => {
  for (const [key, text] of Object.entries(dictionaries.en)) {
    const zh = dictionaries.zh[key];
    assert.ok(text.trim(), `en ${key} is empty`);
    assert.ok(zh.trim(), `zh ${key} is empty`);
    assert.deepEqual(placeholders(zh), placeholders(text), `placeholders differ for ${key}`);
  }
});

test("a stored choice wins; otherwise a Chinese browser gets Chinese", () => {
  assert.equal(resolveLanguage("en", "zh-CN"), "en");
  assert.equal(resolveLanguage("zh", "en-US"), "zh");
  assert.equal(resolveLanguage(null, "zh-CN"), "zh");
  assert.equal(resolveLanguage(null, "zh-TW"), "zh");
  assert.equal(resolveLanguage(null, "ZH"), "zh");
  assert.equal(resolveLanguage(null, "en-US"), "en");
  assert.equal(resolveLanguage(null, "fr"), "en");
  assert.equal(resolveLanguage(null, undefined), "en");
  // Anything else stored is ignored, not trusted.
  assert.equal(resolveLanguage("fr", "zh-CN"), "zh");
  assert.equal(resolveLanguage("", "en-GB"), "en");
});

test("placeholders are filled and English is the default", () => {
  assert.equal(translate("en", "settings.signedInAs", { user: "root" }), "Signed in as root");
  assert.equal(translate("zh", "settings.signedInAs", { user: "root" }), "已登录为 root");
  assert.equal(english("settings.language"), "Language");
  assert.equal(translate("zh", "settings.language"), "语言");
  // A missing value leaves its placeholder visible rather than "undefined".
  assert.equal(translate("en", "settings.signedInAs"), "Signed in as {user}");
});

test("a key built from a value no dictionary knows reads as itself, never blank", () => {
  // Run statuses come from the runtime; a newer one may send one this build lacks.
  assert.equal(isMessageKey("runStatus.running"), true);
  assert.equal(isMessageKey("runStatus.rebooting"), false);
  assert.equal(isMessageKey("toString"), false);
  assert.equal(translate("zh", "runStatus.rebooting"), "runStatus.rebooting");
});

test("the layout's pre-paint script resolves <html lang> as resolveLanguage does", async () => {
  const layout = await readFile(new URL("../app/layout.tsx", import.meta.url), "utf8");
  const pieces = [...layout.matchAll(/^\s*'(try\{.*\})',?\s*(?:\+)?\s*$/gm)].map((match) => match[1]);
  const script = pieces.find((piece) => piece.includes(LANGUAGE_KEY));
  assert.ok(script, "layout.tsx sets the language before paint");
  for (const stored of [null, "en", "zh", "fr"]) {
    for (const browser of ["en-US", "zh-CN", "zh-HK", "de", ""]) {
      const html = { lang: "en", dataset: {} };
      vm.runInNewContext(script, {
        localStorage: { getItem: (key) => (key === LANGUAGE_KEY ? stored : null) },
        navigator: { language: browser },
        document: { documentElement: html },
      });
      assert.equal(html.lang, HTML_LANG[resolveLanguage(stored, browser)], `stored ${stored}, browser ${browser}`);
    }
  }
});

test("a browser that refuses storage still gets a language before paint", async () => {
  const layout = await readFile(new URL("../app/layout.tsx", import.meta.url), "utf8");
  const script = [...layout.matchAll(/^\s*'(try\{.*\})',?\s*(?:\+)?\s*$/gm)]
    .map((match) => match[1])
    .find((piece) => piece.includes(LANGUAGE_KEY));
  const html = { lang: "en", dataset: {} };
  vm.runInNewContext(script, {
    localStorage: { getItem: () => { throw new Error("denied"); } },
    navigator: { language: "zh-CN" },
    document: { documentElement: html },
  });
  assert.equal(html.lang, "zh-CN");
});
