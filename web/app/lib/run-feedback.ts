import { english, type Translate } from "./i18n.ts";
import type { DiagramAgent } from "./protocol.ts";

export function describeRunFailure(error: string, agents: DiagramAgent[], t: Translate = english): {
  summary: string;
  guidance: string;
} {
  if (error.includes("failed to invoke cargo")) {
    return {
      summary: t("failure.cargo"),
      guidance: t("failure.cargoGuidance"),
    };
  }
  const timeout = /'([^']+)' did not answer within (\d+)s/.exec(error);
  if (timeout) {
    const [, name, secondsText] = timeout;
    const seconds = Number(secondsText);
    const duration = seconds % 60 === 0
      ? seconds === 60 ? t("failure.minute") : t("failure.minutes", { n: seconds / 60 })
      : t("failure.seconds", { n: seconds });
    const manual = agents.some((agent) => agent.name === name && agent.backend.toLowerCase() === "web");
    return manual ? {
      summary: t("failure.manualTimeout", { name, duration }),
      guidance: t("failure.manualGuidance"),
    } : {
      summary: t("failure.timeout", { name, duration }),
      guidance: t("failure.timeoutGuidance"),
    };
  }
  return {
    summary: t("failure.stopped"),
    guidance: t("failure.stoppedGuidance"),
  };
}
