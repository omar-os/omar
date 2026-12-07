import net from "node:net";
import { chmod, unlink } from "node:fs/promises";
import { randomUUID } from "node:crypto";

// One private socket per launch. It is published only after MCP discovery.
export async function startDelivery(path, pi, ctx, turn = {}) {
  if (!path) return undefined;
  turn.inputs = [];
  if (process.env.OMAR_PI_TOPOLOGY === "1" && ctx?.ui) {
    for (const method of ["select", "confirm", "input", "editor", "custom"]) {
      ctx.ui[method] = () => new Promise((resolve) => {
        turn.inputs.push({ id: randomUUID(), answer: (text) => {
          pi.sendMessage({ customType: "omar_event", content: text, display: true },
            { triggerTurn: true, deliverAs: "steer" });
          resolve(method === "confirm" ? false : ["input", "editor"].includes(method) ? text : undefined);
        } });
      });
    }
  }
  const clients = new Set();
  const server = net.createServer((socket) => {
    clients.add(socket);
    socket.on("close", () => clients.delete(socket));
    socket.on("error", () => {});
    socket.setTimeout(3000, () => socket.destroy());
    socket.setEncoding("utf8");
    let input = "";
    socket.on("data", (chunk) => {
      input += chunk;
      if (input.length > 1024 * 1024) return socket.destroy();
      if (!input.includes("\n")) return;
      socket.removeAllListeners("data");
      try {
        const message = JSON.parse(input.slice(0, input.indexOf("\n")));
        if (message.input === true) {
          socket.end(JSON.stringify({ blocked: turn.inputs[0]?.id ?? null }) + "\n");
        } else if (typeof message.answer_input === "string") {
          const pending = turn.inputs[0];
          const answered = pending?.id === message.answer_input;
          if (answered) { turn.inputs.shift(); pending.answer(message.text); }
          socket.end(JSON.stringify({ answered }) + "\n");
        } else if (message.turn === true) {
          socket.end(JSON.stringify({ ended: turn.idle && (ctx.isIdle?.() ?? true) ? turn.id : null, activity: turn.activity, error: turn.error, limit_id: turn.limitId }) + "\n");
        } else if (message.session === true) {
          // The file `--session` reopens, and the id, which is all a
          // `--no-session` conversation has.
          socket.end(JSON.stringify({ session: ctx.sessionManager.getSessionFile() ?? null,
            id: ctx.sessionManager.getSessionId() }) + "\n");
        } else {
          if (typeof message.text !== "string" || !message.text) throw new Error("missing text");
          turn.idle = false;
          pi.sendMessage({ customType: "omar_event", content: message.text, display: true },
            { triggerTurn: true, deliverAs: "followUp" });
          socket.end('{"accepted":true}\n');
        }
      } catch (error) {
        socket.end(JSON.stringify({ error: String(error) }) + "\n");
      }
    });
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(path, resolve);
  });
  try {
    await chmod(path, 0o600);
  } catch (error) {
    for (const client of clients) client.destroy();
    await new Promise((resolve) => server.close(resolve));
    await unlink(path).catch(() => {});
    throw error;
  }
  return async () => {
    for (const client of clients) client.destroy();
    await new Promise((resolve) => server.close(resolve));
    await unlink(path).catch((error) => { if (error.code !== "ENOENT") throw error; });
  };
}
