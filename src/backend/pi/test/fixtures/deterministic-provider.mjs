// Which Pi front end sent a request: `rpc` for `pi --mode rpc` (OMAR's
// protocol runner), else the terminal UI. Tests assert on it.
const mode = process.argv.includes("--mode") ? process.argv[process.argv.indexOf("--mode") + 1] : "tui";

export default function deterministicProvider(pi) {
  pi.registerProvider("omar-pi-e2e", {
    baseUrl: process.env.PI_E2E_BASE_URL,
    apiKey: "pi-e2e-local",
    headers: { "x-omar-pi-mode": mode },
    api: "openai-responses",
    models: [true, false].map((strict) => ({
      id: strict ? "tree" : "tree-no-strict",
      compat: { supportsStrictMode: strict },
      name: "OMAR Pi E2E deterministic tool caller",
      reasoning: false,
      input: ["text"],
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow: 32768,
      maxTokens: 4096,
    })),
  });
}
