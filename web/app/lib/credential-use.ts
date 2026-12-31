import { english, type Translate } from "./i18n.ts";
import type { BackendStatus, ChatCredential, CredentialSource } from "./runtime-client.ts";

/** One credential in words, for either half of the line. */
function using(
  source: CredentialSource,
  available: boolean,
  last4: string | null,
  status: BackendStatus,
  t: Translate,
): string {
  // Whether its own sign-in still holds is the CLI's to say, not OMAR's.
  if (source === "subscription") {
    if (status.status === "signed_out") return t("backends.uses.signedOut");
    if (status.status !== "connected") return t("backends.uses.unknown");
    return status.via ? t("backends.uses.signInVia", { via: status.via }) : t("backends.uses.signIn");
  }
  if (!available) return t("backends.uses.missing");
  if (source === "provided") return t("backends.uses.provided");
  return last4 ? t("backends.uses.ownKeyHint", { last4 }) : t("backends.uses.ownKey");
}

/** Whether starting the chat's assistant again would give it another credential. */
function outdated(chat: ChatCredential, status: BackendStatus): boolean {
  const { credentials } = status;
  if (!chat.live || !chat.source || !credentials) return false;
  const next = credentials.active ?? "subscription";
  if (next !== chat.source) return true;
  if (next === "subscription") return false;
  if (credentials.available[next] !== chat.available) return true;
  const last4 = credentials.workflows?.last4;
  return next === "own_key" && Boolean(chat.last4 && last4 && chat.last4 !== last4);
}

/**
 * What a backend's agents use, for its row on the Backends page: the chat's
 * assistant when it runs on this backend (`chat`), and workflow agents. Null
 * when it is not installed, or from a runtime that does not say.
 */
export function credentialUse(
  status: BackendStatus,
  chat: ChatCredential | null,
  t: Translate = english,
): string | null {
  const workflows = status.credentials?.workflows;
  if (!workflows || status.status === "not_installed") return null;
  const parts: string[] = [];
  if (chat) {
    const what = chat.source
      ? using(chat.source, chat.available, chat.last4, status, t)
      : t("backends.uses.unknown");
    parts.push(t("backends.uses.chat", { what: chat.live ? what : t("backends.uses.whenItStarts", { what }) }));
  }
  parts.push(
    t("backends.uses.workflows", {
      what:
        workflows.state === "locked"
          ? t("backends.uses.locked")
          : using(workflows.source, workflows.state === "ready", workflows.last4, status, t),
    }),
  );
  if (chat && outdated(chat, status)) parts.push(t("backends.uses.outdated"));
  return parts.join(" ");
}
