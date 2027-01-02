<div align="center">

<img src="https://omar.rs/img/full-black-banner.jpg" alt="OMAR" width="250">

<p align="center">
<strong>Bring your AI agents into one workflow.<br>
System-level determinism keeps handoffs predictable.</strong>
</p>

<p align="center">
  <a href="https://omar.rs">omar.rs</a>&nbsp; • &nbsp;
  <a href="https://omar.rs/zh/">中文</a>&nbsp; • &nbsp;
  <a href="https://opensource.org/licenses/BSD-3-Clause"><img src="https://img.shields.io/badge/License-BSD_3--Clause-blue.svg" alt="License" valign="middle"/></a>&nbsp; • &nbsp;
  <a href="https://github.com/omar-os/omar/actions/workflows/ci.yml"><img src="https://github.com/omar-os/omar/actions/workflows/ci.yml/badge.svg" alt="CI Status" valign="middle"/></a>&nbsp; • &nbsp;
  <a href="https://discord.gg/X76PSzmfWr"><img src="https://img.shields.io/discord/1467663881588572182?label=Discord&logo=discord&logoColor=white&color=5865F2&cacheSeconds=60" alt="Discord" valign="middle"/></a>
</p>

</div>

<div align="center">

<p align="center">
<img src="https://omar.rs/img/web.gif" alt="Web UI" valign="middle"/>
Mission Control
</p>

</div>

OMAR (Open Multi-Agent Runtime) coordinates AI agents on your machine. Your workflow defines when each task can start, which tasks can run in parallel, and who receives each result.

Given the same inputs and agent decisions, OMAR schedules the same tasks and routes results to the same recipients. Independent tasks can finish in either order. Model responses and tool actions can still vary.

## Features

- 📜 **Define the handoffs.** Describe the work in Mission Control and review the diagram before you start. The underlying [`.omar` program](lang/spec.md) specifies which inputs trigger each task and which outputs it can write.

