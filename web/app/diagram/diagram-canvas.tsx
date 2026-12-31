"use client";

import {
  PointerEvent as ReactPointerEvent,
  WheelEvent as ReactWheelEvent,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import {
  formatCountdown,
  formatDuration,
  lifetimeLabel,
  runClockAt,
  webAgents,
  type DiagramSnapshot,
  type Lifetime,
} from "../lib/protocol";

/**
 * Runtime instances stay grouped with their boundary ports and reactions.
 * ELK computes the layered layout; SVG task cards apply the workflow design
 * without changing the topology or its connections.
 */

import { charUnits, taskCopy, taskTitleLines } from "../lib/task-copy";
import { useT } from "../lib/i18n";

type Point = { x: number; y: number };

type ElkPort = {
  id: string;
  x?: number;
  y?: number;
  width?: number;
  height?: number;
};

type ElkSection = {
  startPoint: Point;
  endPoint: Point;
  bendPoints?: Point[];
};

type ElkEdge = {
  id: string;
  sources?: string[];
  targets?: string[];
  sections?: ElkSection[];
};

type ElkNode = {
  id: string;
  x?: number;
  y?: number;
  width?: number;
  height?: number;
  ports?: ElkPort[];
  edges?: ElkEdge[];
  children?: ElkNode[];
  /** Set on the way in; ELK does not return it. */
  layoutOptions?: Record<string, string>;
};

type Box = { x: number; y: number; width: number; height: number };

const REACTION_SIZE = { width: 300, height: 110 };
/**
 * How far a task card's chevron ends reach in: the left notch and the right
 * point. Shallow, so the shape only says which way work flows and the text
 * keeps nearly all the width.
 */
const CHEVRON_DEPTH = 12;
/** Task text starts after the order badge and leaves room for the deadline. */
const REACTION_TEXT_X = 48;
/**
 * The stopwatch a `within` deadline is drawn as, and the room it needs.
 *
 * A face plus a crown, so it reads as a stopwatch rather than the clock a timer
 * already uses — one counts down against a reaction, the other fires on its
 * own. It sits before the task card's edge with its interval beneath, and the
 * node widens to hold both rather than crowding the name.
 */
const WITHIN_RADIUS = 7;
const WITHIN_ROOM = 40;
/** Plus the chevron's point, which takes no room from the text. */
const REACTION_MAX_WIDTH = 380 + CHEVRON_DEPTH;
/** An action's triangle: wider than tall, so its letter has room. */
const ACTION_SIZE = { width: 28, height: 24 };
/** A timer's clock face. Larger than an action: it carries two hands. */
const CLOCK_SIZE = { width: 34, height: 34 };
const PORT_SIZE = { width: 12, height: 12 };
const TEAM_PADDING = { top: 30, right: 78, bottom: 30, left: 78 };
/**
 * Room under a clock for its captions, which hang below the box ELK sees:
 * name, schedule and, on a live run, the countdown. Reserved whenever the
 * container holds a timer rather than only while counting, so starting the
 * run does not move the boxes.
 */
const CLOCK_CAPTIONS = 14;
const CANVAS_MARGIN = 28;
/** Feedback edges leave and re-enter horizontally before dropping to a lane. */
/**
 * Room at the top of a container for its name and subtitle, drawn inside it.
 *
 * Reserved as top padding before layout, so ELK places the children and the
 * ports they connect to below it. Moving ports after layout instead leaves
 * edges on a staircase, and `spacing.portsSurrounding` moves the ports without
 * the children ELK routes to.
 */
const TITLE_BAND = 34;
/** Least vertical gap between two ports on the same side. */
const PORT_GAP = 16;
/** The same, for where edges meet a task card's sides. */
const CARD_PORT_GAP = 12;

/** How long the view takes to settle when it is fitted. */
const GLIDE_MS = 320;

const WRAP_STUB = 16;
const WRAP_LANE_GAP = 22;
const WRAP_LANE_STEP = 13;
/** Low enough that a wide program still fits a narrow panel. */
const MIN_SCALE = 0.04;
const MAX_SCALE = 1.6;
/** A tight layout should not be blown up to fill a large panel. */
const FIT_SCALE_CEILING = 1.15;

type Viewport = { scale: number; x: number; y: number };

type PortView = {
  id: string;
  name: string;
  kind: "input" | "output";
  center: Point;
};

type ActionView = {
  id: string;
  name: string;
  hasValue: boolean;
  center: Point;
};

type TimerView = {
  id: string;
  name: string;
  offset: number;
  period: number;
  /** Where the hand sits, 0..1 through the current period. */
  phase: number;
  /** True on the tag it fired at, which is when the face pulses. */
  firing: boolean;
  /**
   * The tag it last fired at, as a string: the hand is keyed on it, so each
   * firing is a fresh hand and its sweep plays again, even when the timer
   * fires on consecutive tags and the face never stops reading as firing.
   */
  firedKey: string;
  /**
   * When it fires next, in the run's own time, or null for a one-shot that
   * has fired and has nothing left to wait for.
   */
  next: number | null;
  center: Point;
};

type ReactionView = {
  id: string;
  order: number;
  /** Its number among its own team instance's tasks, which is how the source reads. */
  localOrder: number;
  name: string;
  meta: string;
  contract: string;
  /** One line of what the task asks, from its prompt; the contract for a code reaction. */
  summary: string;
  backend: string;
  /** How long its agent's conversation lives, when the program says: `per tag`. */
  lifetime: string | null;
  status: string;
  box: Box;
  /** The agent that runs it, which is whose terminal opens on double click. */
  agent: string;
  /** Nanoseconds from `within`, drawn as a stopwatch. Null when unbounded. */
  within: number | null;
  /** Whether a web client answers this reaction rather than a spawned agent. */
  web: boolean;
};

type EdgeView = {
  id: string;
  kind: string;
  path: string;
  /** The rest of the line, when a delay label breaks it. */
  tail: string | null;
  /** The delay, drawn in the break. Null when there is none. */
  delay: { text: string; at: Point; horizontal: boolean } | null;
};

type ContainerView = {
  id: string;
  /** The instance name, which is what the program calls this box. */
  name: string;
  /** The team it was instantiated from, shown beneath the name. */
  team: string;
  /** The container this one is drawn inside, or null at the top level. */
  parent: string | null;
  box: Box;
};

type Layout = {
  containers: ContainerView[];
  status: string;
  ports: PortView[];
  actions: ActionView[];
  timers: TimerView[];
  reactions: ReactionView[];
  edges: EdgeView[];
  width: number;
  height: number;
};

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}

const CARD_END_PADDING = 11;

/** Shapes are drawn at the origin and placed by a group transform, so that
 * layout changes animate rather than jumping. */
/** Pointer travel that turns a click into a pan. */
const DRAG_SLOP = 4;

const ORIGIN: Point = { x: 0, y: 0 };

/**
 * Break a polyline so a label can sit in the gap.
 *
 * The alternative is drawing the number over the line and hiding what is behind
 * it, which needs to know the colour there — and an edge crosses both the
 * canvas and the containers it passes through, which are different. A real gap
 * shows whatever is actually behind.
 *
 * Broken on the longest segment: the most room, and never on a corner.
 */
function breakForLabel(
  points: Point[],
  gap: number,
): { before: Point[]; after: Point[]; at: Point; horizontal: boolean } | null {
  let index = -1;
  let longest = -1;
  for (let i = 0; i < points.length - 1; i += 1) {
    const length =
      Math.abs(points[i + 1].x - points[i].x) + Math.abs(points[i + 1].y - points[i].y);
    if (length > longest) {
      longest = length;
      index = i;
    }
  }
  // Not enough line to take a bite out of and still read as a line.
  if (index < 0 || longest < gap + 20) return null;

  const a = points[index];
  const b = points[index + 1];
  const horizontal = Math.abs(b.x - a.x) >= Math.abs(b.y - a.y);
  const at = { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 };
  const half = gap / 2;
  const step = horizontal ? Math.sign(b.x - a.x) : Math.sign(b.y - a.y);
  const stop = horizontal
    ? { x: at.x - step * half, y: at.y }
    : { x: at.x, y: at.y - step * half };
  const resume = horizontal
    ? { x: at.x + step * half, y: at.y }
    : { x: at.x, y: at.y + step * half };
  return {
    before: [...points.slice(0, index + 1), stop],
    after: [resume, ...points.slice(index + 1)],
    at,
    horizontal,
  };
}

/** Right-pointing port triangle, centred on the container boundary. */
function portTriangle({ x, y }: Point): string {
  return `${x - 5},${y - 6.5} ${x + 6.5},${y} ${x - 5},${y + 6.5}`;
}

/** A task card's outline: a right-pointing chevron, notched left, pointed right. */
function chevronPath(width: number, height: number): string {
  const d = CHEVRON_DEPTH;
  return `M0 0 H${width - d} L${width} ${height / 2} L${width - d} ${height} H0 L${d} ${height / 2} Z`;
}

/**
 * Where a task card's outline is at height `y` on the given side: on the
 * notch's slope for a trigger arriving, on the point's for an effect leaving.
 */
function chevronX(width: number, height: number, y: number, side: "in" | "out"): number {
  const half = height / 2;
  const reach = CHEVRON_DEPTH * (1 - clamp(Math.abs(y - half) / half, 0, 1));
  return side === "in" ? reach : width - CHEVRON_DEPTH + reach;
}

/**
 * An action, the way Lingua Franca draws one: a triangle standing on its base,
 * with the letter for its kind inside.
 */
function actionTriangle({ x, y }: Point): string {
  const { width, height } = ACTION_SIZE;
  return `${x - width / 2},${y + height / 2} ${x},${y - height / 2} ${x + width / 2},${y + height / 2}`;
}

/**
 * Where a line at height `y` meets the triangle's slope, on the given side.
 *
 * ELK routes to the box around the triangle, whose sides the triangle only
 * touches at the bottom corners; a line stopped at the box would end in the
 * air beside the slope.
 */
function actionEdgeX(center: Point, y: number, side: "left" | "right"): number {
  const { width, height } = ACTION_SIZE;
  const down = clamp((y - (center.y - height / 2)) / height, 0, 1);
  const half = (width / 2) * down;
  return side === "left" ? center.x - half : center.x + half;
}

function distance(a: Point, b: Point): number {
  return Math.hypot(b.x - a.x, b.y - a.y);
}

