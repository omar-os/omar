# OMAR Language Specification

Status: draft  
Implementation language: Lean 4  
Source extension: `.omar`

## 1. Purpose

OMAR is a declarative language for agent systems. A program defines agents,
typed ports, and tasks. The language controls topology startup,
teardown, and mutation. A deterministic runtime coordinates the running system.
AI is used only inside tasks, never for orchestration.

## 2. Syntax

```ebnf
program     = { team }, main ;

team        = "team", identifier, [ "(", [ params ], ")" ],
                                  [ "[", [ agents ], "]" ],
              "{", { declaration }, "}" ;
params      = param, { ",", param } ;
param       = identifier, ":", type ;
agents      = agent, { ",", agent } ;
agent       = identifier, ":", backend, [ "(", option, ")" ], [ "per", lifetime ] ;
backend     = identifier ;
option      = "model", "=", string ;
lifetime    = "task" | "tag" | natural, ( "task" | "tasks" | "tag" | "tags" ) ;

main        = "main", [ identifier ], "{", { instance | wiring }, "}" ;
wiring      = qualified, "->", qualified, [ "after", delay ] ;

declaration = input | output | action | timer | state | context | env
            | instance | connection | task | reaction | setup | ";" ;
input       = "input", identifier, ":", type ;
output      = "output", identifier, ":", type ;
action      = "action", identifier, [ fixed-delay ], [ ":", type ]
            | "physical", "action", identifier, [ fixed-delay ], [ ":", type ],
              [ "from", source, { ",", source } ] ;
fixed-delay = "(", "delay", "=", delay, ")" ;
source      = identifier, "(", [ source-arg, { ",", source-arg } ], ")" ;
source-arg  = string | identifier ;
timer       = "timer", identifier, "(", delay, ",", delay, ")" ;
state       = "state", identifier, ":", type, "=", literal ;
context     = "context", identifier, "(", identifier, { ",", identifier }, ")",
              [ string ] ;
env         = "env", identifier, "(", identifier, { ",", identifier }, ")",
              "=", ( string | "vault", "(", string, ")" ) ;
instance    = identifier, "=", identifier, "(", [ args ], ")" ;
args        = literal, { ",", literal } ;
literal     = natural | string | boolean ;
boolean     = "true" | "false" ;
connection  = endpoint, "->", endpoint, [ "after", delay ] ;
endpoint    = identifier | qualified ;
qualified   = identifier, ".", identifier ;

setup       = "setup", bash-block ;
task        = "task", identifier, "(", [ triggers ], ")",
              "->", effects, string, [ task-clauses ] ;
reaction    = "reaction", "(", [ triggers ], ")", "->", effects,
              code-body, [ deadline ] ;
code-body   = "{=", [ "rust" ], rust, "=}" ;
bash-block  = "{=bash", bash, "=}" ;
task-clauses = check, [ deadline ] | deadline, [ check ] ;
deadline    = "within", "(", duration, ")", code-body ;
check       = "check", bash-block ;
delay       = duration | "0" ;
duration    = natural, unit ;
unit        = "ns" | "us" | "ms" | "s" | "sec" | "min" | "h" | "hr" ;
triggers    = endpoint, { ",", endpoint } ;

effects     = effect-list | "(", effect-list, ")" ;
effect-list = effect, { ",", effect } ;
effect      = atom, [ "?" ]
            | "(", atom, { "|", atom }, ")", [ "?" ] ;
atom        = endpoint, [ "=", literal ] ;

type        = "bool" | "int" | "float" | "string" | "path" | "bytes"
            | "list", "<", type, ">"
            | "option", "<", type, ">" ;
natural     = digit, { digit } ;
```

Identifiers are case-sensitive. `//` starts a line comment and `/* ... */`
delimits a block comment.

Neither end of a `connection` or `wiring` is an action (§2.2): connections
link ports, and only reactions schedule actions.

A string is `"…"`, where `\"` and `\\` are the only escapes, or `"""…"""`,
which has none and ends at the next `"""`. A `"""` string is written indented
with the code around it, and means the text without that indentation: a line
break straight after the opening quotes and a blank last line before the
closing ones are dropped, and so is the leading whitespace every non-blank
line shares. It goes wherever a string does, a prompt included.

A code block is `{= … =}`. `rust` or `bash` may follow `{=` with no space, then
a space or line break, as a Markdown fence names its language. `rust` is the
default; those two are the only names, and anything else after `{=` is Rust
code (`{=let x = 1; … =}`). Reaction bodies and deadline handlers are Rust; a
`check` and a `setup` are bash, so a misspelled tag on one is rejected there.
A bash block is read verbatim up to the first `=}`, so a script cannot contain
one (write `${x:-}`, not `${x:=}`). It loses the indentation its lines share,
as a `"""` string does, and its trailing whitespace.

### 2.1 Teams, agents and main

A team is a reusable unit. Its parameters go in `()`, its agents in `[]`, and
both lists are optional — `team Name { ... }` is a team with neither.

Declaring a team creates nothing; `main` instantiates. A program is the teams
plus the `main` that uses them:

```omar
team Node(idx : int)[agent : Codex]
{
    input token : int
    output out : int

    task agent(token) -> out "You are node $(idx). Token: $(token)"
}

main Relay {
    n1 = Node(1)
    n2 = Node(2)

    n1.out -> n2.token
}
```

A parameter is read back in a prompt as `$(idx)`, the same spelling a trigger
uses.

An agent's backend names what answers its reactions: `Claude` (or
`ClaudeCode`), `Codex`, `Cursor`, `OpenCode`, `Pi`, `Agy` (or `Antigravity`),
`Jev`, `Stub`, `Web`, or `MuseApp` (Meta's Muse App, answering through
`omar muse-app`). The
compiler takes any identifier here; an unknown one compiles and fails when the
runtime tries to start it, unless the agent has a lifetime (below). Case
does not matter.

An agent may name its lifetime with `per`: `reviewer: Codex per task` starts a
fresh conversation for every invocation, `per tag` for each tag in which the
agent runs, and `per 10 tags` or `per 5 tasks` after that many. Without `per`,
an agent keeps one conversation for the whole run. Only the conversation is
reset; the instance's workspace and state remain. A reset happens between
invocations, never during one, and counts only the tags in which the agent
itself is invoked, so the activity of other teams does not shorten its
lifetime. A tag is a timestamp and a microstep, so a loop through `after 0`
reaches a new tag on every pass.

```omar
team Foo[coder : Claude, reviewer : Codex per tag]
{
    input brief : string
    action draft : string
    output report : string

    task coder(brief) -> draft "Draft $(brief) into draft.md."
    task reviewer(draft) -> report "Review draft.md and report."
}

main Lead {
    foo = Foo()
}
```

`per task` and `per tag` are `per 1 task` and `per 1 tag`; the count is a
positive integer (`per 0 tags` is refused) and `task`/`tasks`, `tag`/`tags`
are interchangeable after any count. The lifetime follows the backend.

A window is one worker and one conversation, serving the invocations of one
lifetime. The agent's first invocation starts a worker and a new conversation.
Later invocations that fall in the same window, by the agent's own count of
tasks or of tags, are delivered to that same worker, still running between
them. The first invocation outside the window stops the worker and starts the
next; the stop waits for that invocation, never interrupts one. Two
invocations of an agent in one tag run one after another, in declaration
order, so the second finds in the conversation what the first left. A window
whose tasks are used up (`per task`, or the last of `per 5 tasks`) is stopped
right after its last invocation, before that invocation's effects are
released. A run that is paused, stopped, resumed or rolled back ends every
window: a conversation cannot be rolled back, so a resumed run starts new
ones. Changing an agent's `per` in a mutation replaces the agent, like a
change of backend.

Within a window, a task is a message to the same worker as ever. What carries
over from window to window is what was written down: the workspace is the
same, so `draft.md` written in one is there in the next. Nothing of an earlier
window is put in front of a later one: no transcript, no summary.

The runtime makes sure of it rather than assuming it:

