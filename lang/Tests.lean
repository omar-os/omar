import Omar.Compiler
import Omar.Mutation
import Omar.Prove
-- Not used here, but every property file imports it, so it must be built.
import Omar.Verify

open Lean
open Omar

def assertEqual [BEq α] [ToString α] (label : String) (actual expected : α) : IO Unit :=
  if actual == expected then pure ()
  else throw (IO.userError s!"{label}: expected {expected}, got {actual}")

/-- Lean core has no substring test on String; splitting is the cheap one. -/
def mentions (haystack needle : String) : Bool := (haystack.splitOn needle).length > 1

structure TopologyCase where
  file : String
  team : String
  agents : Nat
  ports : Nat
  connections : Nat := 0
  reactions : Nat
  states : Nat := 0
  instructions : Nat
  codexOnly : Bool := true

def topologyCases : Array TopologyCase := #[
  { file := "AllTypes.omar", team := "AllTypes", agents := 1, ports := 24,
    connections := 6, reactions := 4, states := 6, instructions := 47 },
  { file := "BusinessLoop.omar", team := "BusinessLoop", agents := 8,
    ports := 21, connections := 1, reactions := 14, states := 1, instructions := 51 },
  -- `main WithinTest` names the program, so the team is not the file stem.
  { file := "DeadlineProbe.omar", team := "WithinTest", agents := 3, ports := 4,
    connections := 1, reactions := 6, states := 1, instructions := 22, codexOnly := false },
  -- Every agent is a Stub, so the shared-backend assertion does not apply.
  { file := "Depths.omar", team := "Depths", agents := 4, ports := 11,
    connections := 5, reactions := 8, states := 1, instructions := 38, codexOnly := false },
  { file := "EffectContracts.omar", team := "EffectContracts", agents := 1, ports := 7,
    connections := 1, reactions := 6, states := 1, instructions := 22 },
  { file := "FanOutFanIn.omar", team := "FanOutFanIn", agents := 4, ports := 6,
    connections := 1, reactions := 7, states := 1, instructions := 25 },
  { file := "HR.omar", team := "HR", agents := 3, ports := 7,
    connections := 1, reactions := 7, states := 1, instructions := 25, codexOnly := false },
  { file := "HRCodex.omar", team := "HRCodex", agents := 3, ports := 7,
    connections := 1, reactions := 7, states := 1, instructions := 25 },
  { file := "OrTriggers.omar", team := "OrTriggers", agents := 3, ports := 6,
    connections := 1, reactions := 6, states := 1, instructions := 23 },
  { file := "OrderedWrites.omar", team := "OrderedWrites", agents := 4, ports := 4,
    connections := 1, reactions := 7, states := 1, instructions := 23 },
  -- A `ClaudeCode` and a `Web`, so the shared backend assertion does not apply.
  { file := "PortManager.omar", team := "WebPanel", agents := 2, ports := 4,
    connections := 2, reactions := 2, instructions := 15, codexOnly := false },
  { file := "Recurrence.omar", team := "Recurrence", agents := 1, ports := 4,
    connections := 1, reactions := 4, states := 1, instructions := 17 },
  -- Three instances of one team, so every count is the team's times three.
  { file := "Ring.omar", team := "Ring", agents := 3, ports := 10,
    connections := 4, reactions := 6, states := 1, instructions := 35 },
  -- Same shape as Ring with the reaction written as code, so no agent at all.
  { file := "RingCode.omar", team := "RingCode", agents := 0, ports := 9,
    connections := 3, reactions := 3, instructions := 23 },
  -- The issue's sketch: a counter kept in state rather than carried in the token.
  { file := "RingLeader.omar", team := "RingLeader", agents := 0, ports := 3,
    connections := 1, reactions := 2, states := 1, instructions := 11 },
  { file := "SameAgentSerial.omar", team := "SameAgentSerial", agents := 2, ports := 5,
    connections := 1, reactions := 6, states := 1, instructions := 21 },
  { file := "SuperdenseTime.omar", team := "SuperdenseTime", agents := 3, ports := 7,
    connections := 2, reactions := 6, states := 2, instructions := 26 },
  -- `main WorldNewsEveryTwoMinutes` names the program; a 2min periodic timer.
  { file := "WorldNews.omar", team := "WorldNewsEveryTwoMinutes", agents := 2, ports := 4,
    connections := 2, reactions := 5, states := 1, instructions := 22 }
]