/**
 * Nudge a polyline's endpoints along their own direction. Positive values pull
 * back (so arrowheads clear port glyphs); negative values push forward (so
 * arrowheads reach a task card's recessed leading vertex instead of its bounds).
 */
/** Below this a segment counts as already on an axis. */
const AXIS_EPSILON = 0.5;

/**
 * Force every segment onto an axis.
 *
 * Ports are snapped onto their container's border and spread apart to clear its
 * title, which moves them off the point ELK routed to and leaves the last hop
 * on a slant. Rather than chase each cause, paths are squared off before they
 * are drawn: a diagram of boxes has no diagonals in it.
 */
function squareOff(points: Point[]): Point[] {
  if (points.length < 2) return points;
  const squared: Point[] = [{ ...points[0] }];
  for (let index = 1; index < points.length; index += 1) {
    const from = squared[squared.length - 1];
    const to = points[index];
    const askew =
      Math.abs(to.x - from.x) > AXIS_EPSILON &&
      Math.abs(to.y - from.y) > AXIS_EPSILON;
    if (askew) {
      if (points.length === 2) {
        // Port to port with nothing in between: leave one border horizontally,
        // cross, and arrive at the other horizontally.
        const middle = (from.x + to.x) / 2;
        squared.push({ x: middle, y: from.y }, { x: middle, y: to.y });
      } else if (index === points.length - 1) {
        // The last hop meets a port on a vertical border, so it has to arrive
        // horizontally.
        squared.push({ x: from.x, y: to.y });
      } else {
        squared.push({ x: to.x, y: from.y });
      }
    }
    squared.push({ ...to });
  }
  return squared;
}

function adjustEnds(points: Point[], start: number, end: number): Point[] {
  const result = points.map((point) => ({ ...point }));
  if (result.length < 2) return result;
  if (start !== 0) {
    const [first, second] = result;
    const length = distance(first, second);
    if (length > Math.abs(start)) {
      first.x += ((second.x - first.x) / length) * start;
      first.y += ((second.y - first.y) / length) * start;
    }
  }
  if (end !== 0) {
    const last = result[result.length - 1];
    const previous = result[result.length - 2];
    const length = distance(last, previous);
    if (length > Math.abs(end)) {
      last.x += ((previous.x - last.x) / length) * end;
      last.y += ((previous.y - last.y) / length) * end;
    }
  }
  return result;
}

/** Orthogonal polyline with softened corners, matching LF connection routing. */
function orthogonalPath(points: Point[], radius = 9): string {
  if (points.length === 0) return "";
  if (points.length < 3) {
    return points
      .map((point, index) => `${index === 0 ? "M" : "L"}${point.x},${point.y}`)
      .join(" ");
  }
  const commands = [`M${points[0].x},${points[0].y}`];
  for (let index = 1; index < points.length - 1; index += 1) {
    const previous = points[index - 1];
    const corner = points[index];
    const next = points[index + 1];
    const inLength = distance(previous, corner);
    const outLength = distance(corner, next);
    const inset = Math.min(radius, inLength / 2, outLength / 2);
    if (inset < 1) {
      commands.push(`L${corner.x},${corner.y}`);
      continue;
    }
    const entry = {
      x: corner.x + ((previous.x - corner.x) / inLength) * inset,
      y: corner.y + ((previous.y - corner.y) / inLength) * inset,
    };
    const exit = {
      x: corner.x + ((next.x - corner.x) / outLength) * inset,
      y: corner.y + ((next.y - corner.y) / outLength) * inset,
    };
    commands.push(`L${entry.x},${entry.y}`);
    commands.push(`Q${corner.x},${corner.y} ${exit.x},${exit.y}`);
  }
  const last = points[points.length - 1];
  commands.push(`L${last.x},${last.y}`);
  return commands.join(" ");
}

/** Resolve ELK's parent-relative geometry into one absolute coordinate space. */
function flattenLayout(
  node: ElkNode,
  originX: number,
  originY: number,
  nodes: Map<string, Box>,
  ports: Map<string, Box>,
  edges: Map<string, Point[]>,
): void {
  const x = originX + (node.x ?? 0);
  const y = originY + (node.y ?? 0);
  nodes.set(node.id, {
    x,
    y,
    width: node.width ?? 0,
    height: node.height ?? 0,
  });
  for (const port of node.ports ?? []) {
    ports.set(port.id, {
      x: x + (port.x ?? 0),
      y: y + (port.y ?? 0),
      width: port.width ?? 0,
      height: port.height ?? 0,
    });
  }
  for (const edge of node.edges ?? []) {
    const section = edge.sections?.[0];
    if (!section) continue;
    const points = [
      section.startPoint,
      ...(section.bendPoints ?? []),
      section.endPoint,
    ].map((point) => ({ x: x + point.x, y: y + point.y }));
    edges.set(edge.id, points);
  }
  for (const child of node.children ?? []) {
    flattenLayout(child, x, y, nodes, ports, edges);
  }
}

type ReactionLabels = { name: string; meta: string };

/** `per tag`, or nothing for an agent that keeps one conversation for the run. */
function lifetimeOf(lifetime: Lifetime | null | undefined): string | null {
  return lifetime ? lifetimeLabel(lifetime) : null;
}

/**
 * Labels are needed before layout (to size the task card) and after it (to draw
 * them), so they are derived once here rather than computed twice.
 */
function reactionLabels(snapshot: DiagramSnapshot): Map<string, ReactionLabels> {
  const agents = new Map(
    snapshot.agents.map((agent) => [
      agent.id,
      agent,
    ]),
  );
  return new Map(
    snapshot.reactions.map((reaction) => {
      const owner = agents.get(reaction.agent);
      // Which model is behind an agent changes how you read what it did, and
      // the program picked it deliberately, so it belongs on the task card.
      const detail = [owner?.backend, owner?.model, reaction.status].filter(Boolean).join(" · ");
      return [
        reaction.id,
        {
          name: taskCopy(reaction, owner, snapshot).title,
          meta: owner ? detail : `Code · ${reaction.status}`,
        },
      ];
    }),
  );
}

function charWidth(char: string, perChar: number): number {
  return perChar * charUnits(char);
}

/** Rough advance width; contracts vary in length and must not overflow. */
function textWidth(text: string, perChar: number): number {
  return Array.from(text).reduce((sum, char) => sum + charWidth(char, perChar), 0);
}

/**
 * One line of what a task asks: its prompt's first sentence, with each
 * `$(port)` read as the port's name. The card's width is set by the name and
 * the model line, never by this; whatever does not fit ends in an ellipsis.
 */
export function summarisePrompt(prompt: string): string {
  const flat = prompt
    .replace(/\$\(([^)]*)\)/g, (_, port: string) => port.split(".").pop() ?? port)
    .replace(/\s+/g, " ")
    .trim();
  const sentence = flat.match(/^(.*?[.!?])(?:\s|$)/)?.[1] ?? flat;
  return sentence.replace(/[.!?:;,]+$/, "");
}

/**
 * Cut to what a width holds at a per-character advance, ending in an ellipsis.
 * A wide (CJK) character counts as wide, so Chinese stays inside too.
 */
export function fitText(text: string, width: number, perChar: number): string {
  if (textWidth(text, perChar) <= width) return text;
  let kept = "";
  let used = perChar; // the ellipsis
  for (const char of Array.from(text)) {
    used += charWidth(char, perChar);
    if (used > width) break;
    kept += char;
  }
  return `${kept.trimEnd()}…`;
}

/**
 * The model behind a task, as a mark on its card: a monochrome glyph for
 * the backends OMAR knows, drawn in a 24-unit box, and an initial for one
 * it does not. Not the vendors' artwork; a shape that reads as theirs.
 */
function BackendMark({ backend }: { backend: string }) {
  const kind = backend.toLowerCase();
  const stroke = { fill: "none", stroke: "currentColor", strokeWidth: 2.2, strokeLinecap: "round" as const, strokeLinejoin: "round" as const };
  if (kind === "codex") {
    // Six arcs about the centre: the interlocking ring.
    return (
      <g {...stroke} strokeWidth={2}>
        {[0, 60, 120, 180, 240, 300].map((angle) => (
          <path key={angle} d="M12 3.2 A8.8 8.8 0 0 1 19.6 7.6 L12 12 Z" transform={`rotate(${angle} 12 12)`} />
        ))}
      </g>
    );
  }
  if (kind === "claude" || kind === "claudecode") {
    // Rays from the centre: the sunburst.
    return (
      <g {...stroke} strokeWidth={2.4}>
        {[0, 45, 90, 135, 180, 225, 270, 315].map((angle, i) => (
          <path key={angle} d={`M12 12 L12 ${i % 2 === 0 ? 2.6 : 4.2}`} transform={`rotate(${angle} 12 12)`} />
        ))}
      </g>
    );
  }
  if (kind === "cursor") {
    // A cube seen from above.
    return (
      <g {...stroke}>
        <path d="M12 2.5 L20.5 7.25 V16.75 L12 21.5 L3.5 16.75 V7.25 Z" />
        <path d="M12 12 L20.5 7.25 M12 12 V21.5 M12 12 L3.5 7.25" />
      </g>
    );
  }
  if (kind === "opencode") {
    return (
      <g {...stroke}>
        <path d="M4 6 L10 12 L4 18" />
        <path d="M12 19 H20" />
      </g>
    );
  }
  if (kind === "pi") {
    return (
      <g {...stroke}>
        <path d="M4 7 H20 M8 7 V19 M15.5 7 V17 Q15.5 19.5 18.5 19" />
      </g>
    );
  }
  if (kind === "antigravity" || kind === "agy") {
    return (
      <g {...stroke}>
        <ellipse cx="12" cy="12" rx="9" ry="4.2" transform="rotate(-30 12 12)" />
        <path d="M12 17 V5 M8.5 8.5 L12 5 L15.5 8.5" />
      </g>
    );
  }
  if (kind === "web") {
    return (
      <g {...stroke} strokeWidth={1.9}>
        <circle cx="12" cy="12" r="9" />
        <ellipse cx="12" cy="12" rx="4" ry="9" />
        <path d="M3 12 H21" />
      </g>
    );
  }
  if (kind === "stub") {
    return (
      <g {...stroke} strokeWidth={2} strokeDasharray="3 2.6">
        <circle cx="12" cy="12" r="8.5" />
      </g>
    );
  }
  return (
    <text x="12" y="17" textAnchor="middle" fill="currentColor" fontSize="14" fontWeight="700">
      {backend.slice(0, 1).toUpperCase()}
    </text>
  );
}

