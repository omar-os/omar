/**
 * Perf results: one JSON line per metric, merged by `summarize.mjs` into
 * `perf-results/results.json` (uploaded by CI).
 *
 * A metric is a list of samples (one per repetition) with a budget. Its p50
 * and max are what gets compared from night to night; the samples and any
 * detail stay for whoever has to explain a regression.
 */

import { execSync } from "node:child_process";
import { appendFileSync, mkdirSync } from "node:fs";
import { resolve } from "node:path";

export const RESULTS_DIR = resolve(import.meta.dirname, "../../perf-results");
const RECORDS = resolve(RESULTS_DIR, "records.jsonl");

let commit: string | undefined;
function currentCommit(): string {
  if (commit === undefined) {
    try {
      commit = process.env.GITHUB_SHA ?? execSync("git rev-parse --short HEAD", { encoding: "utf8" }).trim();
    } catch {
      commit = "unknown";
    }
  }
  return commit;
}

function percentile(values: number[], p: number): number {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length))];
}

export type Metric = {
  metric: string;
  scenario: string;
  unit: "ms" | "count" | "bytes" | "MB";
  samples: number[];
  /** The value p50 must stay within. Max is reported, not asserted. */
  budget: number;
  detail?: unknown;
};

export function record({ metric, scenario, unit, samples, budget, detail }: Metric) {
  const row = {
    metric, scenario, unit,
    p50: percentile(samples, 50), max: Math.max(...samples),
    budget, samples, commit: currentCommit(), at: new Date().toISOString(), detail,
  };
  mkdirSync(RESULTS_DIR, { recursive: true });
  appendFileSync(RECORDS, `${JSON.stringify(row)}\n`);
  return row;
}
