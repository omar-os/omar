import { spawn as nodeSpawn } from "node:child_process";
import { createInterface } from "node:readline";

const MCP_PROTOCOL_VERSION = "2024-11-05";
const DEFAULT_TIMEOUT_MS = 20_000;
// omar_complete waits on the task's check, bounded by within(...) not here: a
// day, as Codex's tool_timeout_sec, so this never cuts in first.
const DEFAULT_TOOL_TIMEOUT_MS = 86_400_000;
const DEFAULT_CLOSE_GRACE_MS = 1_000;

/**
 * Keep the MCP server name in every Pi tool name. Besides making the source of
 * a tool obvious to the model, this keeps the usual Pi built-ins separate.
 * Sanitization is lossy; discovery must reject collisions before registration.
 */
export function piToolName(mcpName) {
  const safeName = String(mcpName).replace(/[^A-Za-z0-9_-]/g, "_");
  return `omar_${safeName}`;
}

export function jsonSchemaForPi(inputSchema) {
  if (!inputSchema || typeof inputSchema !== "object") {
    return { type: "object", properties: {}, additionalProperties: false };
  }

  // MCP already describes tool parameters with JSON Schema. Pi's registerTool
  // contract accepts that same plain schema, so do not introduce a TypeBox
  // runtime dependency (the package changed names across Pi releases).
  return inputSchema;
}

// Keywords every strict provider Pi supports accepts. Pi forwards the rest as
// they are, and Claude refuses numeric and array bounds with a 400.
const STRICT_KEYWORDS = new Set(["type", "title", "description", "enum", "const", "anyOf",
  "items", "properties", "required", "additionalProperties", "minLength", "maxLength"]);

function strictSafe(schema) {
  return schema !== null && typeof schema === "object" &&
    Object.keys(schema).every((key) => STRICT_KEYWORDS.has(key)) &&
    (schema.type !== undefined || schema.anyOf !== undefined) &&
    [...Object.values(schema.properties ?? {}), ...(schema.anyOf ?? []),
      ...(schema.items === undefined ? [] : [schema.items])].every(strictSafe);
}

function acceptsNull(schema) {
  return schema.type === "null" || (schema.anyOf ?? []).some(acceptsNull);
}

/**
 * The completion parameters to generate strictly, or undefined to leave the
 * tool ordinary. Strict generation fills in every port name, alias included,
 * and Pi drops only the nulls a port could not mean: a port that accepts null
 * would be written with them.
 */
export function strictCompletion(inputSchema) {
  const ports = Object.values(inputSchema?.properties?.effects?.properties ?? {});
  if (!ports.length || !ports.every((port) => strictSafe(port) && !acceptsNull(port))) return undefined;
  const { minimum: _, ...task_id } = inputSchema.properties.task_id ?? {};
  return { ...inputSchema, properties: { ...inputSchema.properties, task_id } };
}

function errorText(error) {
  return error instanceof Error ? error.message : String(error);
}

function contentText(content) {
  if (!Array.isArray(content)) return "";
  return content
    .map((item) => {
      if (item?.type === "text" && typeof item.text === "string") return item.text;
      return item == null ? "" : JSON.stringify(item);
    })
    .filter(Boolean)
    .join("\n");
}

export function piResultFromMcp(result, toolName) {
  if (result?.isError === true) {
    throw new Error(contentText(result.content) || `OMAR tool ${toolName} failed`);
  }

  const structuredContent = result?.structuredContent;
  let text = contentText(result?.content);
  if (!text && structuredContent !== undefined) {
    text = JSON.stringify(structuredContent, null, 2);
  }
  if (!text) text = "OMAR tool completed successfully.";

  return {
    content: [{ type: "text", text }],
    details: { omarTool: toolName, structuredContent },
  };
}

function mcpError(response) {
  const message = response?.error?.message;
  return new Error(message ? `OMAR MCP error: ${message}` : "Invalid OMAR MCP response");
}

/**
 * Small line-delimited JSON-RPC client for `omar mcp-server`.
 *
 * OMAR accepts both MCP Content-Length framing and JSONL. JSONL is the least
 * fragile contract for an extension because it works with Node's readline and
 * needs no length bookkeeping.
 */
export class OmarMcpClient {
  constructor({
    binary = process.env.OMAR_BINARY || "omar",
    args,
    env = {},
    cwd,
    timeoutMs = Number(process.env.OMAR_MCP_TIMEOUT_MS) || DEFAULT_TIMEOUT_MS,
    toolTimeoutMs = Number(process.env.OMAR_MCP_TOOL_TIMEOUT_MS) || DEFAULT_TOOL_TIMEOUT_MS,
    closeGraceMs = DEFAULT_CLOSE_GRACE_MS,
    spawnProcess = nodeSpawn,
  } = {}) {
    const contextFile = env.OMAR_MCP_CONTEXT_FILE ?? process.env.OMAR_MCP_CONTEXT_FILE;
    this.binary = binary;
    // Bare names: piToolName adds the `omar_` prefix back, so Pi agents see
    // `omar_set_port`, the name every OMAR prompt uses (not `omar_omar_set_port`).
    this.args = args || [
      "mcp-server",
      "--bare-tool-names",
      ...(contextFile
        ? ["--context-file", contextFile]
        : []),
    ];
    this.env = env;
    this.cwd = cwd;
    this.timeoutMs = timeoutMs;
    this.toolTimeoutMs = toolTimeoutMs;
    this.closeGraceMs = closeGraceMs;
    this.spawnProcess = spawnProcess;
    this.child = undefined;
    this.lines = undefined;
    this.nextId = 1;
    this.pending = new Map();
    this.startPromise = undefined;
    this.closePromise = undefined;
    this.childClosed = undefined;
  }