/** Width a task card's text may take: inside its chevron ends and deadline. */
function textRoom(reaction: ReactionView): number {
  return (
    reaction.box.width -
    REACTION_TEXT_X -
    CHEVRON_DEPTH -
    CARD_END_PADDING -
    (reaction.within === null ? 0 : WITHIN_ROOM)
  );
}

function reactionWidth(labels: ReactionLabels, within: number | null): number {
  const widest = Math.max(
    textWidth(labels.name, 8.1),
    textWidth(labels.meta, 6.4) + 22,
  );
  // A deadline is drawn between the text and the point, so the node has to be
  // wider for it rather than the stopwatch sitting on top of the name.
  const deadline = within === null ? 0 : WITHIN_ROOM;
  return clamp(
    Math.ceil(REACTION_TEXT_X + widest + deadline + CHEVRON_DEPTH + CARD_END_PADDING + 10),
    REACTION_SIZE.width + CHEVRON_DEPTH + deadline,
    REACTION_MAX_WIDTH,
  );
}

/**
 * The containers to draw, in declaration order.
 *
 * The runtime states these now. A program from before it says nothing, and is
 * drawn the way it always was: one box named after the program.
 */
function containersOf(snapshot: DiagramSnapshot): ContainerView[] {
  // A snapshot can reach here from more paths than the one that normalises it,
  // so treat a missing list as no instances rather than trusting the type.
  if (!snapshot.instances?.length) {
    return [
      {
        id: `instance::${snapshot.team}`,
        name: snapshot.team,
        team: "",
        parent: null,
        box: { x: 0, y: 0, width: 0, height: 0 },
      },
    ];
  }
  const declared = new Set(snapshot.instances.map((instance) => instance.id));
  const nameOf = new Map(
    snapshot.instances.map((instance) => [instance.id, instance.name]),
  );
  return snapshot.instances.map((instance) => ({
    id: instance.id,
    // Titled by its own name, not its path. The box is already drawn inside
    // its parent, so repeating the parent in the title says nothing — the
    // same reason a port inside a container reads `topic` and not
    // `writer.topic`.
    name: localName(instance.name, nameOf.get(instance.parent) ?? ""),
    team: instance.team,
    // A parent naming a container that is not in the snapshot would leave the
    // child out of the tree entirely, so an unknown one is treated as top
    // level: better a flat drawing than a missing box.
    parent:
      instance.parent && declared.has(instance.parent) ? instance.parent : null,
    box: { x: 0, y: 0, width: 0, height: 0 },
  }));
}

/** Which container a node belongs to, falling back to the lone legacy one. */
function containerId(instance: string, snapshot: DiagramSnapshot): string {
  return instance ? `instance::${instance}` : `instance::${snapshot.team}`;
}

/**
 * A port's name within its container.
 *
 * The container is already labelled `checker`, so drawing `checker.draft`
 * inside it repeats the prefix on every port and pushes the text into the
 * shapes beside it.
 */
/**
 * A sandbox's name short enough for a box's subtitle. OMAR names them
 * `omar-team-<workspace uuid>`; the uuid's first block tells them apart, and
 * the full name is the tooltip, which is what `sbx ls` lists.
 */
function shortSandbox(name: string): string {
  const id = name.startsWith("omar-team-") ? name.slice("omar-team-".length) : name;
  return id.split("-")[0] || id;
}

/**
 * Where one of a task card's edges meets it, for ELK to route to: a trigger
 * arriving or an effect leaving. One per edge, so a task that reads three
 * ports gets three lines that each end on their own, rather than every line
 * converging on one dot. Nothing is drawn there: a task has no ports.
 */
function cardIn(edgeId: string): string {
  return `card-in::${edgeId}`;
}

function cardOut(edgeId: string): string {
  return `card-out::${edgeId}`;
}

function localName(name: string, instance: string): string {
  const prefix = `${instance}.`;
  return instance && name.startsWith(prefix) ? name.slice(prefix.length) : name;
}

type ElkFactory = { new (): { layout(graph: unknown): Promise<unknown> } };

async function runElk(
  ELK: ElkFactory,
  snapshot: DiagramSnapshot,
  containers: ContainerView[],
  aspectRatio: number | null,
  unwrapped: ReadonlySet<string> = new Set(),
): Promise<ElkNode> {
  const labels = reactionLabels(snapshot);
  const wrapping: Record<string, string> =
    aspectRatio === null
      ? {}
      : {
          "elk.aspectRatio": `${aspectRatio}`,
          "elk.layered.wrapping.strategy": "SINGLE_EDGE",
          "elk.layered.wrapping.additionalEdgeSpacing": "26",
        };

  // Port labels are drawn inside the container, so the padding has to leave
  // room for the longest of them or the text runs into the first node.
  const labelRoom = (names: string[]) =>
    names.length === 0
      ? 0
      : Math.ceil(Math.max(...names.map((name) => textWidth(name, 7.5))));

  // ELK expresses an edge's route relative to the deepest node containing both
  // of its ends, whatever node the edge was declared on. Declaring each edge
  // where it belongs keeps that node's origin the one to offset by; declaring
  // them all at the root would draw every inside-a-container edge relative to
  // the canvas instead.
  const home = new Map<string, string>();
  for (const port of snapshot.ports) {
    home.set(port.id, containerId(port.instance, snapshot));
  }
  for (const reaction of snapshot.reactions) {
    home.set(reaction.id, containerId(reaction.instance, snapshot));
  }
  for (const timer of snapshot.timers) {
    home.set(timer.id, containerId(timer.instance, snapshot));
  }
  // Containers nest, so an edge belongs to the deepest container holding both
  // of its ends — the same node ELK expresses its route relative to. With one
  // level "both ends in the same container" said the same thing; with two it
  // would push an edge from a nested port up to the canvas.
  const parentOf = new Map(
    containers.map((container) => [container.id, container.parent]),
  );
  const chainOf = (container: string | undefined): string[] => {
    const chain: string[] = [];
    let current = container;
    while (current) {
      chain.unshift(current);
      current = parentOf.get(current) ?? undefined;
    }
    return chain;
  };
  const commonAncestor = (a?: string, b?: string): string | null => {
    const from = chainOf(a);
    const to = chainOf(b);
    let deepest: string | null = null;
    for (let index = 0; index < Math.min(from.length, to.length); index += 1) {
      if (from[index] !== to[index]) break;
      deepest = from[index];
    }
    return deepest;
  };
  const reactionIds = new Set(snapshot.reactions.map((reaction) => reaction.id));
  const edgesFor = (container: string | null) =>
    snapshot.edges
      .filter(
        (edge) =>
          commonAncestor(home.get(edge.source), home.get(edge.target)) ===
          container,
      )
      .map((edge) => ({
        id: edge.id,
        // An edge at a task card ends on that card's own port for it.
        sources: [reactionIds.has(edge.source) ? cardOut(edge.id) : edge.source],
        targets: [reactionIds.has(edge.target) ? cardIn(edge.id) : edge.target],
      }));

  // A container's children are its own nodes plus the containers it holds.
  // Hoisted rather than inlined so it can recurse.
  function childrenOf(parent: string | null): ElkNode[] {
    return containers
      .filter((container) => container.parent === parent)
      .map(containerNode);
  }

  const elk = new ELK();
  return (await elk.layout({
    id: "root",
    layoutOptions: {
      "elk.algorithm": "layered",
      "elk.direction": "RIGHT",
      "elk.hierarchyHandling": "INCLUDE_CHILDREN",
      "elk.edgeRouting": "ORTHOGONAL",
      "elk.padding": "[top=0,left=0,bottom=0,right=0]",
      // Between containers, so a cross-instance edge has somewhere to run.
      "elk.spacing.nodeNode": "56",
      "elk.layered.spacing.nodeNodeBetweenLayers": "64",
    },
    children: childrenOf(null),
    // Only what crosses a container boundary belongs to the canvas.
    edges: edgesFor(null),
  })) as ElkNode;

  function containerNode(container: ContainerView): ElkNode {
      const mine = (instance: string) =>
        containerId(instance, snapshot) === container.id;
      const ports = snapshot.ports.filter(
        (port) => mine(port.instance) && port.kind !== "action",
      );
      const actions = snapshot.ports.filter(
        (port) => mine(port.instance) && port.kind === "action",
      );
      const reactions = snapshot.reactions.filter((reaction) =>
        mine(reaction.instance),
      );
      const timers = snapshot.timers.filter((timer) => mine(timer.instance));
      const room = (kind: string) =>
        labelRoom(
          ports
            .filter((port) => port.kind === kind)
            .map((port) => localName(port.name, port.instance)),
        );

      return {
        id: container.id,
        layoutOptions: {
          "elk.algorithm": "layered",
          "elk.direction": "RIGHT",
          "elk.portConstraints": "FIXED_SIDE",
          "elk.spacing.portPort": `${PORT_GAP}`,
          "elk.padding": `[top=${TEAM_PADDING.top + TITLE_BAND},left=${
            TEAM_PADDING.left + room("input")
          },bottom=${TEAM_PADDING.bottom + (timers.length > 0 ? CLOCK_CAPTIONS : 0)},right=${
            TEAM_PADDING.right + room("output")
          }]`,
          // In-layer (vertical) spacing only. Kept generous because an action's
          // name is drawn under its rhombus, outside the node box ELK sees.
          "elk.spacing.nodeNode": "48",
          "elk.layered.spacing.nodeNodeBetweenLayers": "44",
          "elk.spacing.edgeNode": "22",
          "elk.layered.spacing.edgeNodeBetweenLayers": "22",
          "elk.layered.nodePlacement.strategy": "NETWORK_SIMPLEX",
          ...(unwrapped.has(container.id) ? {} : wrapping),
        },
        ports: ports.map((port) => ({
          id: port.id,
          width: PORT_SIZE.width,
          height: PORT_SIZE.height,
          layoutOptions: {
            "elk.port.side": port.kind === "input" ? "WEST" : "EAST",
          },
        })),
        children: [
          ...timers.map((timer) => ({
            id: timer.id,
            width: CLOCK_SIZE.width,
            height: CLOCK_SIZE.height,
          })),
          ...actions.map((port) => ({
            id: port.id,
            width: ACTION_SIZE.width,
            height: ACTION_SIZE.height,
          })),
          ...reactions.map((reaction) => {
            const width = reactionWidth(
              labels.get(reaction.id) ?? { name: reaction.name, meta: "" },
              reaction.within,
            );
            const ins = snapshot.edges.filter((edge) => edge.target === reaction.id);
            const outs = snapshot.edges.filter((edge) => edge.source === reaction.id);
            const port = (id: string, side: string) => ({
              id,
              width: PORT_SIZE.width,
              height: PORT_SIZE.height,
              layoutOptions: { "elk.port.side": side },
            });
            return {
              id: reaction.id,
              width,
              height: REACTION_SIZE.height,
              layoutOptions: {
                // ELK orders each side's ports to keep lines from crossing.
                "elk.portConstraints": "FIXED_SIDE",
                "elk.spacing.portPort": `${CARD_PORT_GAP}`,
                // A task with many edges grows taller rather than stacking
                // them past the card's edge.
                "elk.nodeSize.constraints": "[PORTS, MINIMUM_SIZE]",
                "elk.nodeSize.minimum": `(${width},${REACTION_SIZE.height})`,
              },
              ports: [
                ...ins.map((edge) => port(cardIn(edge.id), "WEST")),
                ...outs.map((edge) => port(cardOut(edge.id), "EAST")),
              ],
            };
          }),
          ...childrenOf(container.id),
        ],
        edges: edgesFor(container.id),
      };
  }
}