def testTopology (test : TopologyCase) : IO Unit := do
  let path := s!"../tests/topology/src/{test.file}"
  let source ← IO.FS.readFile path
  let programName := (System.FilePath.mk test.file).fileStem.getD "main"
  let program ← match lex source >>= parse programName with
    | .ok program => pure program
    | .error message => throw (IO.userError s!"{test.file}: {message}")
  assertEqual s!"{test.file} team" program.team test.team
  assertEqual s!"{test.file} agent count" program.agents.size test.agents
  assertEqual s!"{test.file} port count" program.ports.size test.ports
  assertEqual s!"{test.file} connection count" program.connections.size test.connections
  assertEqual s!"{test.file} reaction count" program.reactions.size test.reactions
  assertEqual s!"{test.file} state count" program.states.size test.states
  if test.codexOnly then
    for agent in program.agents do
      assertEqual s!"{test.file} backend for {agent.name}" agent.backend "Codex"
  let bytecode ← match compileSource programName source with
    | .ok bytecode => pure bytecode
    | .error message => throw (IO.userError s!"{test.file}: {message}")
  let secondCompile ← match compileSource programName source with
    | .ok bytecode => pure bytecode
    | .error message => throw (IO.userError s!"{test.file}: {message}")
  assertEqual s!"{test.file} deterministic bytecode" bytecode secondCompile
  match Json.parse bytecode >>= (·.getObjVal? "instructions") with
  | .ok (.arr instructions) =>
      assertEqual s!"{test.file} instruction count" instructions.size test.instructions
  | _ => throw (IO.userError s!"{test.file}: compiler did not emit an instruction array")
  if test.file == "AllTypes.omar" then
    assertEqual "list type" (program.ports.any (·.type == "list<int>")) true
    assertEqual "option type" (program.ports.any (·.type == "option<string>")) true
    assertEqual "nested type" (program.ports.any (·.type == "list<option<int>>")) true
  if test.file == "RingCode.omar" then
    -- A reaction carries a body and no prompt, and a team parameter is
    -- substituted into it just as it is into a prompt.
    for reaction in program.reactions do
      assertEqual "reaction has no prompt" reaction.prompt ""
      assertEqual "reaction has a body" reaction.body.isSome true
      assertEqual "parameter substituted into body"
        (mentions (reaction.body.getD "") "$(idx)") false
    assertEqual "body keeps its braces"
      (program.reactions.all (fun r => mentions (r.body.getD "") "out = Some(token + 1)")) true
  if test.file == "WorldNews.omar" then
    -- `2min` is two minutes of logical time, in nanoseconds, every tick.
    assertEqual "timer period"
      (mentions bytecode "\"name\": \"fetch.tick\", \"offset\": 0, \"period\": 120000000000") true
  if test.file == "RingLeader.omar" then
    -- State is qualified like a port, typed as OMAR's int, and starts at 0.
    let var ← match program.states[0]? with
      | some var => pure var
      | none => throw (IO.userError "RingLeader declares no state")
    assertEqual "state name" var.name "leader.round"
    assertEqual "state type" var.type "int"
    assertEqual "state initial" (var.initial == .int 0) true
    assertEqual "body reaches state through self"
      (program.reactions.any (fun r => mentions (r.body.getD "") "self.round")) true
    assertEqual "declare_state carries the initial value"
      (mentions bytecode "{\"op\": \"declare_state\", \"instance\": \"leader\", \
        \"name\": \"leader.round\", \"type\": \"int\", \"initial\": 0}") true
    -- A body may bound its own worst case, and the deadline reaches the
    -- bytecode in nanoseconds beside the body rather than in place of it.
    assertEqual "reaction keeps its deadline"
      (program.reactions.any (fun r => r.within == some 5000000000)) true
    assertEqual "deadline follows the body in the bytecode"
      (mentions bytecode "\"within\": 5000000000") true
  if test.file == "Ring.omar" then
    -- Instances are structure, not a naming convention: the bytecode says which
    -- container each name belongs to rather than leaving it to be guessed from
    -- the dot.
    -- Three nodes, and the Smoke team that checks the ring.
    assertEqual "one instance per instantiation" program.instances.size 4
    assertEqual "instances name their team"
      ((program.instances.filter (·.name != "smoke")).all (·.team == "Node")) true
    assertEqual "every port belongs to an instance"
      (program.ports.all (fun port => port.instance_ != "")) true
    assertEqual "members are grouped by instance"
      (program.ports.filter (·.instance_ == "n2") |>.size) 3
    -- Instantiation is a renaming: nothing the team declared keeps its bare
    -- name, and each instance's agent is its own.
    assertEqual "instance-qualified agents"
      (program.agents.map (·.name)) #["n1.agent", "n2.agent", "n3.agent"]
    assertEqual "instance-qualified ports"
      (program.ports.any (·.name == "n2.token")) true
    assertEqual "no unqualified port survives"
      (program.ports.any (·.name == "token")) false
    -- The runtime matches these against qualified writes and trigger values,
    -- so a contract or prompt left bare would fail at run time, not compile.
    assertEqual "contract is qualified"
      (program.reactions.any (·.contract == "( n2.out | n2.done )")) true
    assertEqual "prompt port reference is qualified"
      (program.reactions.all (fun reaction => !mentions reaction.prompt "$(token)")) true
    -- Each instance gets its own argument baked into its prompt.
    for index in [1, 2, 3] do
      assertEqual s!"parameter substituted for n{index}"
        (program.reactions.any (fun reaction => mentions reaction.prompt s!"node {index} of")) true
    assertEqual "no parameter reference survives"
      (program.reactions.all (fun reaction => !mentions reaction.prompt "$(idx)")) true
    assertEqual "ring is wired head to tail"
      (program.connections.map fun connection => s!"{connection.source}->{connection.target}")
      #["n1.out->n2.token", "n2.out->n3.token", "n3.out->n1.token", "n1.done->smoke.done"]
  if test.file == "PortManager.omar" then
    -- The backend is the whole point of the sample, and `codexOnly` is off, so
    -- nothing else would check it.
    assertEqual "the panel is answered by a web client"
      (program.agents.any (fun agent => agent.name == "pm.panel" && agent.backend == "Web")) true
    assertEqual "and the gauge is not"
      (program.agents.any (fun agent => agent.name == "gauge.sensor" && agent.backend == "ClaudeCode")) true
    -- What the panel may see and set is the wiring: an input fed by a
    -- connection, and an effect its own reaction declares.
    assertEqual "the panel's input is connected, not dangling"
      (program.connections.any (fun c => c.target == "pm.reading")) true
    assertEqual "the panel may set exactly one port"
      (program.reactions.any (fun r => r.effects == #["pm.setpoint"])) true
    assertEqual "and is bounded while it decides"
      (program.reactions.any (·.within == some 600000000000)) true
    -- The feedback carries a period's delay. Without it the setpoint would
    -- re-trigger the gauge at the next microstep and the pair would spin at one
    -- timestamp forever, with the clock never moving.
    assertEqual "the loop closes over a period, not a microstep"
      (program.connections.any (fun c =>
        c.source == "pm.setpoint" && c.target == "gauge.setpoint" &&
        c.delay == some 30000000000)) true
    assertEqual "and the gauge reads the setpoint back"
      (program.reactions.any (fun r => r.triggers == #["gauge.beat", "gauge.setpoint"])) true
  if test.file == "DeadlineProbe.omar" then
    -- `codexOnly` is off, so the backend is pinned here instead of skipped.
    assertEqual "every agent runs on Claude Code"
      (program.agents.all (·.backend == "ClaudeCode")) true
    -- Nanoseconds, and only on the reactions that asked for one.
    assertEqual "generous deadline"
      (program.reactions.any (·.within == some 600000000000)) true
    assertEqual "1ms deadline"
      (program.reactions.any (·.within == some 1000000)) true
    assertEqual "no deadline on the reporter"
      (program.reactions.any (·.within == none)) true
    -- The optional contract is what turns expiry into a completed tag rather
    -- than a failed run, so it has to survive instantiation.
    assertEqual "expiry-absorbing contract"
      (program.reactions.any (·.contract == "probe.missed ?")) true
  if test.file == "Depths.omar" then
    -- The whole point of the program: nothing on the path to the watcher costs
    -- anything, so both of its inputs are decided at one tag.
    assertEqual "every hop is a plain connection"
      (program.connections.all (·.delay == none)) true
    assertEqual "the watcher reads both depths"
      (program.reactions.any (·.triggers == #["watch.shallow", "watch.deep"])) true
  if test.file == "SuperdenseTime.omar" then
    -- Names are instance-qualified now that every program instantiates.
    assertEqual "fixed action delay"
      (program.ports.any fun port => port.name == "time.fixed" && port.delay == some 2) true
    assertEqual "connected action has no fixed delay"
      (program.ports.any fun port => port.name == "time.connected" && port.delay == none) true
    assertEqual "connection delay"
      (program.connections.any fun connection =>
        connection.source == "time.connected_result" &&
        connection.target == "smoke.connected_result" &&
        connection.delay == some 3) true
  IO.println s!"{test.file} compiler test passed"

/-- A team with one parameter and one agent, for the `main` error cases. -/
def nodeTeam : String :=
  "team Node(idx : int)[agent : Codex] {
     input token : int
     output out : int
     task agent(token) -> out \"node $(idx) got $(token)\"
   }"

/-- One reaction carrying whatever deadline the caller writes. -/
def deadlineTeam (deadline : String) : String :=
  "team Desk[a : Codex] {
     input req : string
     output res : string
     task a(req) -> res? \"do it\" within(" ++ deadline ++ ") {= =}
   }
   main { d = Desk() }"

/-- A deadline is nanoseconds, and it is not part of the contract the runtime
    checks writes against. `within` follows the prompt or body, and a
    deadline handler may follow it in turn. -/
def testWithin : IO Unit := do
  for (written, nanos) in [("30s", 30000000000), ("100ms", 100000000),
                           ("2min", 120000000000), ("1hr", 3600000000000)] do
    match lex (deadlineTeam written) >>= parse "Desk" with
    | .ok program => do
        assertEqual s!"within {written}"
          (program.reactions.any (·.within == some nanos)) true
        assertEqual s!"contract unpolluted by {written}"
          (program.reactions.any (·.contract == "d.res ?")) true
    | .error message => throw (IO.userError s!"within {written}: {message}")
  -- No deadline is not a zero deadline: the invocation has none at all.
  let plain := "team Desk[a : Codex] { input req : string output res : string
                task a(req) -> res \"go\" } main { d = Desk() }"
  match lex plain >>= parse "Desk" with
  | .ok program =>
      assertEqual "no deadline" (program.reactions.all (·.within == none)) true
      assertEqual "no deadline, version 1" (bytecodeVersion program) 1
  | .error message => throw (IO.userError s!"no deadline: {message}")
  -- A handler after the deadline, on a task and on a reaction.
  let handled := "team Desk[a : Codex] { input req : string output res : string
                  output note : string
                  task a(req) -> res \"go\" within(5s) {= res = Some(\"late\".into()); =}
                  reaction(req) -> note {= note = req; =} within(1s) {= request_stop(); =}
                } main { d = Desk() }"
  match lex handled >>= parse "Desk" with
  | .ok program =>
      let has (text : Option String) (part : String) := ((text.getD "").splitOn part).length != 1
      match program.reactions.toList with
      | [task, reaction] =>
          assertEqual "task handler" (has task.handler "\"late\"") true
          assertEqual "task deadline" task.within (some 5000000000)
          assertEqual "task prompt" task.prompt "go"
          assertEqual "reaction handler" (has reaction.handler "request_stop();") true
          assertEqual "reaction body" (has reaction.body "note = req;") true
          assertEqual "reaction body has no handler" (has reaction.body "request_stop") false
      | _ => throw (IO.userError "expected two reactions")
      -- An older runtime would drop the handler, so it is refused by version.
      assertEqual "handler version" (bytecodeVersion program) 3
      assertEqual "handler emitted" ((compile program).splitOn "\"deadline_handler\"").length 3
  | .error message => throw (IO.userError s!"handlers: {message}")
  -- A deadline always has a handler: it, not the contract, says what expiry
  -- means, on a task and on a code reaction alike.
  for (label, source, expected) in [
      ("bare within on a task",
        "team Desk[a : Codex] { input req : string output res : string
           task a(req) -> res \"go\" within(2h) } main { d = Desk() }",
        "`within(...)` needs a handler: write `within(2h) {= ... =}`"),
      ("bare within on a code reaction",
        "team T { input a : int output b : int
           reaction(a) -> b {= b = a; =} within(1s) } main { t = T() }",
        "`within(...)` needs a handler"),
      ("bare within before a check",
        "team Desk[a : Codex] { input req : string output res : string
           task a(req) -> res \"go\" within(2h) check {=bash true =} } main { d = Desk() }",
        "`within(...)` needs a handler")] do
    match compileSource "Desk" source with
    | .ok _ => throw (IO.userError s!"{label}: accepted")
    | .error message =>
        unless mentions message expected do
          throw (IO.userError s!"{label}: expected '{expected}', got '{message}'")
  -- The deadline moved after the prompt; the old place says where it went.
  let old := "team Desk[a : Codex] { input req : string output res : string
              task a(req) -> res within(5s) \"go\" } main { d = Desk() }"
  match lex old >>= parse "Desk" with
  | .ok _ => throw (IO.userError "accepted `within` before the prompt")
  | .error message =>
      assertEqual s!"old place explained: {message}"
        ((message.splitOn "follows the prompt").length != 1) true
  -- A handler is a body: a type no body can carry is refused at compile time.
  let listy := "team Desk[a : Codex] { input req : string output res : list<string>
                task a(req) -> res \"go\" within(5s) {= =} } main { d = Desk() }"
  match compileSource "Desk" listy with
  | .ok _ => throw (IO.userError "accepted a handler over a list port")
  | .error message =>
      assertEqual s!"list handler refused: {message}"
        ((message.splitOn "deadline handler").length != 1) true
  IO.println "within tests passed"

/-- A team with two ports and whatever declarations the caller writes between
    them, for exercising delays without an agent or a reaction. -/
def wireTeam (body : String) : String :=
  "team Wire { input src : int output dst : int " ++ body ++ " }
   main { w = Wire() }"

/-- Every delay in the language is a duration, and only zero may go without a
    unit. A bare number would say nothing about its magnitude. -/
def testDelayUnits : IO Unit := do
  for (body, nanos) in [("src -> dst after 0", 0), ("src -> dst after 3ns", 3),
                        ("src -> dst after 2ms", 2000000),
                        -- Zero with a unit is still zero, and still allowed.
                        ("src -> dst after 0ms", 0)] do
    match lex (wireTeam body) >>= parse "Wire" with
    | .ok program =>
        assertEqual s!"connection delay for '{body}'"
          (program.connections.any (·.delay == some nanos)) true
    | .error message => throw (IO.userError s!"{body}: {message}")

  -- Written or not written are different hops. A plain connection costs
  -- nothing and its value is readable at the tag it was written; `after 0`
  -- costs a microstep, which is how a loop closes without letting time pass.
  match lex (wireTeam "src -> dst") >>= parse "Wire" with
  | .ok program =>
      assertEqual "a plain connection carries no delay"
        (program.connections.any (·.delay == none)) true
  | .error message => throw (IO.userError s!"plain connection: {message}")

  -- A physical action is an action the outside schedules: a reaction may
  -- trigger on it, and the bytecode marks it so the runtime accepts events.
  match lex (wireTeam "physical action ping(delay=5ms) : int reaction(ping) -> dst {= dst = ping; =}")
      >>= parse "Wire" with
  | .ok program => do
      assertEqual "a physical action is an action"
        (program.ports.any fun port => port.name == "w.ping" && port.kind == .action
          && port.physical && port.delay == some 5000000) true
      assertEqual "an ordinary action is not physical"
        (program.ports.any fun port => port.name == "w.dst" && port.physical) false
  | .error message => throw (IO.userError s!"physical action: {message}")
  -- Its sources travel in the bytecode as written, in order, the same kind
  -- more than once, for the runtime to resolve; a team parameter arrives as
  -- its value. Version 5 makes an older runtime refuse it. A comma goes on
  -- only to another source: the declaration after it is its own.
  match compileSource "Wire" "team Wire(repo : string) {
      output dst : int
      // @title Review a PR
      physical action go : string from Webhook(\"review-button\"), Webhook(\"mobile-app\"), github(repo)
      physical action ping
      physical action bare : int
      reaction(go, ping, bare) -> dst {= dst = Some(1); =}
    } main { w = Wire(\"omar-os/omar\") }" with
  | .ok bytecode =>
      let json ← IO.ofExcept (Json.parse bytecode)
      let ports := ((json.getObjValAs? (Array Json) "instructions").toOption.getD #[]).filter
        fun op => (op.getObjVal? "physical").toOption == some (toJson true)
      let field name := ports.map fun op => ((op.getObjVal? name).toOption.map (·.compress)).getD "-"
      assertEqual "sources in bytecode" (field "sources") #[
        "[{\"args\":[\"review-button\"],\"name\":\"Webhook\"},{\"args\":[\"mobile-app\"],\"name\":\"Webhook\"},\
          {\"args\":[\"omar-os/omar\"],\"name\":\"github\"}]", "-", "-"]
      assertEqual "physical action types" (field "type") #["\"string\"", "\"signal\"", "\"int\""]
      assertEqual "physical action title" (field "title") #["\"Review a PR\"", "-", "-"]
      assertEqual "physical action version" (mentions bytecode "\"version\": 5") true
  | .error message => throw (IO.userError s!"physical bytecode: {message}")
  -- `from` is a word only where a source may follow: a port may be named it.
  match compileSource "Wire" "team Wire { input from : int output dst : int action a : int
      physical action p from -> dst reaction(a, p) -> a {= =} } main { w = Wire() }" with
  | .ok _ => pure ()
  | .error message => throw (IO.userError s!"a port named from: {message}")

  match lex (wireTeam "src -> dst after 0 timer t(0, 10ns)") >>= parse "Wire" with
  | .ok program => do
      assertEqual "timer offset" (program.timers.any (·.offset == 0)) true
      assertEqual "timer period" (program.timers.any (·.period == 10)) true
  | .error message => throw (IO.userError s!"timer units: {message}")

  -- A unit binds only to a number it touches. `0` here is followed by the word
  -- `action`, which must stay a declaration rather than becoming a unit.
  match lex (wireTeam "src -> dst after 0 action mid : int") >>= parse "Wire" with
  | .ok program =>
      assertEqual "a following declaration is not a unit"
        (program.ports.any (·.name == "w.mid")) true
  | .error message => throw (IO.userError s!"delay then declaration: {message}")
  IO.println "delay unit tests passed"

/-- One instance with an agent, a trigger and a state, for prompt cases. -/
def notesTeam (task : String) : String :=
  "team T[a : Codex] { input go : int output out : string
     state notes : string = \"\" " ++ task ++ " }
   main { t = T() }"

/-- `T` with agents `a` and `b`, and `decl` among its declarations. -/
def contextTeam (decl : String) : String :=
  "team T[a : Codex, b : Codex] { input go : int output out : string " ++ decl ++ "
     task a(go) -> out \"Do $(go)\" }
   main { t = T() }"

/-- `Outer` contains `ci = Inner()`; `decl` goes in `Outer`'s body. -/
def containedTeam (decl : String) : String :=
  "team Inner[worker : Codex] { input brief : string output done : string
     task worker(brief) -> done \"Do $(brief)\" }
   team Outer[lead : Codex] { input start : string ci = Inner() " ++ decl ++ " }
   main { o = Outer() }"

def rejectionCases : Array (String × String × String) := #[
  -- Only zero may be unitless; every other delay says what it means.
  ("connection delay without a unit",
    wireTeam "src -> dst after 3", "needs a unit"),
  ("timer offset without a unit",
    wireTeam "src -> dst after 0 timer t(5, 0)", "needs a unit"),
  ("timer period without a unit",
    wireTeam "src -> dst after 0 timer t(0, 10)", "needs a unit"),
  ("action delay without a unit",
    wireTeam "action mid(delay=2) : int src -> dst after 0", "needs a unit"),
  -- 'm' and 'ms' differ by one character and five orders of magnitude.
  ("ambiguous duration unit", deadlineTeam "5m", "ambiguous"),
  -- A bare number is logical delay elsewhere in the language; a duration is
  -- wall-clock, and the two must not read alike.
  ("duration without a unit", deadlineTeam "30", "needs a unit"),
  ("unknown duration unit", deadlineTeam "5weeks", "unknown duration unit"),
  ("unknown team",
    nodeTeam ++ " main { a = Missing(1) }", "unknown team 'Missing'"),
  ("argument count",
    nodeTeam ++ " main { a = Node(1, 2) }", "supplies 2"),
  ("argument type",
    nodeTeam ++ " main { a = Node(\"one\") }", "passes string to parameter"),
  ("unknown instance in a connection",
    nodeTeam ++ " main { a = Node(1) a.out -> b.token }", "unknown instance 'b'"),
  -- Only the outside schedules a physical action, so its tag is its arrival.
  ("a reaction writing a physical action",
    wireTeam "physical action ping : int reaction(src) -> ping {= ping = src; =}",
    "physical action 'w.ping' is scheduled from outside the run; a reaction cannot write it"),
  ("a connection into a physical action",
    wireTeam "physical action ping : int src -> ping",
    "physical action 'w.ping' is scheduled from outside the run; a connection cannot write it"),
  -- `from` names sources, which the runtime resolves; omarc checks their form.
  ("a source without parentheses", wireTeam "physical action ping from Webhook",
    "a source takes its arguments in parentheses"),
  ("a source missing after a comma",
    wireTeam "physical action ping from Webhook(\"a\"), -> dst", "after `from`, name a source"),
  ("a source argument that is a number", wireTeam "physical action ping from Webhook(1)",
    "takes strings or team parameters"),
  ("a source argument that is no parameter", wireTeam "physical action ping from Webhook(name)",
    "names 'name', which is not a parameter of team 'Wire'"),
  ("a source argument that is no string",
    "team Wire(n : int) { physical action ping from Webhook(n) } main { w = Wire(1) }",
    "takes a string, but parameter 'n' is int"),
  ("a from on a logical action", wireTeam "action ping : int from Webhook(\"a\")",
    "only a physical action hears from outside"),
  ("a description on a physical action",
    wireTeam "// @title Ping\n// @desc Pings.\nphysical action ping\n", "takes // @title only"),
  ("duplicate instance",
    nodeTeam ++ " main { a = Node(1) a = Node(2) }", "duplicate instance 'a'"),
  -- A port holds one value per tag: two connections into it would keep the
  -- last and drop the other.
  ("two connections into one input",
    nodeTeam ++ " main { a = Node(1) b = Node(2) c = Node(3) a.out -> c.token b.out -> c.token }",
    "port 'c.token' has 2 incoming connections (a.out, b.out)"),
  ("two connections into one port inside a team",
    wireTeam "input other : int src -> dst other -> dst", "port 'w.dst' has 2 incoming connections"),
  ("no main block at all",
    nodeTeam, "no main block"),
  ("a main block that instantiates nothing",
    nodeTeam ++ " main { }", "instantiates no team"),
  -- State is typed as OMAR's types, and starts as a value of its own type.
  ("state whose initial value is another type",
    wireTeam "state n : int = \"zero\"", "starts as string"),
  ("state without an initial value",
    wireTeam "state n : int", "expected '='"),
  ("state of a type a body cannot hold",
    wireTeam "state xs : list<int> = 0", "is int, bool, or string"),
  ("state named like a port",
    wireTeam "state src : int = 0", "is also a port"),
  ("state declared twice",
    wireTeam "state n : int = 0 state n : int = 1", "duplicate state"),
  -- A body names a parameter the way it names a port, so one name, one thing.
  ("a parameter named like a port",
    "team Wire(src : int) { input src : int output dst : int }
     main { w = Wire(1) }", "is also a port"),
  -- `shutdown` is the runtime's trigger, and no team may declare its own.
  ("a timer named shutdown",
    wireTeam "timer shutdown(1s, 0)", "the trigger the run's last tag fires"),
  ("a port named shutdown",
    wireTeam "input shutdown : int", "the trigger the run's last tag fires"),
  -- A prompt reads what its invocation carries: its triggers and its team's
  -- state. Anything else would reach the agent as `<absent>`.
  ("a prompt reading a name that is nothing",
    notesTeam "task a(go) -> out \"Use $(nothing)\"", "reads $(nothing)"),
  ("a prompt reading a port that is not its trigger",
    notesTeam "task a(go) -> out \"Use $(out)\"", "reads $(out)"),
  ("a prompt reading a nested team's state",
    "team Inner { state notes : string = \"\" }
     team Outer[a : Codex] { input go : int output out : string inner = Inner()
       task a(go) -> out \"Use $(inner.notes)\" }
     main { o = Outer() }", "reads $(inner.notes)"),
  ("an unterminated interpolation",
    notesTeam "task a(go) -> out \"Use $(go\"", "unterminated"),
  ("a parameter named like a state variable",
    "team Wire(n : int) { input src : int output dst : int state n : int = 0 }
     main { w = Wire(1) }", "is also a port, timer or state"),
  -- What a program most often lacks is named, not what the parser met instead.
  ("a team not closed before main",
    "team T[a : Codex] { input go : int output out : int task a(go) -> out \"Go.\" main M { t = T() }",
    "missing '}' at the end of the team, before 'main'"),
  ("a team not closed before another",
    "team T[a : Codex] { input go : int output out : int task a(go) -> out \"Go.\" team U { } main { t = T() }",
    "missing '}' at the end of the team, before 'team U'"),
  ("a program that ends inside a team",
    "team T[a : Codex] { input go : int output out : int task a(go) -> out \"Go.\"",
    "missing '}' at the end of the team"),
  ("a task without a prompt",
    notesTeam "task a(go) -> out", "the task of 'a' has no prompt"),
  ("a task waiting for its own team's output",
    notesTeam "task a(go) -> out \"Go.\" task a(out) -> out \"Check.\"", "'t.out' is an output"),
  -- A setup is one bash script that says something.
  ("an empty setup",
    wireTeam "setup {=bash =}", "setup script is empty"),
  ("a blank setup",
    wireTeam "setup {=bash  \n =}", "setup script is empty"),
  ("two setups in one team",
    wireTeam "setup {=bash a =} setup {=bash b =}", "more than one setup"),
  ("a setup that is not a block",
    wireTeam "setup 1", "expected '->'"),
  ("a quoted setup",
    wireTeam "setup \"true\"", "not a string"),
  ("a Rust setup",
    wireTeam "setup {= true =}", "a setup runs bash"),
  ("a tagged Rust setup",
    wireTeam "setup {=rust true =}", "a setup runs bash"),
  ("a misspelled bash tag",
    wireTeam "setup {=bsah true =}", "a setup runs bash"),
  ("bash on a reaction body",
    "team T { input a : int output b : int reaction(a) -> b {=bash true =} } main { t = T() }",
    "a reaction body is Rust"),
  ("bash on a deadline handler",
    "team T[a : Codex] { input r : string output s : string
       task a(r) -> s \"go\" within(2h) {=bash true =} } main { t = T() }",
    "a deadline handler is Rust"),
  -- A context names the agents of its own team that share it.
  ("a context listing an unknown agent",
    contextTeam "context ops(a, ghost)", "lists 'ghost', which is not an agent of team 'T'"),
  ("a context listing no agents",
    contextTeam "context ops()", "lists no agents"),
  ("a context listing an agent twice",
    contextTeam "context ops(a, a)", "lists an agent twice"),
  -- An `env` grant names agents of its own team, a variable a program may
  -- set, and a vault entry that is not OMAR's own.
  ("an env grant listing an unknown agent",
    contextTeam "env FOO(a, ghost) = \"x\"", "env 'FOO' lists 'ghost', which is not an agent of team 'T'"),
  ("an env grant listing no agents",
    contextTeam "env FOO() = \"x\"", "env 'FOO' lists no agents"),
  ("an env grant listing an agent twice",
    contextTeam "env FOO(a, a) = \"x\"", "env 'FOO' lists an agent twice"),
  ("an env name set twice for one agent",
    contextTeam "env FOO(a) = \"x\" env FOO(b, a) = vault(\"k\")", "env 'FOO' is granted to 'a' twice"),
  ("an env grant to a Web agent",
    "team T[a : Codex, panel : Web] { input go : int output out : string
       env FOO(panel) = \"x\"
       task a(go) -> out \"Do $(go)\" }
     main { t = T() }", "env 'FOO' lists 'panel', a Web agent"),
  ("an env grant of PATH",
    contextTeam "env PATH(a) = \"/tmp\"", "env 'PATH' would change how the agent's process runs"),
  ("an env grant of a loader variable",
    contextTeam "env LD_PRELOAD(a) = \"x.so\"", "env 'LD_PRELOAD' would change"),
  ("an env grant of OMAR's own variable",
    contextTeam "env OMAR_WORKTREE(a) = \"/\"", "env 'OMAR_WORKTREE' would change"),
  ("an env grant of a tmux variable",
    contextTeam "env TMUX_PANE(a) = \"%1\"", "env 'TMUX_PANE' would change"),
  ("an env grant of OMAR's login record",
    contextTeam "env L(a) = vault(\"omar/login/root\")", "is OMAR's own (omar/*)"),
  ("an env grant of the Slack token",
    contextTeam "env S(a) = vault(\"slack/bot_token\")", "is OMAR's own (slack/*)"),
  ("an env grant of a backend's key",
    contextTeam "env K(a) = vault(\"backends/codex\")", "is OMAR's own (backends/*)"),
  ("an env of a webhook token",
    contextTeam "env K(a) = vault(\"webhooks/review-button\")", "is OMAR's own (webhooks/*)"),
  ("an env grant of a malformed vault name",
    contextTeam "env K(a) = vault(\"stripe//key\")", "is not a vault entry name"),
  ("an env grant of a vault name that climbs",
    contextTeam "env K(a) = vault(\"../vault\")", "is not a vault entry name"),
  ("an env grant with an unquoted vault name",
    contextTeam "env K(a) = vault(stripe)", "write vault(\"name\")"),
  ("an env grant without a value",
    contextTeam "env K(a) = 3", "is a string or vault(\"name\")"),
  ("a context named like a port",
    contextTeam "context go(a)", "context 't.go' is also a port"),
  ("a context named like a state variable",
    contextTeam "context ops(a) state ops : int = 0", "duplicate state"),
  ("a context shared with a Web agent",
    "team T[a : Codex, panel : wEb] { input go : int output out : string
       context constraints(a, panel)
       task a(go) -> out \"Do $(go)\" }
     main { t = T() }", "context 'constraints' lists 'panel', a Web agent; Mission Control can't keep a context yet"),
  ("an unterminated block string",
    contextTeam "context ops(a) \"\"\"never closed", "unterminated"),
  -- An action relaying to a port is a hop with nothing in it: the reaction
  -- that sets the action writes the port itself.
  ("an action relayed to a contained input",
    containedTeam "action relay : string relay -> ci.brief task lead(start) -> relay \"go\"",
    "relays action 'o.relay' to input 'o.ci.brief'; write the port directly in the effects \
      of the task or reaction that sets the action (`-> ci.brief`)"),
  ("an action relayed to an output",
    wireTeam "action mid : int mid -> dst", "relays action 'w.mid' to output 'w.dst'"),
  -- Only a contained instance's input: its outputs are its own to write.
  ("an effect on a contained output",
    containedTeam "task lead(start) -> ci.done \"go\"", "unknown output/action production 'o.ci.done'"),
  ("an effect on a nested instance's input",
    "team Leaf { input brief : string }
     team Mid { input brief : string leaf = Leaf() }
     team Top[a : Codex] { input go : string mid = Mid() task a(go) -> mid.leaf.brief \"go\" }
     main { t = Top() }", "unknown output/action production 't.mid.leaf'"),
  -- An output is a value for its readers; only a reaction schedules an
  -- action, as in Lingua Franca.
  ("a contained output scheduling an action",
    containedTeam "action review : string ci.done -> review task lead(review) -> ci.brief \"go\"",
    "connection 'o.ci.done -> o.review' schedules action 'o.review' from output 'o.ci.done'; \
      an output port cannot schedule an action. Trigger a reaction or task on the output instead \
      (`reaction(ci.done) -> ...` or `task agent(ci.done) -> ...`) and drop the connection"),
  ("a team's own output scheduling an action",
    wireTeam "action mid : int dst -> mid",
    "an output port cannot schedule an action. Set the action in the effects of the task or \
      reaction that writes the output (`-> dst, mid`)"),
  -- No connection has an action at either end: only a reaction schedules one.
  ("an action connected to an action",
    "team Fix[a : Codex] { input go : string output done : string
       action retry : string action rework : string
       retry -> rework after 0
       task a(go) -> retry \"start\"
       task a(rework) -> done \"redo\" }
     main { f = Fix() }",
    "connection 'f.retry -> f.rework' targets action 'f.rework'; actions are scheduled only \
      by reactions, so a connection never has an action at either end. Have the reaction write \
      the action itself (`-> rework`; an action written with no fixed delay already lands one \
      microstep later), or connect ports with `after` if a delay is needed, and drop the connection"),
  ("an input connected to an action",
    wireTeam "action mid : int src -> mid",
    "connection 'w.src -> w.mid' targets action 'w.mid'; actions are scheduled only by reactions")
]

/-- A task reads its team's state as `$(notes)`, which the runtime looks up
    qualified, like a trigger -- whatever spelling the prompt used. -/
def testPromptReads : IO Unit := do
  let task := "task a(go) -> out \"$(notes) and $( go /* the tick */ ) and $(go)\""
  match lex (notesTeam task) >>= parse "T" with
  | .ok program =>
      match program.reactions[0]? with
      | some reaction =>
          assertEqual "prompt qualified" reaction.prompt "$(t.notes) and $(t.go) and $(t.go)"
      | none => throw (IO.userError "prompt reads: no reaction")
  | .error message => throw (IO.userError s!"prompt reads: {message}")
  IO.println "prompt read tests passed"

/-- A context is a string state that names the agents sharing it, and its
    directive if given. A block string's indentation is the code's, not the
    text's: the common part is dropped, a deeper line keeps the rest, and a
    lone `"` needs no escape. -/
def testContexts : IO Unit := do
  let decl := "context ops(a, b) \"\"\"
        Keep decisions.
          - one \"quoted\" item

        Drop what is resolved.
      \"\"\"
     context style(b)"
  match lex (contextTeam decl) >>= parse "T" with
  | .ok program =>
      match program.states.find? (·.name == "t.ops"), program.states.find? (·.name == "t.style") with
      | some ops, some style =>
          assertEqual "context type" ops.type "string"
          assertEqual "context starts empty" (ops.initial == .str "") true
          assertEqual "sharing agents qualified" ops.sharedBy #["t.a", "t.b"]
          assertEqual "block string dedented" ops.directive
            (some "Keep decisions.\n  - one \"quoted\" item\n\nDrop what is resolved.")
          assertEqual "no directive" style.directive none
          assertEqual "one sharer" style.sharedBy #["t.b"]
      | _, _ => throw (IO.userError "contexts: missing")
  | .error message => throw (IO.userError s!"contexts: {message}")
  match compileSource "T" (contextTeam "context ops(a) \"Keep it short.\"") with
  | .ok bytecode =>
      assertEqual "context bytecode"
        (bytecode.splitOn "\"agents\": [\"t.a\"], \"directive\": \"Keep it short.\"").length 2
  | .error message => throw (IO.userError s!"context bytecode: {message}")
  -- A port may still be called `context`, and connect.
  match lex "team W { input context : int output dst : int context -> dst } main { w = W() }"
      >>= parse "W" with
  | .ok _ => pure ()
  | .error message => throw (IO.userError s!"port named context: {message}")
  IO.println "context tests passed"

/-- `env NAME(agents) = …` reaches the bytecode on each listed agent, the vault
    entry by name only, and makes it version 4. A grant is the declaring
    team's: a nested team's agents get nothing from it. -/
def testEnv : IO Unit := do
  let source := "team Inner[c : Codex] { input go : int output out : int
       env ONLY_INNER(c) = \"inner\"
       task c(go) -> out \"Do $(go)\" }
     team T[a : Codex, b : Codex] { input go : int output out : string
       env STRIPE_KEY(a) = vault(\"stripe/api_key\")
       env MODE(a, b) = \"test\"
       i = Inner()
       task a(go) -> out \"Do $(go)\" }
     main { t = T() }"
  match lex source >>= parse "T" with
  | .ok program =>
      let env (agent : String) := (program.agents.find? (·.name == agent)).map (·.env)
      assertEqual "a's grants" (env "t.a" == some #[
        { name := "STRIPE_KEY", source := .vault "stripe/api_key" },
        { name := "MODE", source := .literal "test" }]) true
      assertEqual "b's grants" (env "t.b" == some #[{ name := "MODE", source := .literal "test" }]) true
      -- Nested: only what its own team granted.
      assertEqual "nested grants" (env "t.i.c" == some #[{ name := "ONLY_INNER", source := .literal "inner" }]) true
      let model := Omar.Model.ofProgram program
      assertEqual "model grants" model.grants.length 4
      assertEqual "model vault grant" (model.grants.contains
        { agent := "t.a", name := "STRIPE_KEY", source := .vault "stripe/api_key" }) true
  | .error message => throw (IO.userError s!"env: {message}")
  match compileSource "T" source with
  | .ok bytecode =>
      assertEqual "env version" (mentions bytecode "\"version\": 4") true
      assertEqual "env field" (mentions bytecode
        "\"env\": [{\"name\":\"STRIPE_KEY\",\"vault\":\"stripe/api_key\"},{\"name\":\"MODE\",\"value\":\"test\"}]") true
  | .error message => throw (IO.userError s!"env bytecode: {message}")
  -- Without a grant, nothing changes: no field, the old version.
  match compileSource "T" (contextTeam "") with
  | .ok bytecode =>
      assertEqual "no env field" (mentions bytecode "\"env\"") false
      assertEqual "no env version" (mentions bytecode "\"version\": 1") true
  | .error message => throw (IO.userError s!"no env: {message}")
  -- A credential-looking literal compiles, with a warning on stderr.
  match compileSource "T" (contextTeam "env KEY(a) = \"sk_live_123\"") with
  | .ok _ => pure ()
  | .error message => throw (IO.userError s!"literal credential: {message}")
  -- A port may still be called `env`, and connect.
  match lex "team W { input env : int output dst : int env -> dst } main { w = W() }"
      >>= parse "W" with
  | .ok _ => pure ()
  | .error message => throw (IO.userError s!"port named env: {message}")
  IO.println "env tests passed"

/-- Every type state may have has a literal to start from. -/
def testStateLiterals : IO Unit :=
  let body := "state n : int = 3 state ok : bool = true state name : string = \"x\""
  match lex (wireTeam body) >>= parse "Wire" with
  | .ok program => do
      assertEqual "state count" program.states.size 3
      assertEqual "bool state"
        (program.states.any (fun v => v.name == "w.ok" && v.initial == .bool true)) true
      assertEqual "string state"
        (program.states.any (fun v => v.name == "w.name" && v.initial == .str "x")) true
  | .error message => throw (IO.userError s!"state literals: {message}")

/-- Reacting to `shutdown` declares it, once per instance, as a timer the
    clock never fires; a team that does not react to it has none. -/
def testShutdown : IO Unit := do
  let source := "team T { input a : int state seen : bool = false
     reaction(a) -> {= self.seen = true; request_stop(); =}
     reaction(shutdown) -> {= assert!(self.seen); =} }
     main { x = T() y = T() }"
  match compileSource "Smoke" source with
  | .ok bytecode =>
      assertEqual "one shutdown trigger per instance"
        ((bytecode.splitOn "\"shutdown\": true").length - 1) 2
  | .error message => throw (IO.userError s!"shutdown: {message}")
  match lex (wireTeam "src -> dst") >>= parse "Wire" with
  | .ok program =>
      assertEqual "no shutdown without a reaction to it"
        (program.timers.any (·.shutdown)) false
  | .error message => throw (IO.userError s!"no shutdown: {message}")

/-- `{= ... =}` promises raw Rust, so a `=}` that Rust is holding — in a
    string, a raw string, a character literal or a comment — closes nothing. -/
def testCodeTerminator : IO Unit :=
  let body := "let s = \"=}\";                  // a comment holding =}
        let r = r#\"raw =} here\"#;    /* a block comment with =} in it */
        let bytes = br#\"a byte string =} too\"#;
        let c = '}';
        let name: &'static str = \"lifetime, not a character\";
        let _ = (s, r, bytes, c, name);"
  let source := "team T { input a : int output b : int
     reaction(a) -> b {= " ++ body ++ " =} }
   main { t = T() }"
  match lex source >>= parse "T" with
  | .ok program =>
      match program.reactions.findSome? (·.body) with
      | some kept => do
          -- Every `=}` Rust was holding is still in the body.
          assertEqual "terminators kept" (kept.splitOn "=}").length 6
          assertEqual "lifetime kept" (kept.splitOn "'static").length 2
          IO.println "code terminator test passed"
      | none => throw (IO.userError "code terminator: the reaction has no body")
  | .error message => throw (IO.userError s!"code terminator: {message}")

/-- A task or a reaction writes a contained instance's input directly, as a
    Lingua Franca reaction writes `inner.in`, and the value lands there at the
    same tag. -/
def testContainedInput : IO Unit := do
  let source := containedTeam "second = Inner() output ok : bool output note : string
    task lead(start) -> ci.brief \"Brief $(start)\"
    reaction(ci.done) -> second.brief, (ok = true | note)? {= brief = done; =}"
  let program ← match lex source >>= parse "Contained" with
    | .ok program => pure program
    | .error message => throw (IO.userError s!"contained input: {message}")
  let effects := program.reactions.filter (·.instance_ == "o") |>.map (·.effects)
  assertEqual "effects name the contained inputs" (reprStr effects)
    (reprStr #[#["o.ci.brief"], #["o.second.brief", "o.ok", "o.note"]])
  let contracts := program.reactions.filter (·.instance_ == "o") |>.map (·.contract)
  assertEqual "contracts are qualified" (reprStr contracts)
    (reprStr #["o.ci.brief", "o.second.brief , ( o.ok = true | o.note ) ?"])
  -- What a proof sees: the parent's reaction is the input's writer, and the
  -- value lands at the tag it was written.
  let model := Omar.Model.ofProgram program
  assertEqual "writers of a contained input" (model.writers "o.ci.brief") ["o.reaction.0"]
  assertEqual "a contained input lands at once" (reprStr (model.land "o.ci.brief" ⟨5, 1⟩))
    (reprStr (⟨5, 1⟩ : Omar.Reactor.Tag))
  IO.println "contained input test passed"

def testRejection (label : String) (source : String) (expected : String) : IO Unit :=
  match lex source >>= parse "check" with
  | .ok program =>
      throw (IO.userError s!"{label}: expected a rejection, compiled team '{program.team}'")
  | .error message =>
      if mentions message expected then IO.println s!"{label} rejected as expected"
      else throw (IO.userError s!"{label}: expected '{expected}', got '{message}'")

/-- A task's check is the bash block `omar_complete` runs before accepting. It
    follows the prompt, before or after the deadline that bounds it, and
    reaches the bytecode in its own field. -/
def testCheck : IO Unit := do
  let team (clauses : String) : String :=
    "team Desk[a : Codex] { input req : string output res : string
       task a(req) -> res \"do it\" " ++ clauses ++ " within(2h) {= =} }
     main { d = Desk() }"
  match lex (team "check {=bash bash ok.sh =}") >>= parse "Desk" with
  | .ok program => do
      assertEqual "check kept" (program.reactions.any (·.check == some "bash ok.sh")) true
      assertEqual "deadline kept beside it" (program.reactions.any (·.within == some 7200000000000)) true
      assertEqual "prompt kept beside it" (program.reactions.any (·.prompt == "do it")) true
      let bytecode := compile program
      assertEqual "check in the bytecode after the deadline"
        (mentions bytecode "\"within\": 7200000000000, \"deadline_handler\": \" \", \"check\": \"bash ok.sh\"") true
  | .error message => throw (IO.userError s!"check: {message}")
  -- A multi-line block loses the indentation its lines share, as a `\"\"\"`
  -- string does, and is read verbatim: `//` and `'` are not Rust here.
  match lex (team "check {=bash
          npm ci
          curl -fsS http://localhost/health | grep -q 'ok'
      =}") >>= parse "Desk" with
  | .ok program =>
      assertEqual "multi-line check" (program.reactions.any
        (·.check == some "npm ci\ncurl -fsS http://localhost/health | grep -q 'ok'")) true
  | .error message => throw (IO.userError s!"multi-line check: {message}")
  -- No check leaves the bytecode as it was: the field is omitted, not null.
  match lex (team "") >>= parse "Desk" with
  | .ok program =>
      assertEqual "no check" (program.reactions.all (·.check == none)) true
      assertEqual "no check field" (mentions (compile program) "\"check\"") false
  | .error message => throw (IO.userError s!"no check: {message}")
  -- Without a deadline the clause follows the prompt.
  match lex "team Desk[a : Codex] { input req : string output res : string
      task a(req) -> res \"go\" check {=bash true =} } main { d = Desk() }" >>= parse "Desk" with
  | .ok program => assertEqual "check without deadline" (program.reactions.any (·.check == some "true")) true
  | .error message => throw (IO.userError s!"check without deadline: {message}")
  -- `check` stays an ordinary port name: only a block after it makes a clause.
  match lex "team Desk[a : Codex] { input check : string output res : string
      task a(check) -> res \"go\"
      check -> res } main { d = Desk() }" >>= parse "Desk" with
  | .ok program =>
      assertEqual "port named check" (program.connections.size) 1
      assertEqual "no clause" (program.reactions.all (·.check == none)) true
  | .error message => throw (IO.userError s!"port named check: {message}")
  testRejection "empty check" (team "check {=bash =}") "check is empty"
  testRejection "blank check" (team "check {=bash\n   \n =}") "check is empty"
  testRejection "quoted check" (team "check \"true\"") "not a string"
  testRejection "Rust check" (team "check {= true =}") "a check runs bash"
  testRejection "tagged Rust check" (team "check {=rust true =}") "a check runs bash"
  -- Only `bash` and `rust` are tags: any other word after `{=` is Rust code.
  testRejection "misspelled check tag" (team "check {=bsah true =}") "a check runs bash"
  testRejection "python check" (team "check {=python print(1) =}") "a check runs bash"
  match lex "team T { input a : int output b : int
      reaction(a) -> b {=let x = 1; out.b = Some(x); =} } main { t = T() }" >>= parse "T" with
  | .ok program => assertEqual "Rust body led by let" program.reactions.size 1
  | .error message => throw (IO.userError s!"Rust body led by let: {message}")
  match lex "team Desk[a : Codex] { input req : string output res : string
      task a(req) -> res \"go\" within(2h) {=res = Some(String::new()); =} }
      main { d = Desk() }" >>= parse "Desk" with
  | .ok program =>
      assertEqual "handler led by an identifier" (program.reactions.any (·.handler.isSome)) true
  | .error message => throw (IO.userError s!"handler led by an identifier: {message}")
  testRejection "check on a code reaction"
    "team T { input a : int output b : int reaction(a) -> b {= out.b = 1; =} check {=bash true =} }
     main { t = T() }" "a check applies to a task"
  testRejection "bash reaction body"
    "team T { input a : int output b : int reaction(a) -> b {=bash true =} }
     main { t = T() }" "a reaction body is Rust"
  testRejection "bash deadline handler"
    "team Desk[a : Codex] { input req : string output res : string
       task a(req) -> res \"do it\" within(2h) {=bash true =} } main { d = Desk() }"
    "a deadline handler is Rust"
  -- The deadline bounds the check wherever it is written: either order
  -- compiles to the same bytecode.
  let ordered (clauses : String) :=
    "team Desk[a : Codex] { input req : string output res : string
       task a(req) -> res \"do it\" " ++ clauses ++ " } main { d = Desk() }"
  match compileSource "Desk" (ordered "check {=bash true =} within(2h) {= res = None; =}"),
      compileSource "Desk" (ordered "within(2h) {= res = None; =} check {=bash true =}") with
  | .ok before, .ok after =>
      assertEqual "check before or after the deadline" after before
      assertEqual "both clauses kept"
        (mentions after "\"check\": \"true\"" && mentions after "\"within\": 7200000000000") true
  | .error message, _ | _, .error message =>
      throw (IO.userError s!"check after the deadline: {message}")
  testRejection "two checks"
    (ordered "check {=bash true =} within(2h) {= =} check {=bash false =}") "more than one check"
  testRejection "two deadlines"
    (ordered "within(2h) {= =} check {=bash true =} within(1h) {= =}") "more than one `within(...)`"
  -- A check, then the deadline and its handler: all three kept.
  match lex "team Desk[a : Codex] { input req : string output res : string
      task a(req) -> res \"go\" check {=bash true =} within(1h) {= res = Some(String::new()); =} }
      main { d = Desk() }" >>= parse "Desk" with
  | .ok program =>
      assertEqual "check, deadline and handler"
        (program.reactions.any fun r => r.check == some "true" && r.within.isSome && r.handler.isSome) true
  | .error message => throw (IO.userError s!"check with handler: {message}")
  IO.println "check tests passed"

/-- `{=rust` names the language a bare `{=` already means: the same body, so
    the same bytecode. -/
def testRustTag : IO Unit := do
  let source (opener : String) : String :=
    "team T { input a : int output b : int reaction(a) -> b " ++ opener ++ " out.b = 1; =} }
     main { t = T() }"
  match (lex (source "{=") >>= parse "T"), (lex (source "{=rust") >>= parse "T") with
  | .ok bare, .ok tagged =>
      assertEqual "same bytecode" (compile tagged) (compile bare)
      IO.println "rust tag test passed"
  | .error message, _ | _, .error message => throw (IO.userError s!"rust tag: {message}")

/-- A team with neither parameters nor agents needs neither bracket pair, and
    an unnamed main takes the fallback name — its source file's. -/
def testBareTeamHeader : IO Unit :=
  let source := "team Bare { input a : int output b : int a -> b after 0 }
                 main { only = Bare() }"
  match lex source >>= parse "Widget" with
  | .ok program => do
      assertEqual "program name" program.team "Widget"
      assertEqual "instance-qualified port" (program.ports.any (·.name == "only.a")) true
  | .error message => throw (IO.userError s!"bare team header: {message}")

/-- A named main wins over the fallback, which is the only name a program
    submitted over the wire has. -/
def testNamedMain : IO Unit :=
  let source := "team Bare { input a : int } main Payroll { only = Bare() }"
  match lex source >>= parse "temp-file-name" with
  | .ok program => assertEqual "named main" program.team "Payroll"
  | .error message => throw (IO.userError s!"named main: {message}")


def testExternalSchemas : IO Unit := do
  let schema := "{\"type\":\"string\",\"enum\":[\"approved\",\"needs_revision\"]}"
  let source := "type Decision from \"schemas/decision.json\"\n" ++
    "team Review[Decision : Codex] { input Decision : Decision " ++
    "output out : list<option<Decision>> task Decision(Decision) -> out \"Review $(Decision)\" } " ++
    "main { review = Review() }"
  let bytecode ← match compileSourceWithSchemas "Review" source #[ ("schemas/decision.json", schema) ] with
    | .ok bytecode => pure bytecode
    | .error error => throw (IO.userError s!"external schema: {error}")
  let json ← match Json.parse bytecode with
    | .ok json => pure json
    | .error error => throw (IO.userError error)
  let instructions ← match json.getObjVal? "instructions" >>= Json.getArr? with
    | .ok instructions => pure instructions
    | .error error => throw (IO.userError error)
  for expected in ["string in [\"approved\",\"needs_revision\"]",
      "list<option<string in [\"approved\",\"needs_revision\"]>>"] do
    assertEqual "schema type emitted"
      (instructions.any (fun item => (item.getObjValAs? String "type").toOption == some expected)) true
  -- The spelling travels beside the expanded type, and only where a name was used.
  for expected in ["Decision", "list<option<Decision>>"] do
    assertEqual s!"declared spelling {expected}"
      (instructions.any (fun item => (item.getObjValAs? String "declared").toOption == some expected)) true
  assertEqual "a built-in type has no declared spelling"
    (instructions.any (fun item => (item.getObjValAs? String "type").toOption == some "string" &&
      (item.getObjValAs? String "declared").toOption.isSome)) false
  assertEqual "schema name does not rewrite agent"
    (instructions.any (fun item => (item.getObjValAs? String "name").toOption == some "review.Decision")) true
  for valid in ["{}",
      "{\"anyOf\":[{\"type\":\"string\"},{\"type\":\"null\"}],\"default\":null}",
      "{\"$defs\":{\"T\":{\"type\":\"string\"}},\"$ref\":\"#/$defs/T\"}"] do
    match compileSourceWithSchemas "Review" source #[ ("schemas/decision.json", valid) ] with
    | .ok _ => pure ()
    | .error error => throw (IO.userError s!"supported Pydantic schema: {error}")
  for invalid in [
      "[]", "{\"type\":\"unknown\"}",
      "{\"type\":\"string\",\"enum\":[]}",
      "{\"type\":\"string\",\"enum\":[1]}",
      "{\"type\":\"string\",\"enum\":[\"a\",\"a\"]}",
      "{\"type\":\"string\",\"enum\":[\"a\"],\"format\":\"email\"}",
      "{\"type\":\"string\",\"enum\":[\"a\"],\"$ref\":\"remote.json\"}",
      "{\"type\":\"string\",\"enum\":[\"a\"],\"title\":1}", "not json"] do
    match compileSourceWithSchemas "Review" source #[ ("schemas/decision.json", invalid) ] with
    | .error error => assertEqual "schema diagnostic has type context" (error.startsWith "schema type 'Decision' from 'schemas/decision.json':") true
    | .ok _ => throw (IO.userError s!"accepted unsupported schema: {invalid}")
  match compileSource "Review" source with
  | .error _ => pure ()
  | .ok _ => throw (IO.userError "accepted missing schema contents")
  for invalidSource in [
      "type string from \"a.json\" team T {} main { t = T() }",
      "type D from \"a.json\" type D from \"a.json\" team T {} main { t = T() }",
      "type D from \"\" team T {} main { t = T() }"] do
    match schemaImports invalidSource with
    | .error _ => pure ()
    | .ok _ => throw (IO.userError "accepted invalid schema declaration")
  let escaped := "{\"type\":\"string\",\"enum\":[\"quote\\\"\",\"line\\nend\",\"雪\",\"\"]}"
  match compileSourceWithSchemas "Escaped"
      "type E from \"e.json\" team T { input token : E } main { t = T() }"
      #[ ("e.json", escaped) ] with
  | .ok _ => pure ()
  | .error error => throw (IO.userError s!"escaped schema values: {error}")
  -- A body may read an enum port: what arrives was checked when it was
  -- written. It may not write one: its Rust String admits anything.
  let readsEnum := "input token : Decision output out : string reaction(token) -> out {= out = token; =}"
  match compileSourceWithSchemas "CodeEnum"
      ("type Decision from \"schemas/decision.json\" team T { " ++ readsEnum ++ " } main { t = T() }")
      #[ ("schemas/decision.json", schema) ] with
  | .ok _ => pure ()
  | .error error => throw (IO.userError s!"enum trigger blocked code reaction: {error}")
  let writesEnum := "input token : string output out : Decision reaction(token) -> out {= out = token; =}"
  match compileSourceWithSchemas "CodeEnum"
      ("type Decision from \"schemas/decision.json\" team T { " ++ writesEnum ++ " } main { t = T() }")
      #[ ("schemas/decision.json", schema) ] with
  | .error error =>
    assertEqual "code enum effect rejected during compilation" (decide ((error.splitOn "cannot write enum port").length > 1)) true
  | .ok _ => throw (IO.userError "accepted enum port as code reaction effect")
  -- A body carries scalars only, so a wrapped port is out of its reach whether
  -- or not it is an enum -- and the compiler says so, not the verifier.
  for declarations in [
      "input token : list<Decision> output out : string reaction(token) -> out {= out = None; =}",
      "input token : string output out : option<Decision> reaction(token) -> out {= out = None; =}",
      "input token : list<string> output out : string reaction(token) -> out {= out = None; =}"] do
    let coded := "type Decision from \"schemas/decision.json\" team T { " ++ declarations ++ " } main { t = T() }"
    match compileSourceWithSchemas "CodeEnum" coded #[ ("schemas/decision.json", schema) ] with
    | .error error =>
      assertEqual "wrapped port rejected for code reaction" (decide ((error.splitOn "cannot use port").length > 1)) true
    | .ok _ => throw (IO.userError s!"accepted wrapped port in code reaction: {declarations}")
  -- The runtime holds state and parameters in built-in types only.
  for (source, what) in [
      ("type Decision from \"s.json\" team T { state last : Decision = \"approved\" } main { t = T() }", "state"),
      ("type Decision from \"s.json\" team T(default : Decision) { input token : string } main { t = T(\"approved\") }", "parameter")] do
    match compileSourceWithSchemas "Scalar" source #[ ("s.json", schema) ] with
    | .error error =>
      assertEqual s!"schema type rejected for {what}" (decide ((error.splitOn s!"{what} ").length > 1 && (error.splitOn "cannot have schema type").length > 1)) true
    | .ok _ => throw (IO.userError s!"accepted schema type for {what}")
  -- The name and what the schema said about it reach the bytecode, so the
  -- agent can be told `Decision` rather than the refinement spelled out.
  let described := "{\"type\":\"string\",\"enum\":[\"approved\",\"needs_revision\"]," ++
    "\"title\":\"Review decision\",\"description\":\"A canonical review decision\"}"
  let bytecode ← match compileSourceWithSchemas "Review" source #[ ("schemas/decision.json", described) ] with
    | .ok bytecode => pure bytecode
    | .error error => throw (IO.userError s!"described schema: {error}")
  let instructions ← match Json.parse bytecode >>= (·.getObjVal? "instructions") >>= Json.getArr? with
    | .ok instructions => pure instructions
    | .error error => throw (IO.userError error)
  let declared := instructions.filter fun item => (item.getObjValAs? String "op").toOption == some "define_type"
  assertEqual "one define_type per import" declared.size 1
  for (field, expected) in [("name", "Decision"), ("type", "string in [\"approved\",\"needs_revision\"]"),
      ("title", "Review decision"), ("description", "A canonical review decision")] do
    assertEqual s!"define_type {field}" ((declared[0]!.getObjValAs? String field).toOption) (some expected)
  assertEqual "define_type precedes the ports" ((instructions.toList.map fun item =>
    (item.getObjValAs? String "op").toOption.getD "").take 2) ["begin_plan", "define_type"]
  -- Absent metadata is absent, not an empty string.
  match compileSourceWithSchemas "Review" source #[ ("schemas/decision.json", schema) ] with
  | .ok bytecode =>
      assertEqual "no title without one" (decide ((bytecode.splitOn "\"title\"").length > 1)) false
  | .error error => throw (IO.userError s!"external schema: {error}")
  -- An enum elsewhere in the same topology does not disable ordinary Rust bodies.
  let mixed := "type Decision from \"schemas/decision.json\" team T { " ++
    "input decision : Decision input token : string output out : string " ++
    "reaction(token) -> out {= out = token; =} } main { t = T() }"
  match compileSourceWithSchemas "Mixed" mixed #[ ("schemas/decision.json", schema) ] with
  | .ok _ => pure ()
  | .error error => throw (IO.userError s!"unrelated enum blocked code reaction: {error}")
  IO.println "external JSON Schema tests passed"



def testSchemaTypeResolution : IO Unit := do
  let contents := "{\"type\":\"string\",\"enum\":[\"continue\",\"stop\"]}"
  -- A schema and a backend occupy distinct namespaces.
  let collision := "type Codex from \"s.json\"; team T[worker : Codex] { " ++
    "input token : Codex output out : Codex task worker(token) -> out \"Forward\" } main { t = T() }"
  match compileSourceWithSchemas "Names" collision #[ ("s.json", contents) ] with
  | .ok _ => pure ()
  | .error error => throw (IO.userError s!"schema/backend collision: {error}")
  let connected := "type Decision from \"s.json\" " ++
    "team A { output out : Decision } team B { input token : Decision } " ++
    "main { a = A() b = B() a.out -> b.token }"
  match compileSourceWithSchemas "Connected" connected #[ ("s.json", contents) ] with
  | .ok _ => pure ()
  | .error error => throw (IO.userError s!"shared schema connection: {error}")
  for source in [
      "type Decision from \"s.json\" team T { input token : Unknown } main { t = T() }",
      "type Decision from \"s.json\" team A { output out : Decision } " ++
        "team B { input token : string } main { a = A() b = B() a.out -> b.token }",
      "team T { input token : string in [\"continue\",\"stop\"] } main { t = T() }"] do
    match compileSourceWithSchemas "Invalid" source #[ ("s.json", contents) ] with
    | .error _ => pure ()
    | .ok _ => throw (IO.userError "accepted unknown, incompatible, or inline schema type")
  IO.println "schema type resolution tests passed"

def testTaskMetadata : IO Unit := do
  let source := "team Tasks[writer : Codex] {
    input request : string
    action draft : string
    output result : string
    // @title Draft campaign script
    // @desc Turn the brief into a script for review.
    task writer(request) -> draft
      \"Draft $(request)\" within(30s) {= =}
    // @title Save approved script
    // @desc Copy the script to the output.
    reaction(draft) -> result
      {= result = draft; =}
  }
  team Wrapper { nested = Tasks() }
  main NamedTasks { first = Tasks() second = Wrapper() }"
  match lex source >>= parse "ignored" with
  | .error message => throw (IO.userError s!"task metadata: {message}")
  | .ok program => do
      assertEqual "metadata reaches nested instances" program.reactions.size 4
      for reaction in program.reactions do
        assertEqual "task has description" reaction.description.isSome true
        assertEqual "identity remains generated" (mentions reaction.id "reaction.") true
        if reaction.body.isNone then
          assertEqual "title trimmed" (reaction.title.getD "") "Draft campaign script"
          assertEqual "prompt is not task copy" (mentions reaction.prompt "Draft $(") true
          assertEqual "deadline preserved" (reaction.within.getD 0) 30000000000
        else
          assertEqual "code task title" (reaction.title.getD "") "Save approved script"
      let bytecode := compile program
      assertEqual "bytecode has task title" (mentions bytecode "\"title\": \"Draft campaign script\"") true
      let legacy := String.intercalate "\n" <|
        (source.splitOn "\n").filter fun line => !(line.trimAscii.toString.startsWith "//")
      match lex legacy >>= parse "ignored" with
      | .error message => throw (IO.userError message)
      | .ok old =>
          assertEqual "metadata leaves execution bytecode unchanged"
            (compile { program with reactions := program.reactions.map fun r =>
              { r with title := none, description := none } }) (compile old)
  let annotatedProgram := fun doc => "team T[a : Codex] { input x : string output y : string\n" ++
    doc ++ "\ntask a(x) -> y \"Go\" } main { t = T() }"
  for annotation in ["// @title", "// @unknown X", "// @desc X\n// @desc Y"] do
    match compileSource "InvalidTask" (annotatedProgram annotation) with
    | .ok _ => throw (IO.userError s!"invalid task metadata accepted: {annotation}")
    | .error _ => pure ()
  for (tag, field, value) in [("// @title Title", "title", "Title"),
      ("// @desc Take $(x)\n// literally", "description", "Take $(x) literally")] do
    match compileSource "Documented" (annotatedProgram tag) with
    | .error e => throw (IO.userError e)
    | .ok result => assertEqual "single literal field" (mentions result
        (s!"\"{field}\": \"{value}\"")) true

/-- The plan `omarc --diff` writes, as one string per instruction. -/
def mutationPlan (old new : String) (newName : String := "Relay") : Except String (Array String) := do
  let plan ← compileDiffSourcesWithSchemas "Relay" old #[] newName new #[]
  let instructions ← Json.parse plan >>= (·.getObjValAs? (Array Json) "instructions")
  pure (instructions.map (·.compress))

def planOf (old new : String) : IO (Array String) :=
  match mutationPlan old new with
  | .ok plan => pure plan
  | .error error => throw (IO.userError s!"plan: {error}")

def relaySource (second : String) (prompt : String) (extra : String := "") : String :=
  "team Node(idx : int)[agent : Stub] { input token : int output out : int state seen : int = 0 " ++
  extra ++ " task agent(token) -> out \"" ++ prompt ++ " $(idx)\" } " ++
  "main Relay { n1 = Node(1) n2 = Node(" ++ second ++ ") n1.out -> n2.token }"

def testMutation : IO Unit := do
  let v1 := relaySource "2" "go"
  -- Unchanged: the frame and nothing else.
  let same ← planOf v1 v1
  assertEqual "unchanged plan" same.size 2
  -- A run paused before `within` moved after the prompt checkpointed the old
  let deadline (text : String) :=
    "team Node[agent : Stub] { input token : int output out : int " ++ text ++
    " } main Relay { n = Node() }"
  let handled := deadline "task agent(token) -> out \"go\" within(5s) {= out = Some(0); =}"
  -- placement, and from before the handler was required: adding one updates
  -- that reaction and nothing else.
  for bare in ["task agent(token) -> out within(5s) \"go\"",
      "task agent(token) -> out \"go\" within(5s)"] do
    let added ← planOf (deadline bare) handled
    assertEqual s!"handler added to {bare}" (added.filter (mentions · "update_reaction")).size 1
    assertEqual s!"handler added to {bare} only" added.size 3
  -- Only the paused run's source: a new program in the old place, or without
  -- a handler, is refused.
  for (old, new) in [(handled, deadline "task agent(token) -> out within(5s) \"go\""),
      (handled, deadline "task agent(token) -> out \"go\" within(5s)")] do
    match mutationPlan old new with
    | .ok _ => throw (IO.userError s!"accepted a legacy `within` in a new program: {new}")
    | .error _ => pure ()
  -- A prompt edited: both reactions updated in place, nothing else.
  let edited ← planOf v1 (relaySource "2" "go faster")
  assertEqual "edited prompt" (edited.filter (mentions · "update_reaction")).size 2
  assertEqual "edited prompt only" edited.size 4
  -- An argument changed: that instance replaced whole, the other untouched.
  let replaced ← planOf v1 (relaySource "5" "go")
  for expected in ["kill_agent", "remove_instance", "remove_state", "declare_instance",
      "\"name\":\"n2.seen\""] do
    unless replaced.any (mentions · expected) do
      throw (IO.userError s!"replaced instance: {expected} missing from {replaced}")
  if replaced.any (mentions · "n1.") then
    throw (IO.userError s!"replacing n2 touched n1: {replaced}")
  -- Removals come before declarations.
  let firstDeclare := (replaced.findIdx? (mentions · "declare_instance")).getD 0
  let lastRemoval := (replaced.toList.reverse.findIdx? (mentions · "remove_")).map
    (replaced.size - 1 - ·) |>.getD replaced.size
  unless lastRemoval < firstDeclare do
    throw (IO.userError s!"a removal follows a declaration: {replaced}")
  -- A connection taken out and a port added.
  let rewired ← planOf v1
    ("team Node(idx : int)[agent : Stub] { input token : int output out : int state seen : int = 0 " ++
     "output echo : int task agent(token) -> out \"go $(idx)\" } " ++
     "main Relay { n1 = Node(1) n2 = Node(2) }")
  for expected in ["disconnect_ports", "\"name\":\"n1.echo\"", "\"name\":\"n2.echo\""] do
    unless rewired.any (mentions · expected) do
      throw (IO.userError s!"rewired: {expected} missing from {rewired}")
  -- A renamed main is another program.
  match mutationPlan v1 (v1.replace "main Relay" "main Other") "Other" with
  | .error error => unless mentions error "keeps the program's main" do
      throw (IO.userError s!"renamed main: {error}")
  | .ok _ => throw (IO.userError "a renamed main was planned as a mutation")
  -- The theorems hold of what is shipped: these are what `plan_sound`,
  -- `plan_minimal` and `compiled_plan_sound` are about.
  let _ := @Omar.Mutation.plan_sound
  let _ := @Omar.Mutation.plan_minimal
  let _ := @Omar.Mutation.compiled_plan_sound
  IO.println "mutation tests passed"


/-- Only `bash` and `rust` are tags: any other word after `{=` is Rust code. -/
def testCodeTags : IO Unit := do
  match lex "team T { input a : int output b : int
      reaction(a) -> b {=let x = 1; out.b = Some(x); =} } main { t = T() }" >>= parse "T" with
  | .ok program => assertEqual "Rust body led by let" program.reactions.size 1
  | .error message => throw (IO.userError s!"Rust body led by let: {message}")
  match lex "team Desk[a : Codex] { input req : string output res : string
      task a(req) -> res \"go\" within(2h) {=res = Some(String::new()); =} }
      main { d = Desk() }" >>= parse "Desk" with
  | .ok program =>
      assertEqual "handler led by an identifier" (program.reactions.any (·.handler.isSome)) true
  | .error message => throw (IO.userError s!"handler led by an identifier: {message}")
  IO.println "code tag tests passed"

/-- `setup {=bash ... =}` rides on each instance of its team as an optional field of
    `declare_instance`; a program without one compiles exactly as before, and a
    changed script replaces the instance the way a changed team does. -/
def testSetup : IO Unit := do
  let team (setup : String) :=
    "team T[agent : Stub] { input a : int output b : int " ++ setup ++
    " task agent(a) -> b \"go\" } "
  let source (setup : String) := team setup ++ "main { x = T() y = T() }"
  match compileSource "S" (source "setup {=bash sh install.sh --agent codex . =}") with
  | .ok bytecode => do
      assertEqual "setup on every instance"
        ((bytecode.splitOn "\"setup\": \"sh install.sh --agent codex .\"").length - 1) 2
  | .error message => throw (IO.userError s!"setup: {message}")
  match compileSource "S" (source "") with
  | .ok bytecode => do
      assertEqual "no setup, no field" (mentions bytecode "\"setup\"") false
  | .error message => throw (IO.userError s!"no setup: {message}")
  -- A nested instance runs its own team's setup, not its parent's.
  match compileSource "S" ("team Inner { setup {=bash inner =} } team Outer { setup {=bash outer =} i = Inner() } main { o = Outer() }") with
  | .ok bytecode => do
      assertEqual "outer setup" (mentions bytecode "\"team\": \"Outer\", \"setup\": \"outer\"") true
      assertEqual "inner setup" (mentions bytecode "\"team\": \"Inner\", \"setup\": \"inner\"") true
  | .error message => throw (IO.userError s!"nested setup: {message}")
  -- A multi-line script loses its shared indentation and is read verbatim: `//`
  -- in a URL starts no comment.
  match compileSource "S" (source "setup {=bash
        curl https://example.com/x | sh
        echo \"$OMAR_WORKTREE\"
      =}") with
  | .ok bytecode =>
      assertEqual "dedented script"
        (mentions bytecode "\"setup\": \"curl https://example.com/x | sh\\necho \\\"$OMAR_WORKTREE\\\"\"") true
  | .error message => throw (IO.userError s!"multi-line setup: {message}")
  let before := source "setup {=bash one =}"
  let changed ← planOf before (source "setup {=bash two =}")
  for expected in ["kill_agent", "remove_instance", "declare_instance", "\"setup\":\"two\""] do
    unless changed.any (mentions · expected) do
      throw (IO.userError s!"changed setup: {expected} missing from {changed}")
  IO.println "setup tests passed"

/-- Contracts are read the way the runtime reads them (`parse_contract`). -/
def testContracts : IO Unit := do
  let show_ (text : String) : String :=
    reprStr (Omar.Model.contract text)
  assertEqual "single" (show_ "a.x")
    (reprStr [({ alternatives := [{ port := "a.x" }] } : Omar.Reactor.Clause)])
  assertEqual "alternatives, optional" (show_ "( a.x | a.y ) ?")
    (reprStr [({ alternatives := [{ port := "a.x" }, { port := "a.y" }], optional := true }
      : Omar.Reactor.Clause)])
  assertEqual "groups and a constant" (show_ "a.x , ( a.ok = false | a.why ) ?")
    (reprStr [({ alternatives := [{ port := "a.x" }] } : Omar.Reactor.Clause),
      { alternatives := [{ port := "a.ok", constant := some "false" }, { port := "a.why" }],
        optional := true }])
  assertEqual "no effects" (show_ "") "[]"
  let compiled (effects : String) := elaborateSourceWithSchemas "T" (s!"team T[a : Codex] \{
    input i : int output x : int output y : int output z : int
    task a(i) -> {effects} \"p\" } main \{ t = T() }") #[]
  for (effects, contract) in [
      ("(x, y)", "t.x , t.y"), ("(x, (y | z)?)", "t.x , ( t.y | t.z ) ?"),
      ("(x | y), (z)", "( t.x | t.y ) , ( t.z )"), ("(x | y)", "( t.x | t.y )")] do
    match compiled effects with
    | .ok program => assertEqual effects (program.reactions.map (·.contract)) #[contract]
    | .error message => throw (IO.userError s!"{effects}: {message}")
  for effects in ["(x, y | z)", "(x, y)?", "x, (y, z)"] do
    match compiled effects with
    | .ok _ => throw (IO.userError s!"{effects}: a contract nothing can meet compiled")
    | .error message => assertEqual effects (mentions message "comma inside brackets") true

/-- What is checked is Lean's to decide; this runs Lean, as `omarc` does. -/
def runLean (file : System.FilePath) (source : String) : IO (UInt32 × String) := do
  IO.FS.writeFile file source
  let (lean, args, library) ← Omar.Prove.leanCommand
  let output ← IO.Process.output {
    cmd := lean, args := args ++ #[file.toString], env := #[("LEAN_PATH", some library)] }
  pure (output.exitCode, output.stdout ++ output.stderr)

/-- Every program in the topology suite has a model Lean accepts, and runs. -/
def testModels : IO Unit := do
  let mut source := "import Omar.Reactor\nopen Omar.Reactor\n\n"
  for (test, index) in topologyCases.zipIdx do
    let text ← IO.FS.readFile s!"../tests/topology/src/{test.file}"
    let program ← match elaborateSourceWithSchemas test.team text #[] with
      | .ok program => pure program
      | .error message => throw (IO.userError s!"{test.file}: {message}")
    source := source ++ s!"namespace Case{index}\n" ++
      Omar.Model.render (Omar.Model.ofProgram program) ++
      s!"\nexample : ∃ e, Valid topology e := valid_exists _\nend Case{index}\n\n"
  let (code, output) ← runLean ".lake/models-test.lean" source
  if code != 0 then throw (IO.userError s!"models do not check:\n{output}")

/-- The trading desk's properties are proved, and a proof that assumes
    rather than proves, or a statement about something other than the
    program's runs, is not accepted. -/
def testProve : IO Unit := do
  let source ← IO.FS.readFile "../tests/verification/Desk.omar"
  let program ← match elaborateSourceWithSchemas "Desk" source #[] with
    | .ok program => pure program
    | .error message => throw (IO.userError message)
  let request ← match Json.parse (← IO.FS.readFile "../tests/verification/desk-properties.json")
      >>= fromJson? (α := Omar.Prove.Request) with
    | .ok request => pure request
    | .error message => throw (IO.userError message)
  -- Lemmas are optional in a request.
  match Json.parse "{\"properties\": []}" >>= fromJson? (α := Omar.Prove.Request) with
  | .ok bare => assertEqual "no lemmas" bare.lemmas ""
  | .error message => throw (IO.userError s!"a request without lemmas: {message}")
  let extra : Array Omar.Prove.Property := #[
    { name := "cheat", statement := "False", proof := "sorry" },
    { name := "runs", statement := "True", proof := "by\n  trivial\n#eval IO.println \"ran\"" },
    { name := "elsewhere", statement := "True", proof := "trivial" },
    { name := "misspelled", statement := "∀ g, e.present g \"x.ordr\" = none → True",
      proof := "by\n  intro _ _\n  trivial" },
    { name := "wrong", statement := "∀ g, ¬ e.invoked g \"x.reaction.0\"",
      proof := "by\n  intro g h\n  simp at h" }]
  let model := Omar.Model.render (Omar.Model.ofProgram program)
  let verdicts ← Omar.Prove.check model
    { request with properties := request.properties ++ extra } ".lake/prove-test"
  let verdict (name : String) := verdicts.find? (·.name == name)
  for name in ["orders_are_approved", "rejected_not_executed"] do
    let some v := verdict name | throw (IO.userError s!"no verdict for {name}")
    if !v.proved then throw (IO.userError s!"{name} not proved: {reprStr (v.problems.map (·.message))}")
  assertEqual "mentions" (verdict "orders_are_approved" |>.map (·.mentions)) (some #["x.order", "r.approved"])
  for name in ["cheat", "wrong", "runs"] do
    if (verdict name).any (·.proved) then throw (IO.userError s!"{name} was accepted")
  assertEqual "sorry is refused unread" ((verdict "cheat").map (·.problems.map (·.line))) (some #[0])
  -- Checking a proof must not run code it carries.
  assertEqual "#eval is refused unread" ((verdict "runs").map (·.problems.map (·.line))) (some #[0])
  -- `True` is proved, but it is not a property of the program.
  let some elsewhere := verdict "elsewhere" | throw (IO.userError "no verdict for elsewhere")
  if elsewhere.proved || !elsewhere.problems.any (mentions ·.message "nothing about the run") then
    throw (IO.userError "a statement about nothing in particular was accepted")
  -- Nor is one about a port the program does not have.
  let some misspelled := verdict "misspelled" | throw (IO.userError "no verdict for misspelled")
  if misspelled.proved || !misspelled.problems.any (mentions ·.message "has no [x.ordr]") then
    throw (IO.userError s!"a statement about a missing port was accepted: {reprStr (misspelled.problems.map (·.message))}")
  -- The mistake is reported where it is, counting from the theorem.
  assertEqual "wrong proof's line" ((verdict "wrong").map (·.problems.map (·.line) |>.contains 4)) (some true)
  -- What OMAR injects into which agent is proved from the grants.
  let source ← IO.FS.readFile "../tests/verification/Payments.omar"
  let program ← match elaborateSourceWithSchemas "Payments" source #[] with
    | .ok program => pure program
    | .error message => throw (IO.userError message)
  let request ← match Json.parse (← IO.FS.readFile "../tests/verification/payments-properties.json")
      >>= fromJson? (α := Omar.Prove.Request) with
    | .ok request => pure request
    | .error message => throw (IO.userError message)
  let wrong : Omar.Prove.Property := {
    name := "reviewer_gets_the_key"
    statement := "e.injected \"pay.reviewer\" \"STRIPE_KEY\" = some (.vault \"stripe/api_key\")"
    proof := "by\n  sorry" }
  let verdicts ← Omar.Prove.check (Omar.Model.render (Omar.Model.ofProgram program))
    { request with properties := request.properties.push wrong } ".lake/prove-env-test"
  for name in ["stripe_key_only_in_coder", "reviewer_gets_no_vault_secret"] do
    let some v := verdicts.find? (·.name == name) | throw (IO.userError s!"no verdict for {name}")
    if !v.proved then throw (IO.userError s!"{name} not proved: {reprStr (v.problems.map (·.message))}")
  if (verdicts.find? (·.name == "reviewer_gets_the_key")).any (·.proved) then
    throw (IO.userError "a grant the program does not make was proved")

/-- `agent : Backend per tag`: the default, every form of the lifetime, what
    is refused, and that only a lifetime changes the bytecode. -/
def testAgentLifetime : IO Unit := do
  let source (decl : String) :=
    "team T[" ++ decl ++ "] { input token : string output out : string " ++
    "task coder(token) -> out \"Go $(token)\" } main Scoped { t = T() }"
  let compiled (decl : String) : IO Json := do
    match compileSource "Scoped" (source decl) >>= Json.parse with
    | .ok json => pure json
    | .error error => throw (IO.userError s!"{decl}: {error}")
  let spawn (json : Json) : IO Json := do
    let instructions ← IO.ofExcept (json.getObjValAs? (Array Json) "instructions")
    match instructions.find? (fun i => (i.getObjValAs? String "op").toOption == some "spawn_agent") with
    | some instruction => pure instruction
    | none => throw (IO.userError "no spawn_agent")
  let version (json : Json) := (json.getObjValAs? Nat "version").toOption
  let lifetime (instruction : Json) : Option (String × Nat) :=
    match instruction.getObjVal? "lifetime" with
    | .ok life =>
      match life.getObjValAs? String "unit", life.getObjValAs? Nat "count" with
      | .ok unit, .ok count => some (unit, count)
      | _, _ => none
    | .error _ => none
  -- No `per` leaves the bytecode exactly as it was before lifetimes existed.
  let plain ← compiled "coder : Claude"
  assertEqual "default version" (version plain) (some 1)
  assertEqual "default lifetime omitted" (lifetime (← spawn plain)) none
  -- Every form, carried and versioned so an older runtime refuses it. A bare
  -- unit is a count of one; singular and plural are interchangeable.
  for (spelled, expected) in [
      ("per task", ("task", 1)), ("per tag", ("tag", 1)),
      ("per 1 task", ("task", 1)), ("per 1 tag", ("tag", 1)),
      ("per 5 tasks", ("task", 5)), ("per 10 tags", ("tag", 10)),
      ("per 2 task", ("task", 2)), ("per 3 tag", ("tag", 3))] do
    let decl := s!"coder : Claude {spelled}"
    let json ← compiled decl
    assertEqual decl (version json) (some 2)
    assertEqual decl (lifetime (← spawn json)) (some expected)
  assertEqual "per 1 task is per task"
    (← compiled "coder : Claude per 1 task").compress (← compiled "coder : Claude per task").compress
  let _ ← compiled "coder : Claude per tag, other : Web"
  -- Every backend that can start a fresh conversation is accepted by any
  -- alias a source file can spell, in any case, as the runtime resolves it.
  let supported := Omar.Backends.freshConversation
  for aliases in supported do
    for alias in aliases.filter (!·.contains '-') do
      for spelled in [alias, alias.capitalize, alias.toUpper] do
        let decl := s!"coder : {spelled} per tag"
        assertEqual decl (version (← compiled decl)) (some 2)
  -- The model-free stub, which CI runs end to end, Jev, which holds no
  -- conversation at all, Pi and OpenCode, which open one by the id they are
  -- given, and Codex, which mints one the runtime checks is new, are among
  -- them.
  for backend in ["Stub", "Jev", "Pi", "OpenCode", "Codex"] do
    let decl := s!"coder : {backend} per task"
    assertEqual decl (lifetime (← spawn (← compiled decl))) (some ("task", 1))
  -- One that cannot, or one omarc does not know, is refused before bytecode
  -- exists, naming those that can. Without `per` it still compiles, unknown
  -- backend included.
  let names := ", ".intercalate (supported.map (·[0]!)).toList
  -- Antigravity and Cursor hand every new conversation its earlier ones'
  -- transcripts.
  for backend in ["Web", "Agy", "Antigravity", "Cursor", "Nope"] do
    let _ ← compiled s!"coder : {backend}"
    for (spelled, shown) in [("per tag", "per tag"), ("per 5 tasks", "per 5 tasks")] do
      match compileSource "Scoped" (source s!"coder : {backend} {spelled}") with
      | .ok _ => throw (IO.userError s!"accepted {backend} {spelled}")
      | .error error =>
        if error != s!"agent 'coder' resets its conversation ({shown}), but backend '{backend}' \
            cannot start a fresh conversation; supported: {names}" then
          throw (IO.userError s!"{backend}: {error}")
  -- Nor does a mutation to one plan.
  match compileDiffSourcesWithSchemas "Scoped" (source "coder : Web") #[]
      "Scoped" (source "coder : Web per tag") #[] with
  | .ok _ => throw (IO.userError "planned a mutation to Web per tag")
  | .error error =>
    if !mentions error "cannot start a fresh conversation" then
      throw (IO.userError s!"lifetime plan to Web: {error}")
  for (decl, expected) in [
      ("coder : Claude per 0 tasks", "at least 1"),
      ("coder : Claude per 0 tag", "at least 1"),
      ("coder : Claude per", "lifetime must be written"),
      ("coder : Claude per week", "lifetime must be written"),
      ("coder : Claude per 5", "lifetime must be written"),
      ("coder : Claude per 5 weeks", "lifetime must be written"),
      ("coder : Claude per tags tasks", "expected"),
      ("coder : Claude(scope = invocation)", "unknown option 'scope'"),
      ("coder : Claude per 1.5 tags", "lifetime must be written")] do
    match compileSource "Scoped" (source decl) with
    | .ok _ => throw (IO.userError s!"accepted {decl}")
    | .error error =>
      if !mentions error expected then
        throw (IO.userError s!"{decl}: expected '{expected}', got {error}")
  -- A lifetime change is a different agent: killed and spawned again, never
  -- kept with the conversation it had. The plan is versioned like the
  -- program it produces.
  for (before, after) in [("coder : Claude", "coder : Claude per tag"),
      ("coder : Claude per tag", "coder : Claude per 2 tags"),
      ("coder : Claude per task", "coder : Claude per tag"),
      ("coder : Claude per tag", "coder : Claude")] do
    let plan ← match compileDiffSourcesWithSchemas "Scoped" (source before) #[]
        "Scoped" (source after) #[] >>= Json.parse with
      | .ok plan => pure plan
      | .error error => throw (IO.userError s!"lifetime plan: {error}")
    let ops := ((plan.getObjValAs? (Array Json) "instructions").toOption.getD #[]).map
      (fun i => (i.getObjValAs? String "op").toOption.getD "")
    assertEqual s!"{before} -> {after}" ops #["begin_mutation", "kill_agent", "spawn_agent", "commit_plan"]
  IO.println "agent lifetime tests passed"

/-- `agent : Backend(model = "...")`: carried, and refused where
    the backend cannot take one or the name is not safe on a command line. -/
def testAgentModel : IO Unit := do
  let source (decl : String) :=
    "team T[" ++ decl ++ "] { input token : string output out : string " ++
    "task coder(token) -> out \"Go $(token)\" } main M { t = T() }"
  let compiled (decl : String) : IO Json := do
    match compileSource "M" (source decl) >>= Json.parse with
    | .ok json => pure json
    | .error error => throw (IO.userError s!"{decl}: {error}")
  let spawn (json : Json) : IO Json := do
    let instructions ← IO.ofExcept (json.getObjValAs? (Array Json) "instructions")
    match instructions.find? (fun i => (i.getObjValAs? String "op").toOption == some "spawn_agent") with
    | some instruction => pure instruction
    | none => throw (IO.userError "no spawn_agent")
  let version (json : Json) := (json.getObjValAs? Nat "version").toOption
  let model (instruction : Json) := (instruction.getObjValAs? String "model").toOption
  let lifetime (instruction : Json) :=
    (instruction.getObjVal? "lifetime").toOption.map (·.compress)
  -- No model: the bytecode is what it was before models existed.
  let plain ← compiled "coder : Claude"
  assertEqual "default model omitted" (model (← spawn plain)) none
  assertEqual "default version" (version plain) (some 1)
  -- A model is carried without a version bump; `per` composes with it, after it.
  let named ← compiled "coder : Claude(model = \"claude-sonnet-5-5\")"
  assertEqual "model" (model (← spawn named)) (some "claude-sonnet-5-5")
  assertEqual "model version" (version named) (some 1)
  for (decl, expected) in [
      ("coder : Claude(model = \"claude-haiku-5-5\") per tag",
        "{\"count\":1,\"unit\":\"tag\"}"),
      ("coder : Codex(model = \"gpt-x\") per 2 tasks", "{\"count\":2,\"unit\":\"task\"}")] do
    let json ← compiled decl
    assertEqual decl (version json) (some 2)
    assertEqual decl (lifetime (← spawn json)) (some expected)
  let lifetimeOnly ← compiled "coder : Codex per 2 tasks"
  assertEqual "lifetime without model stays v2" (version lifetimeOnly) (some 2)
  assertEqual "lifetime without model" (model (← spawn lifetimeOnly)) none
  let routed ← compiled "coder : OpenCode(model = \"openrouter/nvidia/x:free\")"
  assertEqual "provider/model" (model (← spawn routed)) (some "openrouter/nvidia/x:free")
  -- Every backend that can take one, by any alias a source file can spell.
  for aliases in Omar.Backends.modelSelectable do
    for alias in aliases.filter (!·.contains '-') do
      let _ ← compiled s!"coder : {alias.capitalize}(model = \"m\")"
  -- One that cannot, or one omarc does not know, is refused before bytecode.
  let names := ", ".intercalate (Omar.Backends.modelSelectable.map (·[0]!)).toList
  for backend in ["Web", "Stub", "Nope"] do
    match compileSource "M" (source s!"coder : {backend}(model = \"m\")") with
    | .ok _ => throw (IO.userError s!"accepted {backend}(model)")
    | .error error =>
      if error != s!"agent 'coder' sets a model, but backend '{backend}' cannot take one; \
          supported: {names}" then
        throw (IO.userError s!"{backend}: {error}")
  -- Claude aliases carry brackets; the model is single-quoted at every use.
  let _ ← compiled "coder : Claude(model = \"opus[1m]\")"
  for (decl, expected) in [
      ("coder : Claude(model = \"\")", "invalid model"),
      ("coder : Claude(model = \"$(x)\")", "invalid model"),
      ("coder : Claude(model = \"a b\")", "invalid model"),
      ("coder : Claude(model = \"--dangerous\")", "invalid model"),
      ("coder : Claude(model = \"a'b\")", "invalid model"),
      ("coder : Claude(model = \"a;b\")", "invalid model"),
      ("coder : Claude(model = sonnet)", "must be a quoted name"),
      ("coder : Claude(model = \"a\", model = \"b\")", "options must be written"),
      ("coder : Claude(scope = agent)", "unknown option 'scope'"),
      ("coder : Claude(model = \"a\", scope = agent)", "options must be written"),
      ("coder : Claude()", "options must be written"),
      ("coder : Claude(model = \"a\"", "options must be written"),
      ("coder : Claude per tag(model = \"a\")", "expected")] do
    match compileSource "M" (source decl) with
    | .ok _ => throw (IO.userError s!"accepted {decl}")
    | .error error =>
      if !mentions error expected then
        throw (IO.userError s!"{decl}: expected '{expected}', got {error}")
  -- A model change is a different agent: killed and spawned again.
  let plan ← match compileDiffSourcesWithSchemas "M" (source "coder : Claude") #[]
      "M" (source "coder : Claude(model = \"claude-haiku-5-5\")") #[] >>= Json.parse with
    | .ok plan => pure plan
    | .error error => throw (IO.userError s!"model plan: {error}")
  assertEqual "model plan version" (version plan) (some 1)
  let ops := ((plan.getObjValAs? (Array Json) "instructions").toOption.getD #[]).map
    (fun i => (i.getObjValAs? String "op").toOption.getD "")
  assertEqual "model plan" ops #["begin_mutation", "kill_agent", "spawn_agent", "commit_plan"]
  IO.println "agent model tests passed"

/-- Every complete program in the OMAR agent's prompt — a fenced block with a team
    and a `main` — compiles, so the examples it designs from cannot drift
    from the language. -/
def testPromptExamples : IO Unit := do
  let prompt ← IO.FS.readFile "../prompts/executive-assistant.md"
  let blocks := (prompt.splitOn "```").toArray.zipIdx.filterMap fun (text, index) =>
    if index % 2 == 1 then some text else none
  let programs := blocks.filter fun block =>
    (block.splitOn "team ").length > 1 && (block.splitOn "main ").length > 1
  if !programs.any (fun block => (block.splitOn "context ").length > 1) then
    throw (IO.userError "the OMAR agent prompt has no example program with a context")
  for program in programs do
    match compileSource "Example" program with
    | .ok _ => pure ()
    | .error message => throw (IO.userError s!"OMAR agent prompt example: {message}\n{program}")
  IO.println s!"{programs.size} OMAR agent prompt examples compile"

def main : IO UInt32 := do
  try
    for test in topologyCases do
      testTopology test
    for (label, source, expected) in rejectionCases do
      testRejection label source expected
    testBareTeamHeader
    testNamedMain
    testWithin
    testCheck
    testRustTag
    testDelayUnits
    testContainedInput
    testStateLiterals
    testPromptReads
    testContexts
    testEnv
    testPromptExamples
    testShutdown
    testSetup
    testCodeTags
    testCodeTerminator
    testExternalSchemas
    testSchemaTypeResolution

    testTaskMetadata
    testMutation
    testAgentLifetime
    testAgentModel
    testContracts
    testModels
    testProve
    IO.println "compiler rejection tests passed"
    pure 0
  catch error =>
    IO.eprintln error.toString
    pure 1
