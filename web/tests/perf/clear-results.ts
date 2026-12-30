import { rmSync } from "node:fs";
import { resolve } from "node:path";

import { RESULTS_DIR } from "./results";

/** Each run reports only its own numbers. */
export default function clearResults() {
  rmSync(resolve(RESULTS_DIR, "records.jsonl"), { force: true });
}