function buildLayout(
  snapshot: DiagramSnapshot,
  declared: ContainerView[],
  result: ElkNode,
): Layout {
  const boundaryPorts = snapshot.ports.filter((port) => port.kind !== "action");
  const actionPorts = snapshot.ports.filter((port) => port.kind === "action");

  const nodeBoxes = new Map<string, Box>();
  const portBoxes = new Map<string, Box>();
  const edgePoints = new Map<string, Point[]>();
  flattenLayout(result, 0, 0, nodeBoxes, portBoxes, edgePoints);

  const containers: ContainerView[] = declared.map((container) => ({
    ...container,
    box: nodeBoxes.get(container.id) ?? { x: 0, y: 0, width: 0, height: 0 },
  }));
  const boxOf = new Map(containers.map((container) => [container.id, container.box]));

  // ELK places boundary ports near the border; snap them exactly onto their own
  // container's border so the triangles read as anchored to it, the way LF
  // draws them.
  const portCenters = new Map<string, Point>();
  const ports: PortView[] = boundaryPorts.map((port) => {
    const owner = boxOf.get(containerId(port.instance, snapshot)) ?? {
      x: 0,
      y: 0,
      width: 0,
      height: 0,
    };
    // Only the x is snapped, onto the container's border. Moving the y would
    // take the port off the point ELK routed to and leave the last hop of
    // every edge on a staircase.
    const box = portBoxes.get(port.id);
    const center = {
      x: port.kind === "input" ? owner.x : owner.x + owner.width,
      y: (box?.y ?? owner.y) + (box?.height ?? PORT_SIZE.height) / 2,
    };
    portCenters.set(port.id, center);
    return {
      id: port.id,
      name: localName(port.name, port.instance),
      kind: port.kind === "input" ? "input" : "output",
      center,
    };
  });

  const actions: ActionView[] = actionPorts.map((port) => {
    const box = nodeBoxes.get(port.id);
    return {
      id: port.id,
      name: localName(port.name, port.instance),
      hasValue: port.value !== null,
      center: {
        x: (box?.x ?? 0) + (box?.width ?? ACTION_SIZE.width) / 2,
        y: (box?.y ?? 0) + (box?.height ?? ACTION_SIZE.height) / 2,
      },
    };
  });
  const actionCenters = new Map(actions.map((action) => [action.id, action.center]));

  // The hand's position is derived from the run's own clock rather than from
  // wall time: logical time only moves when the runtime says so, and a hand
  // sweeping smoothly while the run is blocked on an agent would be a lie.
  const now = snapshot.current_tag?.timestamp ?? 0;
  const timers: TimerView[] = snapshot.timers.map((timer) => {
    const box = nodeBoxes.get(timer.id);
    const fired = timer.last_tag?.timestamp ?? null;
    const since = fired === null ? Math.max(0, now - timer.offset) : now - fired;
    return {
      id: timer.id,
      name: localName(timer.name, timer.instance),
      offset: timer.offset,
      period: timer.period,
      // A one-shot has no period to be part-way through: it is either waiting
      // or spent, so the hand sits at the top rather than creeping round.
      phase: timer.period > 0 ? (since % timer.period) / timer.period : 0,
      firing: fired !== null && fired === now,
      firedKey: timer.last_tag ? `${timer.last_tag.timestamp}:${timer.last_tag.microstep}` : "",
      next:
        fired === null ? timer.offset : timer.period > 0 ? fired + timer.period : null,
      center: {
        x: (box?.x ?? 0) + (box?.width ?? CLOCK_SIZE.width) / 2,
        y: (box?.y ?? 0) + (box?.height ?? CLOCK_SIZE.height) / 2,
      },
    };
  });

  // An edge at a task card ends on the chevron's outline: y where ELK routed
  // the line to, x on the notch (trigger) or the point (effect) at that y.
  const cardCenters = new Map<string, Point>();
  for (const edge of snapshot.edges) {
    for (const [id, reaction, side] of [
      [cardIn(edge.id), edge.target, "in"],
      [cardOut(edge.id), edge.source, "out"],
    ] as const) {
      const port = portBoxes.get(id);
      const card = nodeBoxes.get(reaction);
      if (!port || !card) continue;
      const y = port.y + port.height / 2;
      cardCenters.set(id, {
        x: card.x + chevronX(card.width, card.height, y - card.y, side),
        y,
      });
    }
  }

  const labels = reactionLabels(snapshot);
  const web = webAgents(snapshot);
  // Numbered within each team instance, in declaration order: the card says
  // "01" for an instance's first task however many other instances precede it.
  const localOrders = new Map<string, number>();
  const perInstance = new Map<string, number>();
  for (const reaction of [...snapshot.reactions].sort((a, b) => a.order - b.order)) {
    const seen = perInstance.get(reaction.instance) ?? 0;
    localOrders.set(reaction.id, seen);
    perInstance.set(reaction.instance, seen + 1);
  }
  const reactions: ReactionView[] = snapshot.reactions.map((reaction) => {
    const label = labels.get(reaction.id) ?? { name: reaction.name, meta: "" };
    return {
      id: reaction.id,
      order: reaction.order,
      localOrder: localOrders.get(reaction.id) ?? reaction.order,
      name: label.name,
      meta: label.meta,
      contract: reaction.contract,
      summary: taskCopy(reaction, snapshot.agents.find((agent) => agent.id === reaction.agent), snapshot).description,
      backend: snapshot.agents.find((agent) => agent.id === reaction.agent)?.backend ?? "Code",
      lifetime: lifetimeOf(snapshot.agents.find((agent) => agent.id === reaction.agent)?.lifetime),
      status: reaction.status,
      box: nodeBoxes.get(reaction.id) ?? { x: 0, y: 0, ...REACTION_SIZE },
      agent: componentName(reaction.agent),
      within: reaction.within,
      web: web.has(reaction.agent),
    };
  });

  // Anything the diagram draws can be an edge endpoint. Ports are points on the
  // container boundary; everything else is a laid-out box.
  const anchorBox = (id: string): Box | null => {
    const port = portCenters.get(id);
    if (port) return { x: port.x, y: port.y, width: 0, height: 0 };
    return nodeBoxes.get(id) ?? null;
  };

  /**
   * Route an edge whose target sits left of its source.
   *
   * Flow reads left to right, so a feedback edge should still leave the right
   * of its source and arrive at the left of its target, wrapping under the row
   * rather than doubling back through it with a leftward arrowhead.
   */
  const wrapRoute = (
    from: Box,
    to: Box,
    lane: number,
    start: Point = { x: from.x + from.width, y: from.y + from.height / 2 },
    end: Point = { x: to.x, y: to.y + to.height / 2 },
  ): Point[] => {
    const exit = start.x + WRAP_STUB;
    const entry = end.x - WRAP_STUB;
    return [
      start,
      { x: exit, y: start.y },
      { x: exit, y: lane },
      { x: entry, y: lane },
      { x: entry, y: end.y },
      end,
    ];
  };

  // Which container each endpoint belongs to, so a feedback edge can be routed
  // in the space it actually loops through. An edge between two nodes of one
  // instance wraps under that instance; one that crosses instances wraps under
  // everything between them.
  const home = new Map<string, string>();
  for (const port of snapshot.ports) {
    home.set(port.id, containerId(port.instance, snapshot));
  }
  for (const reaction of snapshot.reactions) {
    home.set(reaction.id, containerId(reaction.instance, snapshot));
  }
  const ownerOf = (source: string, target: string): string | null => {
    const from = home.get(source);
    return from && from === home.get(target) ? from : null;
  };

  // Node boxes grouped by owner. Container boxes are deliberately absent: a
  // lane inside a container that had to clear the container itself would be
  // pushed straight out through its own floor.
  const boxesInside = new Map<string, Box[]>();
  for (const [id, owner] of home) {
    const box = nodeBoxes.get(id);
    if (!box) continue;
    const group = boxesInside.get(owner);
    if (group) group.push(box);
    else boxesInside.set(owner, [box]);
  }

  /**
   * A return lane has to clear everything it passes beneath, not just the two
   * ends it joins. Both ends are usually ports, which have no height, so a lane
   * placed from those alone runs straight through whatever box sits between
   * them.
   *
   * `over` is what the lane must clear. For an edge that loops inside one
   * instance that is the instance's own nodes — clearing every box in the
   * diagram that happened to share an x-range would drop the lane below
   * unrelated instances and drag its container down with it.
   */
  const laneBelow = (
    left: number,
    right: number,
    floor: number,
    over: Iterable<Box>,
  ): number => {
    let lowest = floor;
    for (const box of over) {
      const overlaps = box.x < right && box.x + box.width > left;
      if (overlaps) lowest = Math.max(lowest, box.y + box.height);
    }
    return lowest;
  };

  // Lanes are staggered per owner rather than globally: an instance's third
  // feedback edge should clear that instance's other two, not every wrapped
  // edge drawn anywhere before it.
  const wrapped = new Map<string | null, number>();
  const deepestLane = new Map<string, number>();
  const edges: EdgeView[] = snapshot.edges.flatMap((edge) => {
    const points = edgePoints.get(edge.id);
    if (!points || points.length < 2) return [];
    let routed = points.map((point) => ({ ...point }));
    // Either end may be a container's port or a task card's outline; both
    // are points the line has to reach exactly.
    const sourcePort = portCenters.get(edge.source) ?? cardCenters.get(cardOut(edge.id));
    const targetPort = portCenters.get(edge.target) ?? cardCenters.get(cardIn(edge.id));
    if (sourcePort) routed[0] = { ...sourcePort };
    if (targetPort) routed[routed.length - 1] = { ...targetPort };

    const from = anchorBox(edge.source);
    const to = anchorBox(edge.target);
    // Two kinds of edge have their target left of their source. One ELK had
    // to reverse to break a cycle, and draws backwards: out of the source's
    // left, into the target's right. The other joins one wrapped row to the
    // next, and ELK already draws it forwards: out of the right, down the gap
    // between the rows, in from the left. Only the first needs the lane; the
    // second would be dragged under the whole team by it.
    const first = routed[0];
    const last = routed[routed.length - 1];
    // A task card's edges meet its chevron, up to its depth inside the box.
    const outSlack = cardCenters.has(cardOut(edge.id)) ? CHEVRON_DEPTH : 0;
    const inSlack = cardCenters.has(cardIn(edge.id)) ? CHEVRON_DEPTH : 0;
    const backwards =
      from &&
      to &&
      (first.x < from.x + from.width - outSlack - AXIS_EPSILON ||
        last.x > to.x + inSlack + AXIS_EPSILON);
    if (from && to && to.x + to.width <= from.x + from.width && backwards) {
      // Stagger lanes so several feedback edges do not sit on top of each other.
      const span = {
        left: to.x - WRAP_STUB,
        right: from.x + from.width + WRAP_STUB,
      };
      const owner = ownerOf(edge.source, edge.target);
      const over = owner ? (boxesInside.get(owner) ?? []) : nodeBoxes.values();
      const lane =
        laneBelow(
          span.left,
          span.right,
          Math.max(from.y + from.height, to.y + to.height),
          over,
        ) +
        WRAP_LANE_GAP +
        (wrapped.get(owner) ?? 0) * WRAP_LANE_STEP;
      wrapped.set(owner, (wrapped.get(owner) ?? 0) + 1);
      if (owner) {
        deepestLane.set(owner, Math.max(deepestLane.get(owner) ?? lane, lane));
      }
      routed = wrapRoute(from, to, lane, sourcePort, targetPort);
    }

    // Stop short of a port's triangle; a task card's outline is met exactly.
    const start = portCenters.has(edge.source) ? 8 : 0;
    const end = portCenters.has(edge.target) ? 9 : 0;
    const fromAction = actionCenters.get(edge.source);
    const toAction = actionCenters.get(edge.target);
    if (fromAction) {
      routed[0] = { ...routed[0], x: actionEdgeX(fromAction, routed[0].y, "right") };
    }
    if (toAction) {
      const last = routed[routed.length - 1];
      routed[routed.length - 1] = { ...last, x: actionEdgeX(toAction, last.y, "left") };
    }
    const drawn = adjustEnds(squareOff(routed), start, end);
    // A delay is a fact about the connection, so it is written on it. Only for
    // connections: a trigger or an effect is a reaction's own wiring and has
    // no delay to state.
    //
    // A plain connection costs nothing and so says nothing. `after 0` costs a
    // microstep -- a step in order rather than in time -- which no duration can
    // spell, so it is named instead of measured.
    const text =
      edge.kind !== "connection" || edge.delay === null
        ? null
        : edge.delay === 0
          ? "\u03bcstep"
          : formatDuration(edge.delay);
    const split = text ? breakForLabel(drawn, textWidth(text, 6.7) + 8) : null;
    return [
      {
        id: edge.id,
        kind: edge.kind,
        path: orthogonalPath(split ? split.before : drawn),
        tail: split ? orthogonalPath(split.after) : null,
        delay:
          text && split
            ? { text, at: split.at, horizontal: split.horizontal }
            : null,
      },
    ];
  });

  // ELK does not know about the lanes, so grow a container that has one running
  // beneath its own nodes rather than letting the edge escape its box. Only
  // that container: a lane belongs to the instance whose nodes it loops under,
  // and stretching every container that merely started above it was what left
  // 35 instances drawn on top of one another.
  const enclosing = containers.map((container) => {
    const lane = deepestLane.get(container.id);
    if (lane === undefined) return container;
    const overflow =
      lane + WRAP_LANE_GAP - (container.box.y + container.box.height);
    return overflow > 0
      ? {
          ...container,
          box: { ...container.box, height: container.box.height + overflow },
        }
      : container;
  });

  return {
    containers: enclosing,
    status: snapshot.status,
    ports,
    actions,
    timers,
    reactions,
    edges,
    width: Math.max(...enclosing.map((c) => c.box.x + c.box.width), 0),
    height: Math.max(...enclosing.map((c) => c.box.y + c.box.height), 0),
  };
}