- 🔎 **Verify workflow rules.** Formal verification checks whether a rule holds across every run the workflow model allows. In [ReviewFlow](https://omar.rs/#verification), OMAR proves that the final answer requires the reviewer’s feedback. You still judge the quality of that feedback.

- 🤝 **Choose an agent for each role.** Use one [backend](#supported-agent-backends) for several roles or mix agents and models. For example, Claude Code can draft a report and Codex can check it against your sources.

- 🧠 **Request human review.** Send a draft to Mission Control and make the next task wait for your response.

- 🪆 **Reuse teams.** Define a review team once. Run two copies in parallel so one checks the figures in a report while the other checks the sources.

- 🛠️ **Inspect a run.** Open the trace in Mission Control to see what each agent received, what it returned, and how long it took. You can also open a running agent’s terminal from the diagram or through `tmux`.

- ⏯️ **Pause and resume.** Pause at a checkpoint and continue later without restarting the workflow. Closing your browser leaves the session running.

## Installation

### Prerequisites

- tmux 3.0+
- Git (for team-instance workspaces and file snapshots)
- Rust 1.89+
- GNU Make
- Node.js 22.13+ (to build Mission Control, which `make build` embeds)
- [elan](https://github.com/leanprover/elan) (to build `omarc`, which `make install` installs alongside `omar`)
- One or more coding agents [listed here](#supported-agent-backends).

### One-liner (recommended)

```bash
curl -fsSL https://omar.rs/install.sh | sh
```

Installs all binaries to `/usr/local/bin`.

### Homebrew

```bash
brew install omar-os/omar/omar
```

### Build from source

Requires Rust 1.89+, GNU Make, and elan.

```bash
git clone https://github.com/omar-os/omar.git
cd omar && make install
```

## Quick Start

A session is a background OMAR server; detaching the terminal UI with `z` or
closing the browser leaves agents running, while `omar down` pauses workflows
safely and stops the session.

### Mission Control (web)

#### Step 1: Launch Mission Control

```bash
$ omar up -s dev
$ omar attach -s dev --web
```

Starts an independent background runtime, then opens its web UI. Closing the
browser leaves the runtime and its topologies running.
`omar --help` lists the session commands.

#### Step 2: Describe a workflow

Type what the team should do. For example:

> Create a team that drafts and reviews a technical design. Use Claude Code to
> write a proposal from my brief, then pass it to Codex to review the tradeoffs
> and missing requirements. Send both the proposal and review to me for a final
> decision in Mission Control.

The assistant drafts an OMAR program and shows you the team diagram it compiles
to. Inspect the roles and handoffs, then press **Confirm deploy** to start the
workflow. The diagram goes live as agents work and pass results between steps.
This example requires both Claude Code and Codex to be installed and configured.

Stop the session with `omar down -s dev`.

### Terminal UI

Note: The terminal UI does not yet implement the deterministic model in the mission control.

#### Step 1: Start a session and attach the terminal UI

```bash
$ omar up --tui
```

Or attach to a running session with `omar attach -s <session> --tui`. `z`
detaches and the runtime keeps every workload running; `Q` stops the session.
`D` asks for confirmation, then deletes the selected EA and its agents. The
runtime and other EAs keep running; the final EA cannot be deleted. Detach
terminals attached to that EA's agents before confirming deletion.

Go [here](#supported-agent-backends) to see how to launch with specific agent backends.

#### Step 2: Tell the Executive Assistant (EA) to run a test prompt.

Copy the following into the EA window:
```
Run https://github.com/omar-os/omar/blob/main/prompts/tests/project-factory.md
```

You should see agents being spawned by the EA.

Tip: Use `↑↓←→` to cycle through agents at the current level. Use `Tab` to drill into a deeper level. Use `Shift+Tab` to back out.

#### Step 3: Shutdown the project.

Go back to the EA and type in:
```
Shutdown the test project and its agents.
```

Press `Q` and confirm to stop the session.

## Session commands

| Command | What it does |
|---------|--------------|
| `omar up -s dev` | Start a background session, or restart the stopped session named `dev`. |
| `omar up --port 34223` | Pick the session's port. Always on 127.0.0.1; reach it remotely through an SSH tunnel. Kept across restarts. |
| `omar up --view-address 0.0.0.0:8080` | Also serve a read-only Mission Control: conversations, live diagram, terminals; no writes, no credential. IP picks who can watch: `127.0.0.1` this machine, one of its IPs (e.g. `10.0.1.5`) whoever reaches that IP, `0.0.0.0` every interface. |
| `omar attach -s dev --web` | Open Mission Control for that session. Use `--tui` for the terminal UI. |
| `omar down -s dev` | Pause it; `omar up -s dev` resumes it. |
| `omar rm -s dev` | Delete it and all its state (cannot be undone). |

Closing the browser or detaching leaves the session running. Use `omar --help`
for more commands and `omar <command> --help` for options.

## Supported Agent Backends

| Backend | How to launch |
|---------|---------------|
| [Claude Code](https://docs.anthropic.com/en/docs/agents-and-tools/claude-code/overview) | `omar -a claude up` (default) |
| [Codex CLI](https://developers.openai.com/codex/cli) | `omar -a codex up` |
| [Cursor CLI](https://cursor.com/cli) | `omar -a cursor up` |
| [Opencode](https://github.com/anomalyco/opencode) | `omar -a opencode up` |
| [Google Antigravity CLI](https://antigravity.google/product/antigravity-cli) | `omar -a agy up` |
| [Pi](https://pi.dev) | `omar -a pi up` |

Each `omar -a <backend> up` starts a new independent session. Add `-s dev`
to name it, and `--web` or `--tui` to open a client immediately.

## License

BSD 3-Clause

## Contributors

Thanks to all of our amazing contributors!

<a href="https://github.com/omar-os/omar/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=omar-os/omar" />
</a>

---

OMAR is made with ❤️ in Berkeley, CA.