- the compiler refuses an agent with a lifetime whose backend cannot promise
  a fresh conversation, or that it does not know, before it writes any
  bytecode or mutation plan, and names the backends that can:

  ```text
  agent 'step' resets its conversation (per tag), but backend 'Web' cannot
  start a fresh conversation; supported: claude, codex, opencode, pi, jev,
  stub
  ```

  The runtime refuses it again before the run starts, so bytecode from
  anywhere else cannot get one through. `Web` is always refused: its client
  is no process OMAR starts, so nothing can show its context is new. `Agy`
  (or `Antigravity`) is refused too: its system prompt points every new
  conversation at earlier conversations' transcripts, and its Knowledge Items
  and conversation search reach them, with no switch for any of it, so a new
  conversation id is not a new context. `Claude`, `Codex`,
  `OpenCode`, `Pi`, `Stub` and `Jev` can today;
- the runtime checks the conversation a worker reports before delivering
  anything to a window's first invocation. Where the backend is told the id of the new conversation to open
  (`Claude`, by `--session-id`, with auto memory, and the team and subagent
  memory it gates, off, and org memory off, since all of them outlive the
  conversation; `Pi`, by `--no-session --session-id`, an
  in-memory conversation that reads nothing from disk; `OpenCode`, created
  through its `/api/session`, which needs an opencode that has it, only once
  the server has no session of that id, and taken only while it holds no
  message and the server is the worker's own; `Stub`, in its launch context), the worker must report exactly
  that id. Where the backend mints its own (`Codex`, which takes
  no id), the id must be non-empty, never reported by an earlier
  attempt of the deployment (those recorded in `attempts.jsonl` included), and
  pass whatever proof the backend has that the conversation is new. A `Codex`
  attempt starts an app-server of its own with memories off, never resumes,
  and never falls back to the exec runner; its thread must be the server's
  only loaded one, not forked, no subagent's, hold no message, and be created
  after the attempt began. `Cursor` and `Antigravity` are refused: each saves
  earlier conversations' transcripts where a new one finds them, with no
  switch to stop it;
- every later invocation in a window is delivered to the same worker, and the
  conversation it reports, by the same means, must be the one it started with,
  both before the invocation is delivered and before its writes are released.
  A worker that moved to another conversation fails the invocation, its writes
  refused, and the window ends;
- a worker that cannot be started, or whose conversation fails the check, fails
  the invocation, and is stopped without being handed it. There is no falling
  back to a worker that has one;
- the window's worker is the only caller that may answer its invocations:
  its calls carry a key that only its own files hold, never recorded, and
  those files are removed when it stops, so a worker left from an earlier
  window of the same agent is refused;
- when a window ends (because an invocation fell outside it, the run ended or
  its last task was served, or an invocation in it failed or expired), the
  worker's processes are stopped and seen gone, before the effects of the
  invocation that ended it are released downstream: its
  process tree, and whatever it left running outside it, found by the
  session it was started in and by an `OMAR_ATTEMPT` variable in its
  environment. macOS hides the environment of its own binaries, the shells
  among them, so there a process is also found by having its working
  directory, or a file open, in the instance's workspace, if it started
  during the attempt and is no process of the runtime's or of another live
  worker's (their trees and sessions). Not found: a process that starts a
  session of its own and clears its environment (on macOS: or is one of its
  binaries) and holds nothing in the workspace when the worker is stopped,
  say one that writes there later by its full path. If the stop cannot be
  confirmed in time, or what is left cannot be listed, the invocation fails
  with the effects withheld. Between invocations in a window the worker is
  idle, not stopped, and its effects are released as each invocation
  completes.
  A worker that exits while idle fails the next invocation in its window (its
  conversation cannot be checked), and the run; it is not replaced silently.

`Jev` starts no worker and has no conversation, so there is nothing to check
or stop: every invocation is one request built from that invocation's
triggers and prompt alone, sent by a process of its own that has exited
before the answer is used. Its lifetime changes nothing it does, and it
records no attempts.

Each window is recorded in `attempts.jsonl` in the run's directory, as it
starts, once its conversation is checked, after each invocation it serves, and
as it ends; the last line of an `attempt_id` is its record: `run`,
`logical_agent`, `attempt_id`, `backend`, `native_session_id` (what the worker
reported, refused or not), `verification` (`chosen` or `reported`, the form of
the check), `lifetime` (`{"unit": "tag", "count": 1}`), `invocations` (each
with its `invocation_id`, `reaction` and `tag`), `outcome` (`open`, `completed`,
`failed` or `refused`) and `cleanup_status`. A minted id that cannot be
recorded fails the window: the next run's check reads it from there.
Mission Control draws an agent that resets its conversation with a dashed
card and its lifetime, and shows a step the windows that served it.

An agent's model is the model its worker runs, in place of the CLI's own
default: `coder : Claude(model = "claude-haiku-5-5") per tag`. It goes
before `per`, applies to every worker launch, including those of each new
window, and without `model` the launch is what it always was. The name is passed to the backend in
its own flag, as written: `--model` for Claude, Cursor, Agy and Pi (Pi also
takes `provider/model`), `-m` for Codex, `--model provider/model` for
OpenCode (also written as its config `model`, which prompts OMAR posts over
HTTP follow), and the request's `model` for Jev. The name must be non-empty,
use only letters, digits and `. _ : / @ + - [ ]`, and not start with `-`. `Web`
and `Stub` have no model to name: the compiler refuses them, and an unknown
backend, before it writes any bytecode or mutation plan, naming the backends
that can. The runtime refuses it again. Mission Control adds the model to the
agent's label.

Anything else after the backend or `per` is refused: `Claude per`,
`Claude per week`, `Claude per 5`, `Claude per 0 tasks`, `Claude()`,
`Claude(scope = invocation)`, `Claude(model = sonnet)` (not a string),
`Claude(model = "a b")`, `Claude per tag(model = "x")`, `Web per tag` and
`Web(model = "x")` do not compile.

An argument is an int or a string literal, and nothing else — there are no
expressions. `main` may be named or bare; the name identifies the run, and a
runtime allows only one run of a given name at a time. A program without a
`main` does not compile.

Wiring in `main` is `instance.port -> instance.port`. Both sides must be
qualified, because in `main` there is nothing else for a bare name to mean.

A team may also instantiate a team, so teams nest:

```omar
team Stage(role : string)[worker : Codex]
{
    input inp : string
    output out : string

    task worker(inp) -> out "You are the $(role) stage. Got $(inp)."
}

team Pipeline[reporter : Codex]
{
    input brief : string
    output summary : string

    draft = Stage("draft");
    refine = Stage("refine");

    brief -> draft.inp
    draft.out -> refine.inp

    task reporter(refine.out) -> summary "Report $(refine.out)."
}

main Nest {
    run = Pipeline()
}
```

Inside a team, what it instantiated is reached as `instance.port` — the same
spelling `main` uses. A reaction may trigger on a contained instance's
*output* (`reporter(refine.out)`), which is how a team observes what it
contains; to send data the other way, connect to the contained input
(`brief -> draft.inp`) or write it in an effect (`task a(x) -> draft.inp`).
A bare name is this team's own port. From outside,
reach a nested port by its full path: `run.draft.out`.

A `;` may separate declarations in a team body and means nothing else. It is
not accepted in `main`.

### 2.2 Declarations

- `input` is a typed external entry point.
- `output` is a typed externally observable result.
- `action` is a typed internal port.
- An action without a type is a signal carrying no value.
- `action a(delay=2ms) : int` gives `a` a fixed logical delay of two
  milliseconds.
- `physical action a : string` is an action only the outside writes, tagged when
  its event arrives. `from Webhook("review-button")` after it also admits
  callers without access to OMAR (§4.4).
- `a -> b` copies each value present on `a` to `b` at the same tag. A plain
  connection costs nothing, so a reaction reading `b` sees the value in the tag
  it was written.
- A connection never has an action at either end: connections link ports,
  and only a reaction schedules an action, as in Lingua Franca. The compiler
  refuses each case and says how to fix it:
  - from an action to a port: the reaction that sets the action writes the
    port itself (`task a(x) -> inner.brief`, not `task a(x) -> relay` and
    `relay -> inner.brief`);
  - from an output to an action: an output is a value at its tag for whoever
    reads it. To react to a contained instance's output, trigger on it
    (`reaction(gateway.ready) -> spec {= ... =}`,
    `task reporter(gui.ready) -> report`); for the team's own output, set the
    action where the output is written (`task a(x) -> out, next`);
  - from an action or input to an action: the reaction writes the action
    itself (`reaction(fix) -> (rework | escalated)`, not
    `-> (retry | escalated)` and `retry -> rework after 0`). An action written
    with no fixed delay already lands one microstep later (§4); for a longer
    delay, give the action one (`action rework(delay=3s)`) or connect ports
    with `after`.
- `a -> b after 0` copies it one microstep later. No time passes, but the tag
  moves, which is what lets a cycle close.
- `a -> b after 3s` copies it three seconds later.
- `timer t(1s, 500ms)` fires at one second and every five hundred milliseconds
  after that. A period of `0` fires once, at the offset.
- `task agent(a, b)` declares a task for `agent`, triggered when port `a`
  or port `b` is present. If both are present at the same tag, the task is
  invoked once with both values.

A contiguous block of line comments immediately above a task or reaction may
contain `// @title <text>` and `// @desc <text>`; above a physical action,
`// @title` only, which Mission Control calls it by. Each is independently
optional, including in assistant proposals. Subsequent comment lines continue
a description until another tag or the end of the block. Values are literal,
trimmed, nonempty, and limited to 80 and 1200 characters respectively.
Unknown and duplicate tags are errors. An unattached annotation emits a warning.
The diagram reads the resulting bytecode fields `title` and `description`.

The task's prompt is delivered to the agent. `$(name)` interpolates a trigger
value or a state of the task's own team, and may reference nothing else: the
compiler rejects any other name. If a declared trigger is not present in an
invocation, its interpolation expands to `<absent>`.

- `reaction(a, b) -> effects {= ... =}` declares a reaction that runs Rust
  instead of asking an agent, so it names none. Inside the body each trigger
  is an `Option<T>` local (`None` when absent), each effect an `Option<T>`
  local starting `None`; whatever is `Some` when the body ends is written. A
  team parameter binds as an immutable local of its own type, named plainly:
  a body writes `idx`, not `$(idx)`, and assigning to it does not compile,
  because the argument is the instantiation's to choose. The bodies of a
  program are compiled once, std only, no dependencies, so running a program
  with one needs cargo; a program of prompts never invokes it. The generated
  crate and the bytecode are written to `src-gen/<program>/` beside the
  program — next to `src/` when the program is in one — and an unchanged
  program is not rebuilt.
- `setup {=bash … =}` is a bash script run in each instance's workspace before
  any agent of the run launches, so what it writes (an agent's hooks, skills,
  config) is there when the agent starts. It runs once per instance per run,
  with `bash -euo pipefail -c`, so a failing line fails it, in the instance's
  worktree, in the environment a worker gets
  (`OMAR_WORKTREE`, `OMAR_TEMP`, `TMPDIR`), with no time limit, and its
  descendants are killed when it ends. Exit 0 continues; anything else fails
  the run before any agent launches, with the script's output tail. Its output and exit are kept in the run directory's `setup/`. A team
  has at most one, and it is not empty; put every step in the one script. A
  resumed run does not rerun it, since its files are restored; an instance a
  mutation adds or replaces does run it. For a Codex agent in such an instance
  OMAR also trusts the workspace and its hooks, so `.codex/hooks.json` loads.
- `shutdown` is a trigger every team has without declaring it, and no team
  may declare a name of its own by it. It fires once, at the run's last tag,
  carrying that tag's timestamp. A body calls `request_stop()` to end the run:
  the tag finishes, anything queued after it is dropped, and `shutdown` fires
  one microstep later. A run that runs out of events fires it too. A body that
  panics fails the run, so `assert!` in a `shutdown` reaction is a verdict:

  ```omar
  team Smoke {
      input result : string
      state seen : bool = false
      timer deadline(10min, 0)
      reaction(result) -> {= self.seen = true; request_stop(); =}
      reaction(deadline) -> {= request_stop(); =}
      reaction(shutdown) -> {= assert!(self.seen, "no result by the deadline"); =}
  }

  main { smoke = Smoke() }
  ```

  An operator's `omar stop` ends a run without `shutdown`.
- `state round : int = 0` declares a value a reaction reads and writes as
  `self.round`. It starts at the literal and keeps its last value from one
  invocation to the next. Types are `int`, `bool`, `string`, so the value a
  run ends with can be kept in the deployment record and shown. Reactions of
  the same instance run in declaration order at a tag, whether or not it
  declares state.

  Every task of the instance reads and writes its state too, with nothing to
  declare: `$(round)` in a prompt is the value when the invocation starts —
  including what a reaction declared before it wrote at the same tag — and
  `omar_set_state` sets it (§4.2). Since the instance's reactions run one at a
  time, no two hold its state at once. State is the instance's own: a nested
  team's is out of reach, and data crosses instances only through ports.
- `context notes(planner, coder) """Keep decisions; drop what is resolved."""`
  declares state the listed agents keep together without their prompts saying
  so: a `string`, starting empty. Each task of a listed agent is invoked with
  the context — the directive if the program gave one (`null` if not), and
  what it holds now — in the invocation itself, beside its triggers (§4.2);
  the prompt is the program's own. The task must then either set the full
  updated text with `omar_set_state`, or say it leaves it as it was with
  `omar_complete(task_id, keep: ["notes"])`: completion is refused until every
  context it shares is one or the other. Without a directive the name is the
  only hint, so name it for what it holds.

  The write commits with the task, like any state write (§4.2): the next task
  that shares it starts from it, at the same tag if declared later, and a task
  that expires or fails leaves it as it was. It is not an effect, so no
  contract names it. A write over 16 KiB is refused, with the agent told to
  condense it: it is handed whole to every task that shares it.

  The listed names must be agents of the team, each once, and none a `Web`
  agent: Mission Control's panel cannot yet show a context or set or keep one,
  so its every completion would be refused. Otherwise a context
  is the team's state like any other: a task of an unlisted agent may read
  `$(notes)` and set it, and a body reads `self.notes`. Changing its
  declaration in a mutation (§5.1) declares it again, empty.

- `env STRIPE_KEY(coder) = vault("stripe/api_key")` sets the environment
  variable `STRIPE_KEY` of the listed agents to the vault entry
  `stripe/api_key` (`omar secret set stripe/api_key` stores it);
  `env MODE(coder, reviewer) = "test"` sets `MODE` to a literal. OMAR sets
  them when it starts the agent's process, as environment variables only:
  never on a command line, never in a file.

  ```omar
  team Payments[coder : Claude, reviewer : Codex] {
      input request : string
      action change : string
      output verdict : string
      env STRIPE_KEY(coder) = vault("stripe/api_key")
      env STRIPE_MODE(coder, reviewer) = "test"
      task coder(request) -> change "Implement $(request) against Stripe's test mode."
      task reviewer(change) -> verdict "Review $(change)."
  }

  main { pay = Payments() }
  ```

  An agent gets only what its own team's `env` lines list it for: by default
  nothing, and a nested or sibling team's grants never reach it. The listed
  names must be agents of the team, each once and none a `Web` agent (it has
  no process), and one agent gets a name once. The name is an environment variable name (letters, digits, `_`, not
  starting with a digit), and not one that steers the process rather than
  hands it data: `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `PWD`, `OLDPWD`,
  `TERM`, `TMPDIR`, `IFS`, `ENV`, `BASH_ENV`, `CDPATH`, `PROMPT_COMMAND`,
  `SHELLOPTS`, `BASHOPTS`, `PS4`, `NODE_OPTIONS`, `NODE_PATH`, `SSH_AUTH_SOCK`,
  or a name starting `LD_`, `DYLD_`, `OMAR_`, `TMUX`, `BASH_FUNC_` or `XDG_`.
  A vault name is one the vault takes, and not OMAR's own: `omar/…`,
  `slack/…`, `backends/…` and `webhooks/…` (§4.4) are never granted. A literal that starts like a
  well-known credential (`sk_live_`, `sk-ant-`, `ghp_`, `github_pat_`,
  `xoxb-`, `AKIA`, …) compiles with a warning to keep it in the vault: a
  literal is part of the source, which anyone who reads the program sees.

  Bytecode carries the vault entry's name, never its value. A run whose
  program reads the vault needs it unlocked: signing in to Mission Control
  unlocks it, and `omar run` from a terminal asks for the password if it is
  locked (without a terminal it refuses: run `omar unlock` first). A missing
  entry, or no password set at all, refuses the run before any agent starts,
  naming each entry and `omar secret set NAME`. A value read from the vault
  is shown as `[secret NAME]` in terminal captures, the run's logs and trace,
  and everything Mission Control shows; a literal is not.

  Each agent also gets its own backend's sign-in, with no `env` line: the
  backend's API key when the vault holds one (`backends/<backend>`, set as
  the backend's usual variable, e.g. `ANTHROPIC_API_KEY` for Claude), else
  the CLI's own login as before. On the host OMAR removes the other backends'
  key variables from an agent's environment unless a grant names one. In a
  sandbox the backend's key goes through sbx's proxy as before, and the
  agent's environment is the sandbox's own plus its grants.

  On the host a grant controls only what OMAR injects into an agent. Agents
  run as one Unix user, so one can still read another process's environment
  or a CLI's login files; isolation holds only in the sandbox.

### 2.3 Effect contracts

The expression after `->` declares the ports a reaction may set:

```omar
-> result
-> result, log?
-> (continue_work | accepted = false)
-> inner.brief
```

- `a, b` requires both effects. `(a, b)`, with the whole list in brackets, is
  the same.
- `(a | b)` requires exactly one effect.
- `a?` makes an effect optional.
- `a = value` supplies a constant effect.
- A bare typed effect requires the agent to set a value.
- A bare untyped action emits a signal.

Every trigger must be an input, action, timer or `shutdown`. Every effect must be
an output or action of the team, or `inner.port`, an input of an instance the
team contains directly. The latter lands on that input at the tag the reaction
fired, as a plain connection would, and the operator supplies no value for it;
it is how Lingua Franca's `reaction(t) -> inner.in` writes a contained
reactor's input. A contained instance's outputs, and the ports of instances
nested deeper, are not effects. A connection target must be an output, or an
input of a contained instance or, in `main`, of an instance; neither end of a
connection is an action; its source and target types must match. A port takes at most one incoming connection: it holds
one value per tag, so two would drop one. Give each source its own input and
merge them in a reaction. Values must match their port types.

### 2.4 Deadlines

`within(30s)` bounds how long one invocation may take, measured from when that
invocation starts. Without it an invocation has no deadline: an agent that
stalls is retried (reminded, then restarted) until it answers.

See §2.5: a deadline is a duration like any other, and carries a unit.

`within` follows the prompt or body, and a deadline handler always follows
it, as in Lingua Franca, where the deadline is a reaction's last clause. On a
task, `within` and `check` may come in either order:

```
task reviewer(plan) -> verdict "Review $(plan)." within(10min) {=
    eprintln!("reviewer missed its deadline; deferring");
    verdict = Some("defer".to_string());
=}
```

Once the deadline passes, the invocation is abandoned and its handler runs in
its place: a Rust body with the same names bound as a code reaction over the
same triggers, effects and state (§3), whatever the deadline bounded. Its
writes are what the invocation answers, held to the same contract, so the
handler decides what expiry means:

- write a fallback (and warn on stderr, which goes to the run's log): the tag
  completes with what it wrote;
- `request_stop()`: the run stops at the end of the tag;
- fail, with `panic!` or by leaving a required effect unwritten: the run fails.

A handler may write an enum port; its value is checked against the enum. It
has no deadline of its own.

The handler is required: `within(2h)` alone is a compile error. Expiry is a
decision, and the program says what it is rather than leaving it to be read
off the contract. A handler that writes nothing completes the tag only when
the contract allows silence (`a?`, or no effects); otherwise the run fails.

A body that expires is killed with nothing written, so its instance keeps the
state it held before the invocation; its handler sees that state.

A task may have `check {=bash … =}` after its prompt, before or after its
`within`, each at most once: a bash script its completion must pass (§4.2),
bounded by that deadline wherever it is written. A script
must not be empty, and a code reaction has no completion to check, so it takes
none. `check` stays an ordinary port name; only a block after it makes the
clause.

```
task coder(job) -> impl "Implement the job."
    check {=bash
        npm ci
        cargo test --quiet
    =}
    within(2h) {= panic!("coder took over 2h"); =}
```

### 2.5 Durations

Every span of time in the language is a duration: `after`, a timer's offset and
period, an action's `delay`, and `within`. All are stored as nanoseconds.

A duration must carry a unit — `ns`, `us`, `ms`, `s` (or `sec`), `min`, `h` (or
`hr`). A bare number says nothing about its magnitude, and `3` meaning three
nanoseconds rather than three hours is not something a reader should have to
know from elsewhere.

`m` is rejected as ambiguous: `min` is minutes, `ms` is milliseconds, and the
two differ by one character and five orders of magnitude.

Zero is the one exception. `after 0` names no span of time, so it needs no unit
— though `0ms` is also accepted and means the same thing. It is not the same as
writing no `after` at all: `after 0` buys a microstep, and omitting it buys
nothing. See §4.

A unit binds to the number it touches. `after 3ns` is one duration; `after 3`
followed by a declaration beginning with a word is a delay and then that
declaration, and `3 ns` with a space between is an error rather than a
duration.

## 3. Compiled topology

The compiler produces a canonical topology containing:

```text
team
agents
typed ports
port connections
tasks in declaration order
```

The runtime derives a port-to-reaction subscription index from reaction
triggers. Explicit connections copy values between compatible ports without
invoking an agent.

Prompt definition order is semantically significant. All reactions directly
belonging to the same team instance run sequentially in definition order at a
tag, including reactions on different agents and code reactions. Nested team
instances have their own order and workspace. Independent reactions in different
instances may run in parallel.

For each reaction and port, the compiler computes:

```text
mayWrite(reaction, port)
mustWrite(reaction, port)
```

Optional effects and alternatives may write a port but do not necessarily write
it. `mayWrite` determines scheduling conflicts; `mustWrite` determines whether
a reaction is statically guaranteed to replace an earlier value.

## 4. Tagged runtime

The runtime owns one global event queue ordered by logical tag:

```text
tag = (timestamp, microstep)
event = (tag, flow, port, value)
```

Logical time is a nonnegative integer timestamp in nanoseconds. External inputs
begin at `(0, 0)`. Every hop costs one of three things:

- **Nothing.** An effect written to an `input` or `output` port, and a plain
  connection `a -> b`, land at the tag they were written. The value is readable
  by the rest of that tag.
- **A microstep.** An effect written to `action a` with no fixed delay, and a
  connection written `after 0`, land at `(t, m + 1)`. No time passes.
- **Time.** An effect written to `action a(delay=D)` with `D > 0` lands at
  `(t + D, 0)`, and a connection `a -> b after X` with `X > 0` at `(t + X, 0)`.

This is Lingua Franca's rule: ports do not introduce delays. What a tag decides,
it decides completely.

### 4.0 Fixpoint at a tag

A tag is a moment something is present at. One with no events is not reached:
no reaction can be enabled there, and no connection, output or timer can move,
so announcing it would report an advance that did not happen. A program admitted
with no inputs and no timer therefore passes through no tags at all.

A reaction fires at most once per tag, and only once the presence of every one
of its triggers is decided. Ordering is not something a program asks for; it
follows from the wiring.

Reaction `A` must precede `B` when:

- `A` writes a port that reaches one of `B`'s triggers over hops that cost
  nothing; or
- both write a port in common, and `A` is declared first; or
- both run on the same agent, and `A` is declared first; or
- both belong directly to the same team instance, and `A` is declared first.

Those constraints form a graph. A cycle in it is a **causality loop**: every
reaction on the cycle would have to run before itself, and no order exists. The
runtime rejects such a program before it runs rather than picking an order.
Breaking a loop means saying what it costs to go round — an action, or a
connection written `after 0`.

A program without a loop has a topological order, and the runtime walks it once
per tag:

1. pop every event at the tag;
2. carry each connection whose source is present, instantaneous hops joining
   the tag and the rest going on the queue;
3. take the next group of reactions that need not follow each other, and invoke
   those with a trigger present;
4. wait for that group, then merge its effects — instantaneous ones join the
   tag, so reactions further down read them — and carry connections again;
5. repeat from 3 until the order is exhausted.

The tag is over when nothing further can fire. Its outputs are what its ports
hold then.

### 4.0 Pace

A timestamp is nanoseconds since the run began, and by default the runtime
holds the logical clock against the wall clock: a tag at timestamp `T` does not
execute before `T` has elapsed. A delay is therefore a statement about *when*,
not only about order.

A tag whose moment has already passed — because a reaction took longer than the
gap to the next one — executes immediately rather than being pushed further out.
Being late is not a reason to be later. How late is a separate question, and one
the language does not yet ask.

Microsteps carry no time. Every tag at the same timestamp is due at the same
moment, which is what makes a microstep a step in order rather than in time.

`--fast` runs the same program as quickly as the work allows. Tags, ordering
and outputs are identical; only the waiting is skipped. It is what a test wants
and what a program's meaning must not depend on.

### 4.1 Invocation DAG

The precedence graph of §4.0 is the invocation DAG. It is a property of the
wiring, computed once, and the same at every tag; what changes from tag to tag
is only which of its vertices have a trigger present.

Definition-order edges cannot cycle on their own. Data-dependency edges
(`A` writes what `B` reads) can conflict with that order. The runtime rejects
such a causality loop; use a delayed connection or action to cross a tag boundary.

### 4.2 Agent protocol

Topology agents do not address other agents. Each active invocation receives
scoped MCP tools:

```text
omar_set_port(task_id, port, value)
omar_set_state(task_id, name, value)
omar_complete(task_id, effects?, keep?)
omar_pending()
```

`task_id` is a positive JSON integer identifying one execution, supplied in the
task prompt or by `omar_pending`. Calls match it exactly and are checked against
the calling agent; it is an identifier, not an authentication credential. IDs
increase without reuse during a runtime process. For example:

```json
{"task_id": 7, "port": "answer", "value": "hello"}
```

The invocation's trigger map contains only the declared triggers present at
that tag. An absent trigger is omitted, while a present signal has the JSON
value `null`; this preserves the distinction between absence and a signal.

`omar_set_port`:

- only accepts ports listed in the invocation's effect contract, and refuses
  a state name, pointing at `omar_set_state`;
- validates the value immediately;
- may be called many times; and
- uses last-writer-wins for repeated writes to the same port by that invocation.

`omar_set_state` writes the state of the invocation's own instance, which no
contract lists: any task of the instance may set any of its state. It accepts
no port and no other instance's state, and otherwise follows the same rules:
validated immediately, callable many times, last writer wins. A context
(§2.2) over 16 KiB is refused.

Writes remain private until `omar_complete`. Completion validates the final
port snapshot against the contract, and commits state writes with the effects;
an invocation that expires or fails commits neither. A completion that sets more
than one port of an exclusive group is refused and those writes are dropped, so
the agent can set one and complete again. Calls after completion are rejected.

`omar_complete` may carry the effects itself: `effects` maps port names to
values, each set as `omar_set_port` sets it, before the completion is checked.
One call then finishes a task. A refused value ends the call there, with
nothing completed, so the agent reads the refusal and sends it again.

Codex and Claude agents finish a task without a tool call when their team has
no state and the task no `check` (those kept in the terminal UI always use the
tool): the invocation message asks for a reply that is one JSON object, port
names to values, and OMAR completes the task with it, validated the same way.
One that is refused or does not parse goes back to the agent with the reason,
up to three times in a row. Any other reply leaves the task open.

The invocation message lists the instance's state as it stands, under
`state:`, so an agent knows what it may read and set without its prompt saying.
The contexts the agent shares (§2.2) are on their own line instead, and left
out of `state:`:

```text
contexts: {"t.notes": {"directive": "Keep decisions.", "value": "Use SQLite."}}
```

`omar_complete` refuses an invocation that shares a context until each one has
been set with `omar_set_state` in it, or is named in `keep`; naming anything
else in `keep` is refused too. A refusal is the tool's error, not the run's:
the invocation stays open, and the agent completes it once it has set or kept
what it missed. A panel answering for a `web` agent completes through the same
check.

A task with a `check` has one more step. After the contract holds,
`omar_complete` runs the script with `bash -euo pipefail -c`, so a failing line
fails it, in the instance workspace the agent works in. A check runs with the
worker's environment plus `OMAR_*` (`OMAR_WORKTREE`, `OMAR_TEMP`, `TMPDIR`,
`OMAR_TASK_ID`, `OMAR_REACTION` and `OMAR_EFFECTS`, the path of a JSON file
mapping each port written so far to its value; state is not a port). Stdin is
empty. Exit 0 accepts the completion and releases the writes as above. Any
other exit refuses it: `omar_complete` returns an error holding the script's
stdout and stderr (the last 16 KiB), the invocation stays open, and the writes
stay private and may be changed. The agent fixes the cause and calls
`omar_complete` again, which runs the check again, in the same turn. While the
check runs, `omar_set_port` is rejected, and the agent counts as having
answered: it gets no reminder and is not restarted. The writes released are the
ones the check judged.

A check runs in the agent's workspace, not a copy: what it writes
(`node_modules` from `npm ci`, build output) stays there whether it passes or
refuses, is visible to later reactions, and is captured by workspace snapshots.

The check is bounded by the task's deadline (§2.4), measured from where the
task's own wait starts. One still running then is killed and refuses, saying
the task expired, and the invocation expires like any other. The script's whole
process group is killed however it ends. Each run's start, end, exit code,
output and tag are recorded in the run's `checks.jsonl` and published on the
diagram stream. The check refines when a completion is accepted and never what
it releases to ports, so §8 is unchanged. An agent that answers without calling
`omar_complete` (a direct backend) cannot have a check, and the VM rejects one.

The topology runner owns invocation records in memory. Topology-scoped MCP
processes send authenticated commands to the runner over a loopback connection.
Each active invocation has a completion channel, so `omar_complete` wakes the
waiting reaction executor directly; invocation state is not persisted to or
polled from the filesystem.

If ordered invocations write the same port, the later declared invocation wins
when it actually writes that port. A mandatory effect is guaranteed to replace
the earlier value; an optional effect replaces it only when present.

`omar_pending` lists the invocations addressed to the asking agent that are not
yet complete, each with its prompt, trigger values, permitted effects, and its
instance's state with each variable's type, and the contexts its agent shares
in the same form as the `contexts:` line. It is
scoped to that agent, so it discloses nothing the agent's own reactions were not
already wired to see.

When every invocation at the tag has completed, final snapshots are committed
in DAG order and routed through the subscription index. Agents send and forget;
the runtime performs all downstream delivery.

### 4.3 The `web` backend

An agent declared `[panel : Web]` is answered by a web client rather than a
spawned process. Nothing is started for it: no command is resolved, no pane is
opened, and no readiness is waited on. The agent exists as a name in the
topology and an inbox in the invocation registry.

The name says what answers the reaction, not how the bytes get there. `Codex`
and `ClaudeCode` do not encode their transport either; a `Web` agent's panel may
reach it however it likes, and changing that must not mean editing the program.

A `Web` agent cannot have a lifetime (§2.1): whatever answers it may
remember every earlier invocation, and the runtime cannot tell, so the
compiler refuses `Web per tag`.

Everything after that is unchanged. Its reactions are invoked when their
triggers are present, their prompts are interpolated the same way, and their
writes are checked against the same effect contract. A client answering is a
slow agent, and the runtime does not distinguish them:

- it sees exactly its reaction's trigger values, because that is what any
  invocation carries;
- it may write exactly its reaction's effects, because `omar_set_port` refuses
  anything else;
- it is bound by `within` like any other reaction, and an expired deadline
  runs its handler as in §2.4.

An operator's decision is therefore recorded dataflow rather than a side effect
on the run: it flows through the same completion path as a model's, so a run
with a person in it can be replayed by supplying the recorded writes.

### 4.4 Physical actions

Without one, a run hears from outside only through the inputs it starts with
and the answers of agents it asked. A physical action lets the outside push
events into a run already going, as in Lingua Franca: one long-running program
sees every event, in tag order, with its state across them.

- **Only the outside writes it.** A reaction may trigger on a physical action,
  but neither a reaction nor a connection may write one; the compiler and the
  runtime's verifier reject both. So every event on it came from outside, and
  was tagged one way.
- **Its tag is its arrival.** An event accepted at `P`, the run's logical clock
  then (nanoseconds since the run began, paused time excluded), gets tag
  `(P + D, 0)`, `D` being its `delay` (default 0), as in Lingua Franca. If
  that is not later than the latest tag started, or than the last event on the
  same action, it gets the next microstep after that one instead. So an event
  never lands on or before a tag already started, and events on one action
  keep their arrival order. Events on different actions follow their tags: one
  that arrives later on an action with a shorter delay may come first. An event
  due before a tag the runtime is waiting for runs first.
- **OMAR's API schedules every one**, with or without `from`:
  `omar schedule RUN PORT [VALUE]`, which reads `VALUE` by the action's type as
  `--input` does, and `POST /v1/runs/<run_id>/actions/<port>` with
  `{"value": ...}`, which Mission Control uses. Each value is checked against
  the action's type, and an accepted event answers with its tag. A run not
  executing (starting, paused, stopping, over) accepts none.
- **`from` admits callers without access to OMAR** (below). It does not keep
  the API out: an event on an action `from GitHub(...)` need not have come from
  GitHub, so a program must not take `from` as proof of origin.
- **It keeps the run alive.** A run with a physical action does not end when
  its queue empties; it waits for the outside until `omar stop`.
- **An accepted event is run state.** It is in the queue a checkpoint captures,
  so pause, resume and rollback keep it, and a resumed run tags after every tag
  the paused one started and after the events still queued on the same action.
  A paused run refuses events from the checkpoint the pause takes, which has
  every event accepted before it. A stop refuses them once it is acknowledged;
  accepted ones that have not run by then are dropped, with the rest of the
  queue. A crash loses events accepted since the last checkpoint, as it loses
  any progress since.
- **What a run holds is bounded.** A run may hold 1,000 accepted events it has
  not run yet, and 64 MiB of their values as JSON. Past either, an event is
  refused with `429`, to be sent again later. Events a checkpoint restored
  count, but are kept even over the limits.
- **`--fast`** keeps the same rule. Logical time runs ahead of the wall clock
  there, so most events take the microstep after the latest tag started.
- **Not modelled yet.** The Lean model (§8) has no event from outside, so it
  would prove too much about a physical action; `omarc` refuses to model or
  check properties of a program that has one.

`from` takes one or more sources, separated by commas, the same kind as often
as needed. A source is an identifier with arguments, each a string or a team
parameter of type `string`. As with an agent's backend, the runtime resolves
the identifier, in any letter case, not the compiler; an unknown source or an
argument it does not take refuses the program before the run starts.

- **`Webhook("review-button")`**: any caller that sends the token as
  `Authorization: Bearer <token>`. The request body is the value: text as is
  for `string`, ignored for a signal, otherwise JSON of the action's type. The
  name is one the vault takes, and does not start with `github/` or `webhooks/`.
- **`GitHub("omar-os/omar")`**, on a `string` action: that repository's
  webhook, its name in any letter case. GitHub signs each delivery with the
  token (`X-Hub-Signature-256`). The value is a JSON summary: `event`,
  `delivery`, `action`, `repo`, `pr`, `sha`, `sender`, each present when the
  payload has it. A `ping` is answered, not scheduled. Another repository's
  delivery is refused.

A source's token is a vault entry, `webhooks/review-button` or
`webhooks/github/omar-os/omar` (lower case). `omar secret webhook review-button`
or `omar secret webhook --github omar-os/omar` makes one and prints it once with
the delivery URL; Mission Control's Secrets page does the same. A run whose
vault is locked or lacks the entry does not start. No program, agent or sandbox
gets the token: `env` cannot name a `webhooks/` entry. The token is read at each
delivery, so a new one counts at once.

A source delivers with `POST /hooks/review-button` or
`/hooks/github/omar-os/omar` on the session's address, which
`omar up --url https://...` makes reachable from outside. The URL names the
source, not a workflow or a run, so it is known when the token is made and
stays the same. A delivery goes to every physical action, in every run of the
session executing now, that names the source.

- `202`: `{"events": [{"action": A, "tag": T}, ...]}`; an action whose type
  the value does not fit, or whose run is full, is listed in `refused` instead.
- `400`: the value fits no such action. `403`: signed, but another repository.
- `401`: no such source, or not its token, without saying which.
- `429`: no run took it, and one that hears the source is full (above).
- `503`: nothing is taking events from the source now, or the vault is locked.
  The sender may try again; GitHub does so only by hand (Redeliver).

Two things a program must see to itself:

- **Deliveries are not deduplicated.** The same one sent twice runs twice. Make
  the work idempotent on something stable: for reviews, the repository, PR and
  head SHA.
- **A signature proves where an event came from, not that its content is
  safe.** On a public repository a stranger can open a PR. Treat an event's
  text, and any code fetched because of it, as untrusted data, and do not run
  that code where credentials are within reach. An agent receives its trigger's
  value even if the prompt does not interpolate it.

Example: reviewing every PR in one run. GitHub sends each webhook once, lost
if nothing is listening, so a timer re-reads the open PRs and catches up on
what was missed. The poll is an agent task, so its answer is recorded like any
other write. The event itself goes to a code reaction, not an agent, which
passes on only a PR and its SHA, each once.

```text
team Intake[poller : Codex] {
    // {"event": "pull_request", "pr": 42, "sha": "...", ...}
    physical action pr_event : string from GitHub("omar-os/omar")
    // @title Check open PRs now
    physical action recheck
    timer reconcile(5min, 5min)
    action open_prs : string
    output review : string
    state seen : string = "{}"              // every (pr, sha) already queued

    task poller(reconcile, recheck) -> open_prs within(2min)
    "Run `gh pr list --json number,headRefOid` and set open_prs to its output."

    reaction(pr_event, open_prs) -> review? {=
        // Read only the PR's number and SHA, and check that is what they are.
        // Queue each (pr, sha) not in `seen`; record it there. The review
        // reads the PR as data and runs none of its code.
    =}
}
```

### 4.5 Sparse synchronous execution (direction, not implemented)

§4.0 executes one tag at a time across the whole program: tag `t + 1` starts
only once every reaction at `t` has finished. That is simple and deterministic,
but a ten-minute review at `t` holds up every team, including ones handling
events at later tags that do not depend on it.

The direction is to keep the logical semantics exactly and drop the global
barrier:

- **Each team instance advances its own tag.** The one constraint is that each
  instance sees its inputs in tag order, and what it reads at `t` is exactly
  what the barrier execution would deliver at `t`. Outputs, and the order they
  merge downstream, are then identical to §4.0; only when work physically
  starts and ends differs.
- **Logical execution time gives the slack.** A team states how long its work
  takes logically, with an action or connection delay: an output produced for
  tag `t` lands at `t + D`. Downstream then knows nothing from that team can
  arrive before `t + D`, and may process earlier tags without waiting.
- **Independent work overlaps.** An instance may start tag `t2` while `t1` is
  still running when nothing `t2`'s reactions read (ports, state) can be
  written by `t1`'s unfinished reactions. Two reviews triggered at different
  tags then run concurrently, and their results still merge in tag order.

An instance may process tag `t` once every upstream source's earliest possible
next event is at or after `t`: the source's own tag plus the least delay on
the path, and for a physical action, wall time plus its `delay`. This is the
safe-to-advance rule of Lingua Franca's decentralized coordination, with
Giotto's logical execution time and Edwards's Sparse Synchronous Model as
precedents. Open questions: how state dependencies between tags are declared
or inferred, what a cancelled (superseded) invocation means, and how
checkpoints cut a run whose instances are at different tags. Tracked in #409.

## 5. Topology lifecycle

Components have stable IDs: their qualified names (`n1.agent`, `n1.out`,
`n1.out -> n2.token`). Reactions are named by position in their instance, so
inserting one updates those after it.

### 5.1 Mutation

`omar mutate RUN NEW.omar` (`POST /v1/runs/{id}/mutate`) changes a running or
paused run's program. `NEW.omar` keeps `main`'s name; a renamed `main` is a
different program and is refused.

1. pause: checkpoint at the next tag boundary, agents stopped (a paused run
   skips this);
2. the compiler diffs the old program's source, kept in the resume point
   checkpoint, against the new one into a mutation plan (§6):
   `omarc --diff OLD.omar NEW.omar PLAN.json`;
3. the runtime checks the plan: applied to the old program it must yield
   exactly the new one, or nothing happens;
4. execute it on the checkpoint and publish the result as a `mutation`
   checkpoint, the new resume point;
5. resume (a run that was already paused stays paused).

Executing a plan on a checkpoint:

- matched by name, unchanged components keep their state, files and queued
  events;
- an instance whose team, parent or arguments changed is replaced whole, with
  everything it contains: state from its initial values, a new empty
  workspace;
- an agent whose backend, `per` lifetime or model changed is killed and spawned
  again, so no conversation outlives the lifetime or model it was started under;
- a removed port or timer drops its queued events (reported); a removed
  instance's workspace stays reachable from earlier checkpoints;
- a new timer is armed from the last completed tag: `timer t(1s, …)` first
  fires 1s after it;
- every agent restarts with a fresh conversation, as on any resume.

The checkpoint before a mutation holds the old program, so rolling back to it
undoes the mutation. `--dry-run` prints the plan and changes nothing.

## 6. Bytecode

Bytecode describes topology lifecycle. Runtime event coordination is not
encoded as bytecode instructions.

The user-facing runtime entry point is `omar run <program.omar>`. The runtime
invokes `omarc`, loads and verifies its temporary bytecode output, then removes
that output. JSON bytecode remains an internal compiler/runtime boundary and is
not accepted by the CLI.

```text
BEGIN_PLAN team

DEFINE_TYPE name type [title] [description]
DECLARE_INSTANCE name team parent [setup]
SPAWN_AGENT name backend [lifetime] [model] [env]
DEFINE_PORT kind name type [delay]
DECLARE_TIMER name offset period
DECLARE_STATE name type initial [agents] [directive]
DECLARE_PARAM name type value
CONNECT_PORTS source target [delay]
INSTALL_REACTION id agent triggers effects contract prompt [body] [within] [deadline_handler] [check]

COMMIT_PLAN
```

A program is `BEGIN_PLAN`, declarations, `COMMIT_PLAN`. A mutation plan is
`BEGIN_MUTATION`, removals, then the declarations that are new or changed, then
`COMMIT_PLAN`:

```text
BEGIN_MUTATION team

REMOVE_REACTION id
DISCONNECT_PORTS source target
REMOVE_PARAM name
REMOVE_STATE name
REMOVE_TIMER name
REMOVE_PORT name
KILL_AGENT name
REMOVE_INSTANCE name
REMOVE_TYPE name

UPDATE_REACTION id agent triggers effects contract prompt [body] [within] [deadline_handler] [check]
```

Removals run in the reverse of declaration order. A changed declaration other
than a reaction is removed and declared again; a changed reaction is updated.
A mutation instruction in a program, or a plan whose result is not the new
program, is rejected.

Proved in `lang/Omar/Mutation.lean`, for any choice of what is replaced whole:

- `plan_sound`: executing the plan on the old program's declarations yields
  exactly the new program's;
- `plan_minimal`: a declaration unchanged and not replaced is never touched;
- `emit_sound` / `compiled_plan_sound`: the emitted instructions, run by the
  bytecode semantics (`vm`), do what the plan does.

Trusted, not proved: parsing each program's own instruction JSON back and
printing the plan, and the Rust VM implementing `vm` (it re-checks each plan).

JSON instruction fields are emitted in deterministic order with `op` first.
Port and connection fields are ordered:

```text
op, kind, name, type, delay, physical, sources, title
op, source, target, delay
```

The port `delay` field is omitted when no fixed delay is declared. `physical`
is `true` for a physical action and omitted for every other port, as are its
`sources`, in declaration order, each `{"args": [ARG, ...], "name": NAME}` as
the program spells it with team parameters replaced, and its `title`. An agent's
`lifetime`, `{"unit": "task" | "tag", "count": N}` (`per tag` is
`{"unit": "tag", "count": 1}`), is omitted for a whole-run conversation, and
`model` when none is named. `env` lists what the agent's team grants it, in
declaration order, each `{"name": N, "vault": ID}` or `{"name": N, "value": V}`,
and is omitted when it has none.

A program with a physical action is bytecode version 5: an older runtime
would accept no event, and end the run instead of waiting for one. Otherwise,
a program with an `env` grant is bytecode version 4: an older runtime would
start its agents without what the program grants them. Otherwise, a program
with a deadline handler is bytecode version 3, for the same reason as below: an older runtime would drop the handler and fail or skip a tag the
program said to handle. Otherwise, a program with an agent lifetime is
bytecode version 2; every other program, and every plan that produces one,
stays version 1, byte for byte. A version 1
runtime does not know `lifetime` and would read it as absent, keeping the
conversation the program said to reset; the version is what makes it refuse
the program instead, whether it arrives compiled or in a checkpoint, whose
`program.json` is the bytecode. Version 1 bytecode that carries a `lifetime` is
rejected for the same reason.
Reaction fields are ordered:

```text
op, id, agent, triggers, effects, contract, prompt, body, within, deadline_handler, check
```

`declare_instance` is `op, name, parent, team, setup`; `setup` is the team's
bash script, dedented, and is omitted when it declares none.
`body` is a code reaction's Rust and is omitted for a task; `agent` is empty
for a code reaction. `within` is nanoseconds, and is omitted when the reaction
declares no deadline. `deadline_handler` is the handler's Rust; a reaction with one also has a
`within`, and the compiler emits one with every `within`. Bytecode from before
the handler was required may carry a `within` without one; the VM still runs
it, reading expiry off the contract: one that writing nothing satisfies
completes the tag with no writes, and one requiring an effect fails the run. `check` is the task's
bash script, dedented, omitted when it has none.

The VM verifies the complete plan before performing effects. Unknown
instructions, invalid references, invalid types, or inconsistent contracts are
errors.

## 7. Lean 4 boundary

The compiler core is pure:

```lean
parse          : String -> Except ParseError Syntax
elaborate      : Syntax -> Except TypeError Topology
compile        : Topology -> Except CompileError Bytecode
compileDiff    : Topology -> Topology -> Except CompileError Bytecode
verifyBytecode : Bytecode -> Except VerifyError VerifiedBytecode
```

MCP calls, event persistence, scheduling, and process observation belong to the
Rust runtime, and so does running a team's `setup`: it precedes the first tag
and reads and writes no port, so it is not part of the model §8 reasons about.

Important verification targets are:

- every trigger and effect references a compatible typed port;
- every per-tag scheduling graph is acyclic;
- bytecode never references an undefined component;
- compatible retained agents are never unnecessarily restarted; and
- equal compiler inputs produce equal bytecode.

## 8. Safety properties

A property is a Lean theorem about every run of a program. `Omar/Reactor.lean`
states, as axioms, what every run satisfies: §4's tags and delays, triggers,
timers and `shutdown`, effect contracts, which the runtime enforces before
an invocation completes, and `env` grants: `e.injected a n = some s` only if
the program grants `n` to agent `a` with value `s`, so "OMAR injects
`stripe/api_key` only into `pay.coder`" is a property
(`tests/verification/payments-properties.json`). It speaks of what OMAR
injects, not of what an agent on the host can read (§2.2). Prompts, agents' answers and code bodies are opaque: a
reaction may write anything its contract allows. Axioms that something *must*
happen hold only at tags a run completes; a failure or an operator's stop cuts
the tag it happens at. `valid_exists` proves the axioms consistent.

`omarc --lean prog.omar model.lean` prints the program's model, `topology`.
`omarc --prove prog.omar request.json verdicts.json` checks properties, each as

```lean
theorem name (e : Execution) (hv : Valid topology e) : statement := proof
```

in its own file after the generated model and any shared `lemmas`.
`#omar_verify` (`Omar/Verify.lean`) accepts one only if it is about every run
of `topology`, depends on `e`, names only the program's own ports, reactions
and timers, and uses no axiom beyond `propext`, `Classical.choice` and
`Quot.sound`. `sorry`, `axiom`, `native_decide` and `set_option` are refused
before Lean runs.

## External JSON Schema types

Declare schema imports before teams:

```omar
type Decision from "./schemas/decision.json"
team Review[reviewer : Codex] {
    input request : string
    output decision : Decision
    task reviewer(request) -> decision "Review $(request)"
}
main { review = Review() }
```

The schema file contains `{"type":"string","enum":["approved","needs_revision"]}`.
Paths resolve relative to the input `.omar` file, independent of the compiler's
working directory. Imported schemas are read and validated at compile time and
embedded as canonical string refinements in bytecode; deployment needs no schema
file. `list<Decision>` and `option<Decision>` are supported too. Imports cannot
shadow built-in types or repeat a name. A schema type is for ports: `state` and
team parameters take built-in types only, because the runtime holds them in
nothing else, and the compiler rejects a schema type in either position.

A runtime compiles a program from the text it was sent and stages it on its
own, so the files the program imports have to come with it: `/v1/programs/check`
and `/v1/runs` take a `files` object mapping each import path to its contents,
such as `{"schemas/decision.json": "{\"type\":\"string\",\"enum\":[...]}"}`, and
stage each beside the program. `omar run` fills the map itself, reading each
`type … from "…"` file from beside the program it was given. A path must be
relative and stay inside the program's directory, and may not be the program
file itself. A staged program's own imports are held to the same rule: the
runtime compiles with `omarc --local-imports`, which refuses an absolute path or
one that climbs out of the program's directory, so a program sent over the wire
reads only what came with it, never the host's files. A program whose import is
not supplied fails the check with an error naming the missing file. Mission
Control's editor edits one file and sends no `files` yet, so a program typed
there cannot import; the client API carries the map for callers that have the
files.

Imported schemas support a bounded subset of JSON Schema draft 2020-12 and
draft 7: a single `type` (`object`, `array`, `string`, `integer`, `number`,
`boolean`, or `null`), `enum`, `const`, object `properties` and `required`,
boolean or schema-valued `additionalProperties`, and a single schema in array
`items`. `type` may be omitted, including for `anyOf`, `$ref`, and unconstrained
schemas. `$defs` and local `#/$defs/name` references support nested models,
named enums and recursive models; names use JSON Pointer escaping (`~0`, `~1`).
Other reference forms are rejected. `anyOf` supports unions and nullable fields.
Constraints include array `minItems`, `maxItems`, and `uniqueItems`; string
`minLength`, `maxLength`, and `pattern`; numeric `minimum`, `maximum`,
`exclusiveMinimum`, `exclusiveMaximum`, and `multipleOf`; and object
`minProperties` and `maxProperties`. These keywords must match the declared
type. Counts must be nonnegative integers and `multipleOf` must be positive.
The runtime's existing JSON Schema validator enforces them recursively on
inputs and agent writes before accepting a value. String lengths count Unicode
code points; patterns are not implicitly anchored (use `^` and `$` for a full
match). Malformed regex patterns fail runtime admission before agents start.
Validation does not establish schema satisfiability: contradictory constraints
may admit no values, and agents are not guaranteed to produce a valid result.
Properties are optional unless listed in `required`. Additional object
properties and arbitrary array items are allowed by default, as in JSON Schema.
`title`, `description` and `default` annotations are retained. Defaults do not
insert values, and validation never coerces types. Schema nesting is limited
to 64 levels. Unsupported keywords fail compilation and bytecode admission;
this includes `oneOf`, formats, and tuple schemas.
External schema references are never fetched. Supported Pydantic
`model_json_schema()` exports are imported unchanged, without Python. Custom
Python validators are not represented by JSON Schema and are not executed.

For example, `type Report from "report.json"` may import:

```json
{
  "type": "object",
  "required": ["items"],
  "additionalProperties": false,
  "properties": {
    "items": {
      "type": "array",
      "items": {
        "type": "object",
        "required": ["title", "url"],
        "properties": {
          "title": {"type": "string"},
          "url": {"type": "string"}
        }
      }
    }
  }
}
```

The agent writes an actual JSON object using `omar_set_port`, not a string
containing serialized JSON. CLI inputs for these types are JSON too. The runtime
validates writes before accepting them; a rejected write does not satisfy the
output contract and can be corrected. Required fields and value types are
checked, not truth, URL availability, or publication-date evidence.

Named types remain aliases: connections compare their expanded contract
strings. Rich schemas must have identical canonical JSON (including annotations
and array order); structural subtyping and schema equivalence are not inferred.
`list<Report>` and `option<Report>` work as ordinary wrappers.

Existing string-enum imports retain their original bytecode and bare-text CLI
inputs. They require a nonempty enum of unique strings and retain optional
`$schema`, `title`, and `description` string metadata. Identical enums with the
same value order remain compatible. Agent prompts include each named contract;
worker MCP `omar_complete.effects` schemas also carry the port contracts,
including unambiguous short names. Harnesses can use them to generate tool
arguments. These are static hints for the agent's tasks, not permissions or a
promise of strict token sampling: only the current invocation determines which
ports may be written and which outputs are required. `omar_set_port` remains
available with its generic value schema. Final-response JSON flags and a
separate native-JSON execution mode are not enabled. Runtime validation remains
authoritative even when a client ignores or transforms tool schemas.

Rich-schema ports are not supported by native Rust reaction bodies or deadline
handlers in this version. Use tasks and typed connections to carry these values.

Pi's bridge requests native JSON-schema constrained sampling with
`strict: prefer` when every effect port of the agent uses only schema features
strict providers share and none accepts null. Ports with bounds, patterns,
references, signals or options use ordinary tool calling, as do providers
without strict support. Other harnesses retain their existing MCP behavior.

A Rust code reaction may read an enum port: the value it receives was checked
against the enum when it was written, and the body sees it as a `String`. It
cannot write one, because the generated Rust `String` does not enforce enum
membership; the compiler and the bytecode verifier both reject it. Write such a
port from a task. A code reaction carries scalars only, so a `list` or
`option` port, enum or not, cannot be its trigger or effect; the compiler says
so rather than leaving it to the verifier.

Each import is also emitted as a `define_type` instruction, before the ports,
carrying the name, the expanded type, and the schema's `title` and
`description` when present. A port whose type was written with an imported name
carries that spelling in a `declared` field beside its expanded `type`, such as
`"declared": "list<Decision>"`; the verifier checks that the spelling expands to
the type. The VM checks values against `type` alone. The agent reads the
spelling: an invocation lists its effects as the program declared them, such as
`{"review.out":"Decision"}`, adds a `types` header line mapping each name used
to the type the runtime checks, and describes each named type in prose before
the prompt: the values it admits, then the title and description the schema
gave it. Two imports with identical values are distinct names, and the agent is
told the one the port was declared with.

Pure compiler integrations can use `schemaImports` and
`compileSourceWithSchemas`, supplying `(import path, JSON contents)` entries.
`compileSource` remains filesystem-free and reports missing schema contents.