/**
 * Identifies the shape of a topology, ignoring anything that changes during a
 * run — statuses, values, tags. Two snapshots of the same team mid-run share a
 * key; a different program does not.
 */
function structureKey(snapshot: DiagramSnapshot): string {
  return [
    snapshot.team,
    // Containers change the shape as much as nodes do, so a re-instantiation
    // must reclaim the fit rather than keep a view fitted to the old boxes.
    (snapshot.instances ?? []).map((instance) => instance.id).join(","),
    snapshot.ports.map((port) => port.id).join(","),
    snapshot.reactions.map((reaction) => reaction.id).join(","),
    snapshot.edges.map((edge) => edge.id).join(","),
  ].join("|");
}

type Size = { width: number; height: number };

function fitScale(layout: Layout, size: Size): number {
  return clamp(
    Math.min(
      size.width / (layout.width + CANVAS_MARGIN * 2),
      size.height / (layout.height + CANVAS_MARGIN * 2),
    ),
    MIN_SCALE,
    FIT_SCALE_CEILING,
  );
}

/**
 * A single left-to-right row reads best, so it is the default. But a long chain
 * squeezed into a narrow panel becomes illegible, and ELK can wrap the chain
 * into stacked rows instead. Lay the team out both ways and keep whichever
 * actually renders larger in the panel we have, biased towards the single row.
 */
const WRAP_CANDIDATES = [3.0, 2.2, 1.6];
// Tried only when none of those made a cut worth keeping: a chain of four
// of the redesign's cards is tall enough that the looser ratios make no cut
// at all and 1.6 cuts in front of the output port, while this wraps it
// cleanly. Graphs that already wrap never pay for the extra run.
const WRAP_FALLBACK = 1.2;
const WRAP_GAIN = 1.08;

/**
 * Where everything sits, which is the expensive half of drawing.
 *
 * Kept apart from the drawing itself so it can be reused: ELK runs up to four
 * times to pick a wrapping, and a snapshot whose shape has not changed deserves
 * none of them.
 */
type Geometry = {
  declared: ContainerView[];
  elk: ElkNode;
};

async function computeGeometry(
  snapshot: DiagramSnapshot,
  size: Size,
): Promise<Geometry> {
  const { default: ELK } = await import("elkjs/lib/elk.bundled.js");
  const factory = ELK as unknown as ElkFactory;

  const declared = containersOf(snapshot);
  const plain = await runElk(factory, snapshot, declared, null);
  const nodeCount = snapshot.reactions.length + snapshot.ports.length;
  if (size.width === 0 || size.height === 0 || nodeCount < 4) {
    return { declared, elk: plain };
  }

  let best = plain;
  let bestScale = fitScale(buildLayout(snapshot, declared, plain), size) * WRAP_GAIN;
  const attempt = async (aspectRatio: number) => {
    let candidate: ElkNode;
    let scale: number;
    try {
      candidate = await runElk(factory, snapshot, declared, aspectRatio);
      const stranded = strandedPorts(candidate);
      if (stranded.size > 0) {
        candidate = await runElk(
          factory,
          snapshot,
          declared,
          aspectRatio,
          stranded,
        );
      }
      scale = fitScale(buildLayout(snapshot, declared, candidate), size);
    } catch {
      // Wrapping is an optimisation, and ELK throws on some graphs — cyclic
      // ones especially. Losing a candidate is fine; losing the diagram is not.
      return;
    }
    if (scale > bestScale) {
      best = candidate;
      bestScale = scale;
    }
  };
  for (const aspectRatio of WRAP_CANDIDATES) {
    await attempt(aspectRatio);
  }
  if (best === plain) {
    await attempt(WRAP_FALLBACK);
  }
  return { declared, elk: best };
}

/**
 * Containers whose wrap left one of their own ports in a row by itself.
 *
 * ELK wraps a container by cutting its layering into rows, and its ports are
 * layered like anything else: inputs first, outputs last. A cut right before
 * the outputs puts them in a row of their own, and the edge into one leaves
 * its reaction, drops a row, runs back across the box and comes forward
 * again to a port that is drawn on the border anyway. That row buys nothing,
 * so such a container is laid out unwrapped instead. The tell is an edge
 * between a container and its own port with a leftward run in it: with the
 * ports on the outer layers nothing else can send one backwards.
 */
function strandedPorts(node: ElkNode, into = new Set<string>()): Set<string> {
  const own = new Set((node.ports ?? []).map((port) => port.id));
  const backwards = (section: ElkSection) =>
    [section.startPoint, ...(section.bendPoints ?? []), section.endPoint].some(
      (point, index, points) =>
        index > 0 && point.x < points[index - 1].x - AXIS_EPSILON,
    );
  for (const edge of node.edges ?? []) {
    const touchesOwn = [...(edge.sources ?? []), ...(edge.targets ?? [])].some(
      (end) => own.has(end),
    );
    if (touchesOwn && (edge.sections ?? []).some(backwards)) {
      into.add(node.id);
      break;
    }
  }
  for (const child of node.children ?? []) strandedPorts(child, into);
  return into;
}

