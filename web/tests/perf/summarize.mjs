/**
 * Merges the perf suite's records into perf-results/results.json and prints
 * them as a table.
 *
 *   node tests/perf/summarize.mjs
 *   node tests/perf/summarize.mjs --markdown out.md [--previous comment.md] [--run URL]
 *
 * --markdown writes the nightly comment for the CI Health issue: one row per
 * metric with the change since the previous nightly, whose numbers are read
 * from the hidden block that every such comment carries.
 */

import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const RESULTS_DIR = resolve(dirname(fileURLToPath(import.meta.url)), "../../perf-results");
const MARKER = "perf-results";

function option(name) {
  const index = process.argv.indexOf(name);
  return index > 0 ? process.argv[index + 1] : undefined;
}

const key = (row) => `${row.metric}\u0000${row.scenario}`;

function format(value, unit) {
  if (value === undefined || value === null) return "–";
  if (unit === "bytes") return `${(value / 1024).toFixed(0)} KB`;
  if (unit === "ms") return `${Math.round(value)} ms`;
  return String(value);
}

function change(now, before) {
  if (before === undefined) return "new";
  if (before === now) return "=";
  if (before === 0) return `+${now}`;
  const percent = Math.round(((now - before) / before) * 100);
  return `${percent > 0 ? "+" : ""}${percent}%`;
}

/** The compact copy a previous comment carried, if any. */
function previousRows(file) {
  if (!file || !existsSync(file)) return new Map();
  const match = readFileSync(file, "utf8").match(new RegExp(`<!-- ${MARKER}\\n([\\s\\S]*?)\\n-->`));
  if (!match) return new Map();
  return new Map(JSON.parse(match[1]).map((row) => [key(row), row]));
}

export function markdown(results, previous, run) {
  const commit = results[0]?.commit ?? "unknown";
  const lines = [
    `### Mission Control responsiveness, ${new Date().toISOString().slice(0, 10)} (${commit.slice(0, 7)})`,
    "",
    run ? `Run: ${run}` : "",
    "",
    "| Metric | Scenario | p50 | max | Budget | p50 vs previous |",
    "|---|---|---:|---:|---:|---:|",
  ];
  for (const row of results) {
    const over = row.p50 > row.budget ? " ⚠️" : "";
    lines.push(`| ${row.metric} | ${row.scenario} | ${format(row.p50, row.unit)}${over} | ${format(row.max, row.unit)} | ${format(row.budget, row.unit)} | ${change(row.p50, previous.get(key(row))?.p50)} |`);
  }
  const compact = results.map(({ metric, scenario, unit, p50, max, budget }) => ({ metric, scenario, unit, p50, max, budget }));
  lines.push("", `<!-- ${MARKER}\n${JSON.stringify(compact)}\n-->`);
  return lines.filter((line, index) => line !== "" || lines[index - 1] !== "").join("\n");
}

const records = resolve(RESULTS_DIR, "records.jsonl");
if (!existsSync(records)) {
  console.error(`no ${records}: run the suite first (npm run test:perf)`);
  process.exit(1);
}
const results = readFileSync(records, "utf8").trim().split("\n").filter(Boolean).map((line) => JSON.parse(line));
writeFileSync(resolve(RESULTS_DIR, "results.json"), `${JSON.stringify(results, null, 2)}\n`);

console.log(`${"metric".padEnd(36)} ${"p50".padStart(9)} ${"max".padStart(9)} ${"budget".padStart(9)}  scenario`);
for (const row of results) {
  const flag = row.p50 > row.budget ? " OVER" : "";
  console.log(`${row.metric.padEnd(36)} ${format(row.p50, row.unit).padStart(9)} ${format(row.max, row.unit).padStart(9)} ${format(row.budget, row.unit).padStart(9)}  ${row.scenario}${flag}`);
}

const out = option("--markdown");
if (out) writeFileSync(out, `${markdown(results, previousRows(option("--previous")), option("--run"))}\n`);
