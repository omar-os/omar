/**
 * Synthetic Mission Control history for the chat-switch perf test.
 *
 * Shaped like a real operator's `chats.json` (sizes, roles, progress notes,
 * one large design proposal) but every word is generated, so nothing private
 * is ever committed. Deterministic: the same seed writes the same bytes.
 *
 *   node tests/perf/chat-fixtures.mjs <dir>   writes <dir>/chats.json
 */

import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
/** A real, compilable program of about the size the operator's design had (~9 KB). */
const PROGRAM = readFileSync(resolve(here, "../../../tests/topology/src/BusinessLoop.omar"), "utf8");

export const SHORT = { id: "00000000-0000-4000-8000-000000000001", title: "Short chat" };
/** Like the chat that took ~14 s: ~70 messages, ~250 KB, one ~155 KB design. */
export const DESIGN = { id: "00000000-0000-4000-8000-000000000002", title: "Design heavy chat" };
/** Many ordinary messages: what replaying and rendering a long backlog costs. */
export const LONG = { id: "00000000-0000-4000-8000-000000000003", title: "Five hundred messages" };
/** A year of use: long replies and pasted screenshots among 1,200 messages. */
export const HUGE = { id: "00000000-0000-4000-8000-000000000004", title: "Twelve hundred messages" };
export const LARGE_CHATS = [DESIGN, LONG];
/** Messages a chat opens with in Mission Control (`CHAT_OPEN`). */
export const OPEN_PAGE = 7;
/** Messages each older page adds on scroll (`CHAT_PAGE`). */
export const OLDER_PAGE = 50;

function random(seed) {
  let state = seed >>> 0;
  return () => {
    state = (state * 1664525 + 1013904223) >>> 0;
    return state / 2 ** 32;
  };
}

const WORDS = ("the agent reviewer planner port reaction output input timer workflow topology design proposal " +
  "operator assistant should could will run check property proof lean schema field value error retry deadline " +
  "budget queue message channel summary report draft approve reject state deploy source compile build test " +
  "release branch merge commit config secret key token rotate vault access audit log trace event snapshot").split(" ");

function words(next, count) {
  const out = [];
  for (let i = 0; i < count; i += 1) out.push(WORDS[Math.floor(next() * WORDS.length)]);
  return out.join(" ");
}

function sentence(next) {
  const text = words(next, 8 + Math.floor(next() * 14));
  return `${text[0].toUpperCase()}${text.slice(1)}.`;
}

/** Markdown with the constructs assistants use: headings, lists, code, tables. */
function markdown(next, bytes) {
  const blocks = [];
  let size = 0;
  while (size < bytes) {
    const kind = next();
    let block;
    if (kind < 0.45) block = Array.from({ length: 2 + Math.floor(next() * 3) }, () => sentence(next)).join(" ");
    else if (kind < 0.6) block = `### ${words(next, 3)}`;
    else if (kind < 0.78) block = Array.from({ length: 3 + Math.floor(next() * 4) }, (_, i) => `${i + 1}. **${words(next, 2)}**: ${sentence(next)} \`${words(next, 1)}\``).join("\n");
    else if (kind < 0.9) block = "```\n" + Array.from({ length: 4 + Math.floor(next() * 6) }, () => `  ${words(next, 5)}`).join("\n") + "\n```";
    else block = `| ${words(next, 1)} | ${words(next, 1)} | ${words(next, 1)} |\n|---|---|---|\n` + Array.from({ length: 3 + Math.floor(next() * 4) }, () => `| ${words(next, 2)} | ${words(next, 3)} | ${words(next, 2)} |`).join("\n");
    blocks.push(block);
    size += block.length + 2;
  }
  return blocks.join("\n\n");
}

/** The same shape as a real proposal: a topology preview plus Lean properties. */
function design(next, { agents, ports, reactions, edges, properties, team, sourceLines = 200 }) {
  const instances = Array.from({ length: Math.max(1, Math.ceil(agents / 2)) }, (_, i) => ({
    id: `instance::i${i}`, name: `i${i}`, team: `${team}${i}`, parent: i === 0 ? "" : "i0",
  }));
  const agentList = Array.from({ length: agents }, (_, i) => ({
    id: `agent::i${i % instances.length}.agent${i}`, name: `i${i % instances.length}.agent${i}`,
    backend: "Claude", instance: `i${i % instances.length}`, lifetime: null, attempts: [],
  }));
  const portList = Array.from({ length: ports }, (_, i) => ({
    id: `port::i${i % instances.length}.port${i}`, name: `i${i % instances.length}.port${i}`,
    kind: i % 7 === 0 ? "input" : i % 11 === 0 ? "output" : "action", type: "string",
    delay: null, value: null, last_tag: null, instance: `i${i % instances.length}`,
  }));
  const reactionList = Array.from({ length: reactions }, (_, i) => {
    const agent = agentList[i % agents];
    return {
      id: `reaction::${agent.instance}.reaction.${i}`, name: `reaction.${i}`, title: words(next, 4),
      description: Array.from({ length: 2 }, () => sentence(next)).join(" "), agent: agent.id, order: i,
      triggers: [portList[i % ports].id, portList[(i * 3 + 1) % ports].id], effects: [portList[(i + 1) % ports].id],
      contract: words(next, 1), status: "idle", invocation_id: null, instance: agent.instance, within: null,
      prompt: Array.from({ length: 6 }, () => sentence(next)).join(" "),
    };
  });
  const nodes = [...portList.map((p) => p.id), ...reactionList.map((r) => r.id)];
  const edgeList = Array.from({ length: edges }, (_, i) => {
    const source = nodes[i % nodes.length];
    const target = nodes[(i * 7 + 3) % nodes.length];
    return { id: `edge::${i}:${source}->${target}`, kind: i % 3 ? "trigger" : "effect", source, target, delay: 0 };
  });
  return {
    program: PROGRAM,
    files: { "schemas/decision.json": JSON.stringify({ type: "object", properties: { decision: { type: "string" } } }) },
    inputs: { "design.brief": markdown(next, 2600) },
    preview: {
      protocol_version: 1, team, sequence: 0, status: "ready", current_tag: null, lag: null,
      instances, agents: agentList, ports: portList, timers: [], reactions: reactionList, edges: edgeList,
    },
    lemmas: "",
    properties: Array.from({ length: properties }, (_, i) => ({
      name: `property_${i}_${words(next, 2).replace(/ /g, "_")}`, description: sentence(next), proved: i % 4 !== 3,
      statement: words(next, 20), proof: words(next, 45), theorem: words(next, 80),
      source: `import Omar.Reactor\n\n${Array.from({ length: sourceLines }, () => `-- ${words(next, 9)}`).join("\n")}`,
      mentions: [portList[i % ports].name, reactionList[i % reactions].name], problems: [],
    })),
  };
}