/**
 * Everything the geometry depends on, and nothing that moves while a run does.
 *
 * A snapshot arrives on every event of a live run and on every keystroke once
 * the editor feeds the diagram, but almost all of those carry the same drawing
 * with different numbers in it. Laying that out again is pure waste, and enough
 * of it to matter: this is what tells the two cases apart.
 *
 * Built by removing what is live rather than by listing what is structural, so
 * a field added to the protocol counts until someone says otherwise.
 */
function layoutKey(snapshot: DiagramSnapshot): string {
  return JSON.stringify({
    team: snapshot.team,
    // Where an instance runs is paint, not shape: its sandbox starting must
    // not lay the diagram out again.
    instances: (snapshot.instances ?? []).map((instance) => ({ ...instance, sandbox: undefined })),
    agents: snapshot.agents,
    timers: snapshot.timers ?? [],
    edges: snapshot.edges,
    // Blanked rather than dropped, so a field added to either later counts
    // towards the shape until someone decides it is live too.
    ports: snapshot.ports.map((port) => ({ ...port, value: null, last_tag: null })),
    reactions: snapshot.reactions.map((reaction) => ({
      ...reaction,
      status: "",
      invocation_id: null,
    })),
  });
}

/**
 * The runtime's name for a node, which is what the operator and the OMAR agent both
 * call it. Diagram ids carry a kind prefix that means nothing outside the
 * protocol, so `port::n1.out` selects as `n1.out`.
 */
export function componentName(id: string): string {
  const separator = id.indexOf("::");
  return separator === -1 ? id : id.slice(separator + 2);
}

/** `in 1 m 30 s` until the firing, then `due` until the run gets to it. */
function countdownLabel(remaining: number): string {
  const left = formatCountdown(remaining);
  return left === "due" ? left : `in ${left}`;
}

