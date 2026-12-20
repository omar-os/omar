"use client";

import { ASSISTANT, type BlockedAgent } from "./lib/runtime-client";

/**
 * Agents stopped on a prompt in their terminal, such as a sign-in, update or
 * approval dialog OMAR cannot answer for them. Nothing moves until the
 * operator does, so each says what it asks and opens the terminal to answer.
 */
export function BlockedPrompts({
  blocked,
  onAttach,
}: {
  blocked: BlockedAgent[];
  /** Absent on a view-only port, where the terminal takes no keystrokes. */
  onAttach?: (agent: string) => void;
}) {
  if (blocked.length === 0) return null;
  return (
    <div className="blocked-prompts">
      {blocked.map(({ agent, prompt }) => {
        const name = agent === ASSISTANT ? "The assistant" : agent;
        return (
          <section key={agent} className="blocked-prompt" role="alert" aria-label={`${name} is waiting on a prompt`}>
            <header>
              <i aria-hidden="true" />
              <strong>{name} is waiting on a prompt</strong>
              {onAttach ? (
                <button type="button" onClick={() => onAttach(agent)}>Attach to answer</button>
              ) : null}
            </header>
            <pre>{prompt}</pre>
          </section>
        );
      })}
    </div>
  );
}