function message(sequence, role, text, extra = {}) {
  return { sequence, role, text, progress: false, design: null, selection: [], ...extra };
}

/** Alternating operator/assistant turns, `progress` notes, and optional designs. */
function conversation(seed, { id, title, messages, bytesPerMessage, designs = [], longEvery = 0, imageEvery = 0 }) {
  const next = random(seed);
  const list = [];
  for (let sequence = 1; sequence <= messages; sequence += 1) {
    const operator = sequence % 2 === 1 && sequence % 7 !== 0;
    const spec = designs.find((item) => item.at === sequence);
    if (spec) {
      list.push(message(sequence, "assistant", sentence(next) + " " + sentence(next), { design: design(next, spec) }));
    } else if (operator) {
      const text = Array.from({ length: 1 + Math.floor(next() * 3) }, () => sentence(next)).join(" ");
      // As the composer sends a pasted image: a line naming the saved file.
      const image = imageEvery && sequence % imageEvery === 1 ? `\n[Attached image: /attachments/${id.slice(0, 24)}${String(sequence).padStart(12, "0")}.png]` : "";
      list.push(message(sequence, "operator", text + image));
    } else {
      const progress = sequence % 6 === 0;
      const long = longEvery && sequence % longEvery === 0;
      const size = progress ? 120 : long ? 12_000 : Math.round(bytesPerMessage * (0.4 + next() * 1.2));
      list.push(message(sequence, "assistant", progress ? sentence(next) : markdown(next, size), { progress }));
    }
  }
  const created = 1_790_000_000 + seed * 1000;
  return {
    id, title, ea_id: null, created_at: created, updated_at: created + messages * 30, messages: list,
    workspace: { revision: 0, name: title, draft: null },
  };
}

export function history() {
  const conversations = [
    conversation(1, { ...SHORT, messages: 3, bytesPerMessage: 400 }),
    conversation(2, {
      ...DESIGN, messages: 70, bytesPerMessage: 2900,
      designs: [{ at: 2, agents: 10, ports: 47, reactions: 27, edges: 84, properties: 6, team: "KeyRotation", sourceLines: 205 }],
    }),
    conversation(3, { ...LONG, messages: 500, bytesPerMessage: 650 }),
    conversation(4, { ...HUGE, messages: 1200, bytesPerMessage: 650, longEvery: 40, imageEvery: 25 }),
  ];
  for (let i = 0; i < 10; i += 1) {
    const withDesign = i < 2;
    conversations.push(conversation(10 + i, {
      id: `00000000-0000-4000-8000-0000000001${String(i).padStart(2, "0")}`,
      title: `Other chat ${i + 1}`,
      messages: withDesign ? 20 : 6 + i * 2,
      bytesPerMessage: withDesign ? 1200 : 900,
      designs: withDesign ? [{ at: 4, agents: 6, ports: 20, reactions: 10, edges: 30, properties: 3, team: `Other${i}`, sourceLines: 120 }] : [],
    }));
  }
  // Short chat is where every switch starts, so start there.
  return { version: 1, active_id: SHORT.id, conversations, imported_histories: [], removed_ids: [], deleted_ids: [] };
}

/** Messages a chat shows once open: its newest page. */
export function shownOnOpen(id) {
  return Math.min(history().conversations.find((chat) => chat.id === id).messages.length, OPEN_PAGE);
}

/** Writes `<dir>/chats.json` and returns its size in bytes. */
export function writeHistory(dir) {
  mkdirSync(dir, { recursive: true });
  const body = JSON.stringify(history());
  writeFileSync(resolve(dir, "chats.json"), body, { mode: 0o600 });
  return Buffer.byteLength(body);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const dir = process.argv[2];
  if (!dir) throw new Error("usage: node tests/perf/chat-fixtures.mjs <dir>");
  const size = writeHistory(dir);
  for (const chat of history().conversations) {
    const bytes = JSON.stringify(chat).length;
    const largest = Math.max(...chat.messages.map((m) => JSON.stringify(m).length));
    console.log(`${chat.title.padEnd(24)} ${String(chat.messages.length).padStart(4)} msgs ${String(bytes).padStart(7)} B  largest ${largest} B`);
  }
  console.log(`chats.json: ${size} B`);
}