export function DiagramCanvas({
  snapshot,
  selection = [],
  onToggleComponent,
  onInspectComponent,
  onOpenTerminal,
  onOpenPanel,
  blocked,
  agentKey = (agent) => agent,
  highlight,
  focus,
}: {
  snapshot: DiagramSnapshot;
  selection?: string[];
  onToggleComponent?: (component: string) => void;
  onInspectComponent?: (component: string) => void;
  /** Given only while agents are actually running and can be attached to. */
  onOpenTerminal?: (agent: string) => void;
  /** A web agent has no pane, so its double-click opens its panel instead. */
  onOpenPanel?: (agent: string) => void;
  /** Agents waiting on a terminal prompt, keyed by `agentKey`: what it asks. */
  blocked?: ReadonlyMap<string, string>;
  /** How `blocked` spells a reaction's agent. */
  agentKey?: (agent: string) => string;
  /**
   * Ids the timeline is pointing at: what carries a value and what fires at
   * the tag being shown. Separate from selection, which is what the operator
   * has picked out to talk about.
   */
  highlight?: ReadonlySet<string>;
  /**
   * Ids a formal property is about: its ports, reactions and timers, and the
   * teams they sit in. Everything else, connections included, is dimmed.
   */
  focus?: ReadonlySet<string>;
}) {
  const t = useT();
  const hostRef = useRef<HTMLDivElement | null>(null);
  // Read from the snapshot, not the layout: a sandbox starting repaints the
  // box without laying it out again.
  const sandboxOf = new Map(
    (snapshot.instances ?? []).flatMap((instance) =>
      instance.sandbox ? [[instance.id, instance.sandbox] as const] : [],
    ),
  );
  const edgeEnds = useMemo(
    () => new Map(snapshot.edges.map((edge) => [edge.id, edge] as const)),
    [snapshot.edges],
  );
  /** The class that dims what a property is not about, if one is focused. */
  const focusClass = (id: string) => (focus ? (focus.has(id) ? " in-focus" : " off-focus") : "");
  const edgeFocusClass = (id: string) => {
    if (!focus) return "";
    const edge = edgeEnds.get(id);
    return edge && focus.has(edge.source) && focus.has(edge.target) ? " in-focus" : " off-focus";
  };
  const [layout, setLayout] = useState<Layout | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [size, setSize] = useState<Size>({ width: 0, height: 0 });
  const sized = size.width > 0 && size.height > 0;
  const [userView, setUserView] = useState<Viewport | null>(null);
  const dragRef = useRef<{ x: number; y: number; view: Viewport } | null>(null);
  // The glide reads the live view without re-creating itself on every frame.
  const viewRef = useRef<Viewport | null>(null);
  const glideRef = useRef(0);
  // A click that panned the canvas is not a click on what sits under it.
  const draggedRef = useRef(false);
  // Touch: every finger on the canvas, and the two-finger pinch in progress.
  const pointersRef = useRef(new Map<number, Point>());
  const pinchRef = useRef<{ distance: number; mid: Point; view: Viewport } | null>(null);
  const inspectTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const cancelInspection = () => {
    if (inspectTimerRef.current !== null) clearTimeout(inspectTimerRef.current);
  };
  useEffect(() => () => { if (inspectTimerRef.current !== null) clearTimeout(inspectTimerRef.current); }, [snapshot.team]);
  const selected = useMemo(() => new Set(selection), [selection]);

  // A countdown is the one reading on the canvas that moves between tags,
  // which is exactly when nothing else does: the hand steps with logical time,
  // but a timer fires on the physical clock, and that is what an operator
  // waiting for it wants to see. The run's clock is wall time since the
  // origin the runtime announced (see `runClockAt`). Only a live run has a
  // clock to read.
  const counting =
    snapshot.status === "running" &&
    snapshot.timers.some((timer) => timer.last_tag === null || timer.period > 0);
  const tag = snapshot.current_tag;
  // When this client first saw the current tag: the fallback origin for a
  // runtime that has not announced its clock. Keyed on the tag alone, so the
  // events published within it do not restart the reading.
  const tagKey = `${tag?.timestamp ?? ""}|${tag?.microstep ?? ""}`;
  const [seen, setSeen] = useState(() => ({ tagKey, at: Date.now() }));
  const [wall, setWall] = useState(() => Date.now());
  useEffect(() => {
    if (!counting) return;
    const tick = setInterval(() => setWall(Date.now()), 250);
    return () => clearInterval(tick);
  }, [counting]);
  const firstSeen = seen.tagKey === tagKey ? seen.at : wall;
  if (seen.tagKey !== tagKey) setSeen({ tagKey, at: wall });
  /** The run's physical clock as this render sees it, in nanoseconds. */
  const runClock = runClockAt(snapshot, wall, firstSeen);

  // Reads the drag flag when the click happens, never during render.
  function handleNodeClick(component: string) {
    if (draggedRef.current) return;
    onToggleComponent?.(component);
    cancelInspection();
    // Let double-click retain its terminal/panel action before opening details.
    inspectTimerRef.current = setTimeout(() => onInspectComponent?.(component), 250);
  }

  /** Props that make a node selectable, or just its class when selection is off. */
  function selectable(id: string, base: string) {
    // Dimming is a property of the drawing, not of selection, so it applies
    // whether or not anything is selectable.
    const lit = highlight ? (highlight.has(id) ? " at-tag" : " off-tag") : focusClass(id);
    if (!onToggleComponent) return { className: `${base}${lit}` };
    const component = componentName(id);
    return {
      className: `${base}${lit}${selected.has(component) ? " selected" : ""}`,
      role: "button",
      tabIndex: 0,
      "aria-label": t("diagram.inspect", { name: component }),
      "aria-pressed": selected.has(component),
      onClick: () => handleNodeClick(component),
      onKeyDown: (event: { key: string; preventDefault: () => void }) => {
        if (event.key === "Enter" || event.key === " ") { event.preventDefault(); onToggleComponent?.(component); onInspectComponent?.(component); }
      },
      // The canvas resets the view on double click; a node has its own meaning.
      onDoubleClick: (event: { stopPropagation: () => void }) => {
        event.stopPropagation(); cancelInspection();
      },
    };
  }

  // Layout depends on the panel size, but only coarsely: bucket it so ordinary
  // resizing repaints without re-running ELK on every animation frame.
  const sizeRef = useRef(size);
  // A run republishes the whole snapshot on every event. Refitting each time
  // would yank the view out from under anyone who has zoomed in, so the fit is
  // only reclaimed when the topology itself changes.
  const structureRef = useRef<string | null>(null);
  // ELK's answer for the shape currently drawn, and the shape it answers for.
  // Distinct from `structureRef`, which is coarser on purpose: it asks whether
  // the view should be refitted, and a rename is not worth yanking the view for
  // even though it does move the boxes.
  const geometryRef = useRef<{ key: string; geometry: Geometry } | null>(null);
  const sizeBucket =
    size.width && size.height
      ? `${Math.round(size.width / 80)}x${Math.round(size.height / 80)}`
      : "";
  const shape = `${layoutKey(snapshot)}|${sizeBucket}`;

  useEffect(() => {
    let cancelled = false;

    // Same shape as what is already drawn: the values moved and nothing else,
    // so redraw from the geometry in hand rather than asking ELK for it again.
    // A layout worked out before the host had a size could not wrap, since
    // wrapping fits the panel; it is keyed as such so the first measurement
    // asks ELK again rather than keeping a single row for good.
    const key = sized ? shape : `${shape}|unsized`;
    const drawn = geometryRef.current;
    if (drawn?.key === key) {
      try {
        setLayout(buildLayout(snapshot, drawn.geometry.declared, drawn.geometry.elk));
        setError(null);
      } catch (cause: unknown) {
        setError(cause instanceof Error ? cause.message : String(cause));
      }
      return;
    }

    computeGeometry(snapshot, sizeRef.current)
      .then((geometry) => {
        if (cancelled) return;
        geometryRef.current = { key, geometry };
        setLayout(buildLayout(snapshot, geometry.declared, geometry.elk));
        const structure = structureKey(snapshot);
        if (structureRef.current !== structure) {
          structureRef.current = structure;
          setUserView(null);
        }
        setError(null);
      })
      .catch((cause: unknown) => {
        if (cancelled) return;
        setError(cause instanceof Error ? cause.message : String(cause));
      });
    return () => {
      cancelled = true;
    };
  }, [snapshot, shape, sized]);

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    const observer = new ResizeObserver((entries) => {
      const rect = entries[0]?.contentRect;
      if (!rect) return;
      const next = { width: rect.width, height: rect.height };
      sizeRef.current = next;
      setSize(next);
    });
    observer.observe(host);
    return () => observer.disconnect();
  }, []);

  const fitted = useMemo<Viewport | null>(() => {
    if (!layout || size.width === 0 || size.height === 0) return null;
    const scale = fitScale(layout, size);
    return {
      scale,
      x: (size.width - layout.width * scale) / 2,
      y: (size.height - layout.height * scale) / 2,
    };
  }, [layout, size]);

  const view = userView ?? fitted;

  /**
   * Ease the viewport to `target` instead of jumping.
   *
   * Fitting is a change of what you are looking at, and a cut gives no sense of
   * where the diagram went. Panning and zooming stay immediate: they are
   * already continuous, and easing them would just feel like lag.
   */
  const glideTo = useCallback(
    (target: Viewport) => {
      const from = viewRef.current;
      if (!from) {
        setUserView(target);
        return;
      }
      cancelAnimationFrame(glideRef.current);
      const started = performance.now();
      const step = (now: number) => {
        const progress = Math.min((now - started) / GLIDE_MS, 1);
        // Ease out: quick to start, settling at the end.
        const eased = 1 - (1 - progress) ** 3;
        setUserView({
          scale: from.scale + (target.scale - from.scale) * eased,
          x: from.x + (target.x - from.x) * eased,
          y: from.y + (target.y - from.y) * eased,
        });
        if (progress < 1) {
          glideRef.current = requestAnimationFrame(step);
        } else {
          // Back to following the fit, so a later layout change refits rather
          // than holding the view this glide happened to end on.
          setUserView(null);
        }
      };
      glideRef.current = requestAnimationFrame(step);
    },
    [],
  );

  // The glide interpolates from wherever the view is now, which it cannot read
  // during render.
  useEffect(() => {
    viewRef.current = view;
  }, [view]);

  useEffect(() => () => cancelAnimationFrame(glideRef.current), []);

  const fit = useCallback(() => {
    if (fitted) glideTo(fitted);
    else setUserView(null);
  }, [fitted, glideTo]);

  const zoomBy = useCallback(
    (factor: number, focus?: Point) => {
      setUserView((current) => {
        const base = current ?? fitted;
        if (!base) return current;
        const scale = clamp(base.scale * factor, MIN_SCALE, MAX_SCALE);
        const anchor = focus ?? { x: size.width / 2, y: size.height / 2 };
        const ratio = scale / base.scale;
        return {
          scale,
          x: anchor.x - (anchor.x - base.x) * ratio,
          y: anchor.y - (anchor.y - base.y) * ratio,
        };
      });
    },
    [fitted, size.height, size.width],
  );

  function handleWheel(event: ReactWheelEvent<SVGSVGElement>) {
    if (!view) return;
    const rect = event.currentTarget.getBoundingClientRect();
    zoomBy(Math.exp(-event.deltaY * 0.0015), {
      x: event.clientX - rect.left,
      y: event.clientY - rect.top,
    });
  }

  /** Distance and midpoint (in canvas coordinates) of the first two fingers. */
  function pinchOf(canvas: SVGSVGElement) {
    const [a, b] = [...pointersRef.current.values()];
    const rect = canvas.getBoundingClientRect();
    return {
      distance: Math.max(Math.hypot(a.x - b.x, a.y - b.y), 1),
      mid: { x: (a.x + b.x) / 2 - rect.left, y: (a.y + b.y) / 2 - rect.top },
    };
  }

  function handlePointerDown(event: ReactPointerEvent<SVGSVGElement>) {
    if (!view || event.button !== 0) return;
    // Touching the canvas ends any glide; the operator's hand wins.
    cancelAnimationFrame(glideRef.current);
    pointersRef.current.set(event.pointerId, { x: event.clientX, y: event.clientY });
    if (pointersRef.current.size === 2) {
      // A second finger turns the pan into a pinch, anchored where it began.
      dragRef.current = null;
      draggedRef.current = true;
      event.currentTarget.setPointerCapture(event.pointerId);
      pinchRef.current = { ...pinchOf(event.currentTarget), view };
      return;
    }
    dragRef.current = { x: event.clientX, y: event.clientY, view };
    draggedRef.current = false;
    // Capture is claimed on first movement, not here: a captured pointer
    // delivers the click to the canvas instead of the node under it, which
    // would make nodes unselectable.
  }

  function handlePointerMove(event: ReactPointerEvent<SVGSVGElement>) {
    if (pointersRef.current.has(event.pointerId)) {
      pointersRef.current.set(event.pointerId, { x: event.clientX, y: event.clientY });
    }
    const pinch = pinchRef.current;
    if (pinch && pointersRef.current.size >= 2) {
      const now = pinchOf(event.currentTarget);
      const scale = clamp(pinch.view.scale * (now.distance / pinch.distance), MIN_SCALE, MAX_SCALE);
      const ratio = scale / pinch.view.scale;
      // The point that was under the fingers stays under them as they move.
      setUserView({
        scale,
        x: now.mid.x - (pinch.mid.x - pinch.view.x) * ratio,
        y: now.mid.y - (pinch.mid.y - pinch.view.y) * ratio,
      });
      return;
    }
    const drag = dragRef.current;
    if (!drag) return;
    if (
      !draggedRef.current &&
      (Math.abs(event.clientX - drag.x) > DRAG_SLOP ||
        Math.abs(event.clientY - drag.y) > DRAG_SLOP)
    ) {
      draggedRef.current = true;
      event.currentTarget.setPointerCapture(event.pointerId);
    }
    if (!draggedRef.current) return;
    setUserView({
      scale: drag.view.scale,
      x: drag.view.x + (event.clientX - drag.x),
      y: drag.view.y + (event.clientY - drag.y),
    });
  }

  function endDrag(event: ReactPointerEvent<SVGSVGElement>) {
    pointersRef.current.delete(event.pointerId);
    if (pointersRef.current.size < 2) pinchRef.current = null;
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
    dragRef.current = null;
  }

  return (
    <div className="diagram-wrap" ref={hostRef}>
      <svg
        className="diagram-canvas"
        role="group"
        aria-label={t("diagram.label", { team: snapshot.team })}
        onWheel={handleWheel}
        onPointerDown={handlePointerDown}
        onPointerMove={handlePointerMove}
        onPointerUp={endDrag}
        onPointerCancel={endDrag}
        onDoubleClick={fit}
      >
        {layout && view ? (
          <g transform={`translate(${view.x},${view.y}) scale(${view.scale})`}>
            {layout.containers.map((container) => {
              const sandbox = sandboxOf.get(container.id);
              return (
              <g
                key={container.id}
                className={`omar-team ${layout.status}${sandbox ? " sandboxed" : ""}${focusClass(container.id)}`}
                data-sandbox={sandbox}
                // Which box this one sits in. Nesting is structure, so it is
                // readable from the drawing rather than only inferable from
                // the geometry.
                data-parent={container.parent ?? ""}
              >
                <rect
                  className="omar-team-shadow"
                  x={container.box.x + 5}
                  y={container.box.y + 5}
                  width={container.box.width}
                  height={container.box.height}
                  rx={9}
                  ry={9}
                />
                <rect
                  className="omar-team-body"
                  x={container.box.x}
                  y={container.box.y}
                  width={container.box.width}
                  height={container.box.height}
                  rx={9}
                  ry={9}
                />
                {sandbox ? (
                  // A second frame outside the status border, so running,
                  // done and failed still read on the box itself. It takes
                  // around the whole box, title included.
                  <rect
                    className="omar-team-sandbox"
                    x={container.box.x - 6}
                    y={container.box.y - 6}
                    width={container.box.width + 12}
                    height={container.box.height + 12}
                    rx={12}
                    ry={12}
                  >
                    <title>{t("diagram.sandbox", { name: sandbox })}</title>
                  </rect>
                ) : null}
                {/* `SPLITTER split` over the run's status: the team it came
                    from, then this instance, so two instances of one team
                    read apart. */}
                <text x={container.box.x + 14} y={container.box.y + 20}>
                  {container.team ? (
                    <tspan className="omar-team-class">{container.team.toUpperCase()}</tspan>
                  ) : null}
                  <tspan className="omar-team-name" dx={container.team ? 6 : 0}>
                    {container.name}
                  </tspan>
                </text>
                <text
                  className="omar-team-kind"
                  x={container.box.x + 14}
                  y={container.box.y + 34}
                >
                  {layout.status.replace("_", " ")}
                  {sandbox ? (
                    <tspan className="omar-team-sandbox-name">
                      {` · sandbox ${shortSandbox(sandbox)}`}
                      <title>{sandbox}</title>
                    </tspan>
                  ) : null}
                </text>
              </g>
              );
            })}

            <g className="omar-edges">
              {layout.edges.map((edge) => (
                <g key={edge.id} className={(edgeFocusClass(edge.id) + (highlight?.has(edge.id) ? " at-tag" : "")).trim() || undefined}>
                  <path
                    data-id={edge.id}
                    className={`omar-edge ${edge.kind}`}
                    // No arrowhead: the port triangles already point the way,
                    // and a head on the line repeats it.
                    d={edge.path}
                  />
                  {edge.tail ? (
                    <path className={`omar-edge ${edge.kind}`} d={edge.tail} />
                  ) : null}
                  {edge.delay ? (
                    <text
                      className="omar-edge-delay"
                      x={edge.delay.at.x}
                      y={edge.delay.at.y + (edge.delay.horizontal ? 3 : 3.5)}
                      textAnchor="middle"
                    >
                      {edge.delay.text}
                    </text>
                  ) : null}
                </g>
              ))}
            </g>

            <g className="omar-actions">
              {layout.actions.map((action) => (
                <g
                  key={action.id}
                  {...selectable(action.id, "omar-action-group")}
                  transform={`translate(${action.center.x},${action.center.y})`}
                >
                  <polygon
                    className={`omar-action${action.hasValue ? " filled" : ""}`}
                    points={actionTriangle(ORIGIN)}
                  />
                  {/* L for logical, as Lingua Franca marks it. OMAR has only
                      logical actions; LF's physical ones would read P. */}
                  <text className="omar-action-kind" y={8} textAnchor="middle">
                    L
                  </text>
                  <text className="omar-action-label" y={26} textAnchor="middle">
                    {action.name}
                  </text>
                </g>
              ))}
            </g>

            <g className="omar-timers">
              {layout.timers.map((timer) => {
                const radius = CLOCK_SIZE.width / 2;
                // One hand, at how far through its period the timer is; it
                // points straight up on the tag it fires at.
                const angle = timer.phase * Math.PI * 2 - Math.PI / 2;
                const hand = {
                  x: Math.cos(angle) * (radius - 8),
                  y: Math.sin(angle) * (radius - 8),
                };
                return (
                  <g
                    key={timer.id}
                    {...selectable(
                      timer.id,
                      `omar-timer-group${timer.firing ? " firing" : ""}`,
                    )}
                    transform={`translate(${timer.center.x},${timer.center.y})`}
                  >
                    <circle className="omar-timer-face" r={radius} />
                    {/* Keyed on the firing so the sweep replays each time.
                        The invisible circle gives the group a bounding box
                        centred on the pin, which is what the sweep turns
                        about; a lone hand's box would be centred on itself. */}
                    <g
                      key={timer.firedKey}
                      className="omar-timer-hands"
                      data-fired={timer.firedKey || undefined}
                    >
                      <circle r={radius - 8} fill="none" stroke="none" />
                      <line
                        className="omar-timer-hand"
                        x1={0}
                        y1={0}
                        x2={hand.x}
                        y2={hand.y}
                      />
                    </g>
                    <circle className="omar-timer-pin" r={1.8} />
                    <text className="omar-timer-label" y={radius + 12} textAnchor="middle">
                      {timer.name}
                    </text>
                    <text className="omar-timer-meta" y={radius + 22} textAnchor="middle">
                      {timer.period > 0
                        ? `${formatDuration(timer.offset)}, every ${formatDuration(timer.period)}`
                        : `once at ${formatDuration(timer.offset)}`}
                    </text>
                    {/* Physical time to its next firing, counting down while
                        the run is live. A spent one-shot has nothing to wait
                        for and shows none. */}
                    {counting && timer.next !== null ? (
                      <text
                        className="omar-timer-countdown"
                        y={radius + 32}
                        textAnchor="middle"
                      >
                        {countdownLabel(timer.next - runClock)}
                      </text>
                    ) : null}
                  </g>
                );
              })}
            </g>

            <g className="omar-reactions">
              {layout.reactions.map((reaction) => {
                const prompt = reaction.web ? undefined : blocked?.get(agentKey(reaction.agent));
                return (
                <g
                  key={reaction.id}
                  {...selectable(
                    reaction.id,
                    `omar-reaction ${reaction.status}${reaction.web ? " web" : ""}${reaction.lifetime ? " resets" : ""}${prompt === undefined ? "" : " blocked-on-prompt"}`,
                  )}
                  aria-label={t("diagram.inspect", { name: reaction.name })}
                  data-component={componentName(reaction.id)}
                  onDoubleClick={(event) => {
                    // The canvas resets the view on double click; a reaction
                    // opens the agent that runs it. A web agent has no pane to
                    // attach to, so what opens is the panel it is answered
                    // through — the same gesture, the thing that is there.
                    event.stopPropagation();
                    cancelInspection();
                    if (reaction.web) onOpenPanel?.(reaction.agent);
                    else onOpenTerminal?.(reaction.agent);
                  }}
                  transform={`translate(${reaction.box.x},${reaction.box.y})`}
                >
                  <title>{`${reaction.name}: ${reaction.summary}${reaction.lifetime ? `\n${t("diagram.conversation", { lifetime: reaction.lifetime })}` : ""}${prompt === undefined ? "" : `\n${t("diagram.waitingPrompt")}\n${prompt}`}`}</title>
                  <path className="omar-reaction-body" d={chevronPath(reaction.box.width, reaction.box.height)} />
                  <path className="omar-reaction-accent" d={`M9 1.5 H${reaction.box.width - CHEVRON_DEPTH - 2}`} />
                  <rect
                    className="omar-reaction-badge"
                    x={17}
                    y={22}
                    width={20}
                    height={20}
                    rx={5}
                    ry={5}
                  />
                  <text
                    className="omar-reaction-index"
                    x={27}
                    y={36}
                    textAnchor="middle"
                  >
                    {String(reaction.localOrder + 1).padStart(2, "0")}
                  </text>
                  <text
                    className="omar-reaction-name"
                    x={REACTION_TEXT_X}
                    y={29}
                  >
                    {taskTitleLines(reaction.name, textRoom(reaction)).map((line, index, lines) => <tspan key={index} x={REACTION_TEXT_X} dy={index ? 18 : 0}>{line}{index < lines.length - 1 ? " " : ""}</tspan>)}
                  </text>
                  <text className="omar-reaction-description" x={REACTION_TEXT_X} y={68}>
                    {fitText(reaction.summary, textRoom(reaction), 6.7)}
                  </text>
                  <rect className="omar-model-badge" x={REACTION_TEXT_X} y={80} width={16} height={16} rx={5} />
                  <g className="omar-model-mark" transform={`translate(${REACTION_TEXT_X + 2} 82) scale(0.5)`}>
                    <BackendMark backend={reaction.backend} />
                  </g>
                  <text className="omar-reaction-meta" x={REACTION_TEXT_X + 22} y={91}>{fitText(reaction.meta, textRoom(reaction) - 22, 6.4)}</text>
                  {/* An agent that resets its conversation says when, small and
                      apart from the backend and status it would crowd. */}
                  {reaction.lifetime ? (
                    <text
                      className="omar-reaction-lifetime"
                      x={reaction.box.width - CHEVRON_DEPTH - CARD_END_PADDING}
                      y={14}
                      textAnchor="end"
                    >
                      {reaction.lifetime}
                    </text>
                  ) : null}
                  {/* A deadline the program set for itself. A stopwatch rather
                      than a clock: a timer fires on its own, this counts down
                      against work already running. */}
                  {reaction.within === null ? null : (
                    <g
                      className="omar-within"
                      transform={`translate(${
                        reaction.box.width - CHEVRON_DEPTH - CARD_END_PADDING - WITHIN_ROOM / 2
                      },${reaction.box.height / 2})`}
                    >
                      <title>{t("diagram.within", { duration: formatDuration(reaction.within) })}</title>
                      {/* The crown, which is what tells it from a clock face. */}
                      <line
                        className="omar-within-crown"
                        x1={0}
                        y1={-WITHIN_RADIUS - 5}
                        x2={0}
                        y2={-WITHIN_RADIUS - 2}
                      />
                      <circle className="omar-within-face" cy={-4} r={WITHIN_RADIUS} />
                      <line
                        className="omar-within-hand"
                        x1={0}
                        y1={-4}
                        x2={3.6}
                        y2={-7.6}
                      />
                      <text className="omar-within-meta" y={14} textAnchor="middle">
                        {formatDuration(reaction.within)}
                      </text>
                    </g>
                  )}
                  {/* Stopped on a prompt in its terminal: said on the card's
                      edge, above anything the card already shows. */}
                  {prompt === undefined ? null : (
                    <g className="omar-prompt-badge" transform={`translate(${reaction.box.width - 104},-10)`}>
                      <rect width={96} height={20} rx={10} />
                      <text x={48} y={14} textAnchor="middle">{t("diagram.needsAnswer")}</text>
                    </g>
                  )}
                </g>
                );
              })}
            </g>

            <g className="omar-ports">
              {layout.ports.map((port) => (
                <g
                  key={port.id}
                  {...selectable(port.id, `omar-port-group ${port.kind}`)}
                  transform={`translate(${port.center.x},${port.center.y})`}
                >
                  <polygon className="omar-port" points={portTriangle(ORIGIN)} />
                  {/* Sits above the connection line so routing never crosses text. */}
                  <text
                    className="omar-port-label"
                    x={port.kind === "input" ? 10 : -10}
                    y={-11}
                    textAnchor={port.kind === "input" ? "start" : "end"}
                  >
                    {port.name}
                  </text>
                </g>
              ))}
            </g>
          </g>
        ) : null}
      </svg>

      {error ? <div className="diagram-error">{error}</div> : null}

      <div className="diagram-zoom">
        <button type="button" onClick={() => zoomBy(1 / 1.2)} aria-label={t("diagram.zoomOut")}>
          −
        </button>
        <button type="button" onClick={fit}>
          {t("diagram.fit")}
        </button>
        <button type="button" onClick={() => zoomBy(1.2)} aria-label={t("diagram.zoomIn")}>
          +
        </button>
      </div>

      <div className="diagram-legend" aria-label={t("diagram.legend")}>
        <span>
          <svg viewBox="0 0 12 12" aria-hidden="true">
            <polygon className="omar-port" points="2,1 10,6 2,11" />
          </svg>
          {t("diagram.port")}
        </span>
        <span>
          <svg viewBox="0 0 12 12" aria-hidden="true">
            <polygon className="omar-action" points="0.5,11.5 6,0.5 11.5,11.5" />
            <text className="omar-action-kind" x="6" y="10.5" textAnchor="middle" fontSize="6">
              L
            </text>
          </svg>
          {t("diagram.action")}
        </span>
        <span>
          <svg viewBox="0 0 12 12" aria-hidden="true">
            <circle className="omar-timer-face" cx="6" cy="6" r="5" />
            <line className="omar-timer-hand" x1="6" y1="6" x2="6" y2="2.5" />
          </svg>
          {t("diagram.timer")}
        </span>
        <span>
          <svg viewBox="0 0 18 12" aria-hidden="true">
            <path className="omar-reaction-body" d="M1 1 H14 L17 6 L14 11 H1 L4 6 Z" />
          </svg>
          {t("diagram.reaction")}
        </span>
        <span>
          <svg viewBox="0 0 18 12" aria-hidden="true">
            <path className="omar-reaction-body running" d="M1 1 H14 L17 6 L14 11 H1 L4 6 Z" />
          </svg>
          {t("diagram.running")}
        </span>
        <span>
          <svg viewBox="0 0 18 12" aria-hidden="true">
            <path className="omar-reaction-body resets" d="M1 1 H14 L17 6 L14 11 H1 L4 6 Z" />
          </svg>
          {t("diagram.resets")}
        </span>
        {sandboxOf.size ? (
          <span>
            <svg viewBox="0 0 18 12" aria-hidden="true">
              <rect className="omar-team-sandbox" x="1" y="1" width="16" height="10" rx="3" />
            </svg>
            {t("diagram.sandboxLegend")}
          </span>
        ) : null}
      </div>
    </div>
  );
}