  async start() {
    if (this.closePromise) await this.closePromise;
    if (this.startPromise) return this.startPromise;
    if (this.child) return;

    this.startPromise = (async () => {
      const env = { ...process.env, ...this.env };
      const child = this.spawnProcess(this.binary, this.args, {
        cwd: this.cwd,
        env,
        stdio: ["pipe", "pipe", "inherit"],
      });
      this.child = child;
      const lines = createInterface({ input: child.stdout });
      this.lines = lines;
      lines.on("line", (line) => this.handleLine(line));
      child.on("error", (error) => this.failPending(error));
      // stdin can fail asynchronously when the server exits during a write.
      child.stdin.on?.("error", (error) => this.failPending(error));
      this.childClosed = new Promise((resolve) => child.once("close", (code, signal) => {
        const suffix = signal ? ` (${signal})` : code == null ? "" : ` (exit ${code})`;
        this.failPending(new Error(`OMAR MCP server exited${suffix}`));
        lines.close();
        if (this.child === child) {
          this.child = undefined;
          this.lines = undefined;
          this.childClosed = undefined;
        }
        resolve();
      }));

      await this.request("initialize", {
        protocolVersion: MCP_PROTOCOL_VERSION,
        capabilities: {},
        clientInfo: { name: "omar-pi-extension", version: "0.1.0" },
      });
      await this.notify("notifications/initialized", {});
    })();

    try {
      await this.startPromise;
    } catch (error) {
      await this.close();
      throw error;
    } finally {
      this.startPromise = undefined;
    }
  }

  async listTools() {
    await this.start();
    const result = await this.request("tools/list", {});
    return Array.isArray(result?.tools) ? result.tools : [];
  }

  async callTool(name, argumentsValue = {}, signal) {
    await this.start();
    const result = await this.request(
      "tools/call",
      { name, arguments: argumentsValue },
      signal,
      this.toolTimeoutMs,
    );
    return piResultFromMcp(result, name);
  }

  close() {
    if (this.closePromise) return this.closePromise;
    this.lines?.close();
    this.lines = undefined;
    this.failPending(new Error("OMAR MCP client closed"));
    const child = this.child;
    if (!child) return Promise.resolve();

    // child.killed only means a signal was sent, not that the process exited.
    // Retain the child until close, and clear the escalation timer on all exits.
    const timer = setTimeout(() => child.kill("SIGKILL"), this.closeGraceMs);
    this.closePromise = this.childClosed.finally(() => {
      clearTimeout(timer);
      this.closePromise = undefined;
    });
    child.stdin.end?.();
    child.kill("SIGTERM");
    return this.closePromise;
  }

  async notify(method, params) {
    if (!this.child?.stdin) return;
    this.child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method, params })}\n`);
  }

  request(method, params, signal, timeoutMs = this.timeoutMs) {
    if (!this.child?.stdin) return Promise.reject(new Error("OMAR MCP client is not started"));

    const id = this.nextId++;
    const request = `${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`;

    return new Promise((resolve, reject) => {
      let timer;
      const abort = () => {
        clearTimeout(timer);
        this.pending.delete(id);
        reject(new Error(`OMAR MCP request ${method} was aborted`));
      };
      if (signal?.aborted) return abort();

      timer = setTimeout(() => {
        const pending = this.pending.get(id);
        this.pending.delete(id);
        pending?.reject(new Error(`OMAR MCP request ${method} timed out`));
      }, timeoutMs);
      signal?.addEventListener("abort", abort, { once: true });
      this.pending.set(id, {
        resolve: (value) => {
          clearTimeout(timer);
          signal?.removeEventListener("abort", abort);
          resolve(value);
        },
        reject: (error) => {
          clearTimeout(timer);
          signal?.removeEventListener("abort", abort);
          reject(error);
        },
      });

      try {
        this.child.stdin.write(request);
      } catch (error) {
        this.pending.delete(id);
        clearTimeout(timer);
        signal?.removeEventListener("abort", abort);
        reject(error);
      }
    });
  }

  handleLine(line) {
    if (!line.trim()) return;
    let response;
    try {
      response = JSON.parse(line);
    } catch (error) {
      this.failPending(new Error(`Invalid JSON from OMAR MCP server: ${errorText(error)}`));
      return;
    }
    const id = response?.id;
    const pending = this.pending.get(id);
    if (!pending) return;
    this.pending.delete(id);
    if (response.error) pending.reject(mcpError(response));
    else if (!("result" in response)) pending.reject(mcpError(response));
    else pending.resolve(response.result);
  }

  failPending(error) {
    for (const { reject } of this.pending.values()) reject(error);
    this.pending.clear();
  }
}
